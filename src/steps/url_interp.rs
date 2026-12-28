//! h2ck.me T-33 — URL-template interpolation that is aware of its own
//! URL-syntactic position.
//!
//! `${…}` placeholders inside an `http.*` / `parallel_http` step's
//! `args.url` are substituted at request time. Pre-T-33, the
//! substitution was a raw textual splice: whatever the JS expression
//! produced went straight into the URL string, which then got parsed
//! by `url::Url::parse` (both in `check_ssrf` and when reqwest built
//! the outgoing request). The WHATWG URL parser normalises dot-
//! segments after percent-decoding and after `\` → `/` canonicalisation
//! for special schemes, so a template
//!
//! ```text
//! https://api.internal/users/${incoming.params.userId}
//! ```
//!
//! with `userId = "../../../admin/delete?x=1"` ended up on the wire
//! as `https://api.internal/admin/delete?x=1` — the author's `/users/`
//! prefix escaped and the `args.query` map silently replaced by an
//! attacker-controlled query string. Confirmed variants: plain `..`,
//! `%2e%2e` (any case), mixed `.%2e`, `\`, `?`-smuggling, `#`-truncation.
//!
//! The fix is URL-aware interpolation: walk the template left-to-right,
//! track which URL region (**path**, **query**, **fragment**) the
//! cursor is in by watching the literal characters, and for each
//! `${…}` segment apply a percent-encoding set that matches the
//! region. The substituted bytes can no longer act as URL delimiters
//! so `url::Url::parse` sees exactly one segment where the operator
//! wrote one, exactly one query value where the operator wrote one.
//!
//! Interpolations in the SCHEME and AUTHORITY regions are left raw —
//! those templates mean "the DSL author intends a dynamic host or
//! scheme" and belong to T-34's allowlist posture (reviewed there),
//! not to this encoder.

use crate::context::ExecutionContext;
use crate::scripting::{find_script_segments, ScriptEngine};
use crate::Result;
use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};
use serde_json::Value;

/// Characters we percent-encode when a `${…}` is substituted into
/// URL **path** position. Starts from the "controls" set (anything
/// `< 0x20` or `0x7F`), then adds every byte that can either (a)
/// change the structural meaning of the enclosing URL when the
/// parser gets at it, or (b) enable `url::Url::parse`'s dot-segment
/// normalisation to escape the author-intended path prefix:
///
/// - `/`  — segment separator; without encoding the substitution can
///          add new segments.
/// - `\`  — WHATWG-URL quirk: for special schemes (`http`/`https`/
///          `ftp`/`ws`/`wss`), the parser treats `\` as `/`. Escaping
///          it prevents backslash-shaped traversal (`..\..\x`).
/// - `?`  — query-string delimiter. Encoding prevents a substitution
///          from stealing the query-string role from the author-
///          declared `args.query`.
/// - `#`  — fragment delimiter. Encoding prevents silent URL
///          truncation (the fragment is never sent on the wire).
/// - `%`  — the percent sign itself. If we encode `.` and `/` but let
///          `%` through, an attacker-supplied `%2e%2e` still decodes
///          to `..` before the dot-segment pass.
/// - `.`  — kept UNENCODED. The dot-segment pass only fires on
///          segments that are *exactly* `.` or `..`. Encoding every
///          `.` would make URLs ugly (every TLD-looking path segment
///          would turn into `example%2Ecom`) without adding security
///          once the segment separators `/` and `\` are encoded. The
///          real threat is `/..`, not bare `..` inside a longer
///          segment — which is safe.
///
/// The standard WHATWG "path percent-encode set" additionally covers
/// SPACE, `"`, `<`, `>`, `` ` ``, `{`, `}` — included here for
/// defence-in-depth against logs / downstream HTML reflection even
/// though they don't weaponise the URL itself.
const URL_PATH_SEGMENT_ENCODE: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'<')
    .add(b'>')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'/')
    .add(b'\\')
    .add(b'?')
    .add(b'#')
    .add(b'%');

/// Characters we percent-encode when a `${…}` is substituted into
/// URL **query** position. Starts from the path set; the structural
/// delimiters here are:
///
/// - `&` — pair separator. Without encoding, a substitution like
///         `value&admin=true` injects an extra pair.
/// - `=` — key/value separator. Without encoding, a substitution in
///         a key can split into `key=existing-value&injected=…`.
/// - `+` — URL-decodes to SPACE under form-urlencoded parsers. Not
///         strictly necessary for safety, but preserves the DSL
///         author's intent that the substituted bytes mean literal
///         text, not a decoded space.
///
/// `/` and `\` are left permitted inside a query value (that's
/// conventional). `#` stays encoded (fragment-delimiter smuggling
/// matters in query too).
const URL_QUERY_ENCODE: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'<')
    .add(b'>')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'#')
    .add(b'%')
    .add(b'&')
    .add(b'=')
    .add(b'+');

/// Characters we percent-encode when a `${…}` is substituted into
/// URL **fragment** position. Fragments aren't sent on the wire, so
/// the only concern is preventing a `${…}` from closing out the
/// fragment with a stray `#` and silently grafting on a new query /
/// path (which would then be attached to the wrong part of the URL
/// by a downstream parser). We encode controls, `#`, and `%` for
/// consistency.
const URL_FRAGMENT_ENCODE: &AsciiSet = &CONTROLS.add(b'#').add(b'%');

/// URL-syntactic region the cursor is currently in, as we walk a
/// template left-to-right. The initial state is `Prefix` — the
/// scheme hasn't been determined yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Region {
    /// Before the scheme has been seen (or in the middle of the
    /// `scheme:`). `${…}` substitutions here mean the DSL author
    /// intends a dynamic scheme — reviewed separately by T-34 (scheme
    /// allowlist on the outbound). We don't encode here because any
    /// encoding we applied would be structural: a `:` turned into
    /// `%3A` would prevent the whole URL from parsing.
    SchemeOrAuthority,
    /// Path region — between the first `/` after the authority and
    /// the first `?` (or `#`, or end-of-template).
    Path,
    /// Query region — between the first `?` and the first `#` (or
    /// end-of-template).
    Query,
    /// Fragment region — after the first `#`.
    Fragment,
}

/// Advance `state` by scanning every byte of `literal`. The rules
/// mirror what `url::Url::parse` does at the structural level:
///
/// - In `SchemeOrAuthority`, the first unambiguous **path-start**
///   byte (`/` after `scheme://authority` has been consumed, or `/`
///   right after `scheme:` for a scheme-relative path) flips us into
///   `Path`. `?` and `#` can also flip us past Path directly when
///   the author wrote `scheme://host?query`.
/// - In `Path`, a `?` flips to `Query`; a `#` flips to `Fragment`.
/// - In `Query`, a `#` flips to `Fragment`.
/// - In `Fragment`, no further transitions.
///
/// We don't try to replicate the full WHATWG URL state machine —
/// just enough to tell which encode-set to apply. If the template
/// is syntactically malformed (`?` before `://`, two `#` symbols,
/// etc.), the state transitions as if the first delimiter we saw
/// was the real one; this errs on the side of early-flipping into
/// `Path`/`Query`/`Fragment`, which applies stricter encoding — not
/// unsafe.
fn advance(mut state: Region, literal: &str) -> Region {
    let bytes = literal.as_bytes();
    let mut i = 0usize;
    let n = bytes.len();
    while i < n {
        let b = bytes[i];
        match state {
            Region::SchemeOrAuthority => {
                // Look for `://` to signal "end of scheme, start of
                // authority", then the first `/`/`?`/`#` after that
                // closes authority.
                if b == b':' && i + 2 < n && bytes[i + 1] == b'/' && bytes[i + 2] == b'/' {
                    // Skip past `://`; stay in SchemeOrAuthority until
                    // the first path/query/fragment delimiter.
                    i += 3;
                    continue;
                }
                match b {
                    b'/' => state = Region::Path,
                    b'?' => state = Region::Query,
                    b'#' => state = Region::Fragment,
                    _ => {}
                }
            }
            Region::Path => match b {
                b'?' => state = Region::Query,
                b'#' => state = Region::Fragment,
                _ => {}
            },
            Region::Query => {
                if b == b'#' {
                    state = Region::Fragment;
                }
            }
            Region::Fragment => {}
        }
        i += 1;
    }
    state
}

/// Coerce a `serde_json::Value` to the string form that would end up
/// textually substituted into the URL by the raw interpolator. Mirrors
/// `evaluate_string`'s mixed-form coercion in `src/scripting/boa.rs`
/// and `quickjs.rs`: `null` → empty; `String` → the string's chars;
/// everything else → JSON-serialised text.
fn coerce_to_text(v: Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s,
        other => other.to_string(),
    }
}

/// Interpolate every `${…}` in `template` against `context`, applying
/// position-aware percent-encoding to each substituted value.
///
/// Returns the composed URL. Any JS evaluation error from a single
/// `${…}` is surfaced to the caller with the same shape
/// `script_engine.evaluate(&Value::String(template))` returned pre-fix,
/// so error messages stay consistent.
pub fn interpolate_url_template(
    template: &str,
    script_engine: &ScriptEngine,
    context: &ExecutionContext,
) -> Result<String> {
    let segments = find_script_segments(template);
    if segments.is_empty() {
        // Fast path — no `${…}`, nothing to interpolate or encode.
        return Ok(template.to_string());
    }

    let mut out = String::with_capacity(template.len() * 2);
    let mut cursor = 0usize;
    let mut state = Region::SchemeOrAuthority;

    for (start, end, inner) in &segments {
        // Copy the literal between the last substitution's end and
        // this `${…}`'s start, advancing the region state as we go.
        let literal = &template[cursor..*start];
        out.push_str(literal);
        state = advance(state, literal);

        // Evaluate the expression. We feed it back through the script
        // engine as a whole-string `${expr}` so the engine's existing
        // `.optional.` / null-suppression contract applies verbatim.
        let expr = format!("${{{}}}", inner);
        let evaluated = script_engine.evaluate(&Value::String(expr), context)?;
        let text = coerce_to_text(evaluated);

        // Percent-encode according to current region.
        let encoded: String = match state {
            Region::SchemeOrAuthority => {
                // Keep raw. T-34 governs scheme/authority safety.
                // Encoding `:` / `//` here would break legitimate
                // `${proto}://host` templates.
                text
            }
            Region::Path => utf8_percent_encode(&text, URL_PATH_SEGMENT_ENCODE).to_string(),
            Region::Query => utf8_percent_encode(&text, URL_QUERY_ENCODE).to_string(),
            Region::Fragment => utf8_percent_encode(&text, URL_FRAGMENT_ENCODE).to_string(),
        };
        out.push_str(&encoded);

        cursor = *end;
    }
    out.push_str(&template[cursor..]);
    Ok(out)
}

/// Thin accessor so a caller that wants a `Value::String` (matching
/// the pre-T-33 return shape of `script_engine.evaluate` on a URL
/// template) can avoid repeating the wrap.
pub fn interpolate_url_template_value(
    template: &str,
    script_engine: &ScriptEngine,
    context: &ExecutionContext,
) -> Result<Value> {
    interpolate_url_template(template, script_engine, context).map(Value::String)
}

// ─────────────────────────────────────────────────────────────────
// Tests — unit-level. Integration tests against a live mockito
// server live in `tests/security_h2ck_url_interp.rs`.
// ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::ExecutionContext;
    use std::collections::HashMap;

    fn ctx_with_param(key: &str, value: &str) -> ExecutionContext {
        let mut params = HashMap::new();
        params.insert(key.to_string(), Value::String(value.to_string()));
        ExecutionContext::new(HashMap::new(), params, HashMap::new(), String::new())
    }

    fn interp(template: &str, param: (&str, &str)) -> String {
        let (k, v) = param;
        let ctx = ctx_with_param(k, v);
        let engine = ScriptEngine::new();
        interpolate_url_template(template, &engine, &ctx).unwrap()
    }

    #[test]
    fn region_transitions_authority_to_path() {
        let s = advance(Region::SchemeOrAuthority, "https://host.example/");
        assert_eq!(s, Region::Path);
    }

    #[test]
    fn region_transitions_path_to_query() {
        let s = advance(Region::Path, "/users?view=");
        assert_eq!(s, Region::Query);
    }

    #[test]
    fn region_transitions_query_to_fragment() {
        let s = advance(Region::Query, "x=1#frag");
        assert_eq!(s, Region::Fragment);
    }

    #[test]
    fn no_segments_is_fast_path() {
        // No `${…}` → template returned verbatim, including its `..`.
        let ctx = ctx_with_param("ignored", "x");
        let engine = ScriptEngine::new();
        let out = interpolate_url_template("https://h/users/../x", &engine, &ctx).unwrap();
        assert_eq!(out, "https://h/users/../x");
    }

    // T-33 V1 — plain `..` in path-position substitution.
    #[test]
    fn path_dotdot_is_encoded() {
        let out = interp(
            "https://h/users/${incoming.params.id}",
            ("id", "../../../x"),
        );
        // `/` → `%2F`, the dot-segment pass can no longer see `/../` so
        // `url::Url::parse` keeps the whole string as one segment.
        assert!(
            out.contains("%2F"),
            "expected encoded `/` in substituted segment, got: {out}"
        );
        assert!(!out.contains("/../"), "raw /../ must not survive: {out}");
        assert_eq!(
            url::Url::parse(&out).unwrap().path(),
            "/users/..%2F..%2F..%2Fx"
        );
    }

    // T-33 V2 — percent-encoded dot segments (`%2e%2e`).
    #[test]
    fn path_percent_encoded_dotdot_is_double_encoded() {
        let out = interp("https://h/users/${incoming.params.id}", ("id", "%2e%2e/x"));
        // `%` is encoded to `%25`, so the substituted bytes become
        // `%252e%252e%2Fx` — reads back as literal text `%2e%2e/x`,
        // which `url::Url::parse` keeps as one segment.
        assert!(
            out.contains("%25"),
            "expected encoded `%` so %2e doesn't decode: got {out}"
        );
        assert_eq!(
            url::Url::parse(&out).unwrap().path(),
            "/users/%252e%252e%2Fx"
        );
    }

    // T-33 V5 — backslash is treated as `/` by WHATWG URL for special
    // schemes. Encoding it prevents backslash-shaped traversal.
    #[test]
    fn path_backslash_is_encoded() {
        let out = interp("https://h/users/${incoming.params.id}", ("id", "..\\x"));
        assert!(out.contains("%5C"), "expected encoded `\\`: {out}");
        assert_eq!(url::Url::parse(&out).unwrap().path(), "/users/..%5Cx");
    }

    // T-33 V6 — `?` in path-position substitution must not become a
    // query delimiter.
    #[test]
    fn path_question_mark_is_encoded() {
        let out = interp(
            "https://h/users/${incoming.params.id}",
            ("id", "..?override=1"),
        );
        let parsed = url::Url::parse(&out).unwrap();
        // The `?` is encoded as `%3F`, so the parser sees one path
        // segment and no query.
        assert_eq!(parsed.query(), None);
        assert!(parsed.path().contains("%3F"), "encoded `?`: {}", parsed);
    }

    // T-33 V7 — `#` in path-position substitution must not become a
    // fragment delimiter.
    #[test]
    fn path_hash_is_encoded() {
        let out = interp("https://h/users/${incoming.params.id}", ("id", "..#frag"));
        let parsed = url::Url::parse(&out).unwrap();
        assert_eq!(parsed.fragment(), None);
        assert!(parsed.path().contains("%23"), "encoded `#`: {}", parsed);
    }

    // Boundary — a legitimate substitution round-trips verbatim.
    #[test]
    fn path_normal_value_round_trips() {
        let out = interp("https://h/users/${incoming.params.id}", ("id", "alice-42"));
        assert_eq!(out, "https://h/users/alice-42");
    }

    // Query-position substitutions must not inject new key/value
    // pairs via `&` or `=`.
    #[test]
    fn query_value_amp_and_eq_are_encoded() {
        let out = interp(
            "https://h/users?name=${incoming.params.id}",
            ("id", "x&admin=true"),
        );
        let parsed = url::Url::parse(&out).unwrap();
        // Under the fix the attacker's `&admin=true` is encoded into
        // the `name` value; there is only ONE pair.
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(pairs.len(), 1, "query-pair injection: {:?}", pairs);
        assert_eq!(pairs[0].0, "name");
        assert!(
            pairs[0].1.contains('&'),
            "decoded `&` inside value: {:?}",
            pairs
        );
    }

    // Fragment-position substitutions can't break out of the fragment.
    #[test]
    fn fragment_hash_is_encoded() {
        let out = interp("https://h/users#${incoming.params.id}", ("id", "x#y"));
        let parsed = url::Url::parse(&out).unwrap();
        assert_eq!(parsed.fragment(), Some("x%23y"));
    }
}
