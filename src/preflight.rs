//! Fleet-wide preflight — banned-defaults startup guard.
//!
//! Walks the resolved `AppConfig` (serialised to JSON via a type-erased
//! `serde_yaml_ng` re-parse of the same file) and refuses to boot in
//! prod / staging on:
//!   - any secret-field leaf whose value matches `banned_literal_values`
//!     or contains any `banned_substrings`,
//!   - any env combination (per component) that is unset in prod OR
//!     whose value matches a banned literal.
//!
//! Also scans the DSL tree for known demo-token strings (NW-8) — if the
//! active DSL path contains `demo-secret` or `your-token-here`, refuse
//! to boot in prod (WARN in dev).
//!
//! Spec: `/home/rainer/Desktop/h2ck.me/projects/_pentest-prep/startup-guard/SPEC.md`.

use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

const REGISTRY_JSON: &str = include_str!("../preflight/banned-defaults.json");

const SECRET_FIELD_SUFFIXES: &[&str] = &[
    "password",
    "secret",
    "token",
    "key",
    "bearer",
    "api_key",
    "client_secret",
];

/// Operator-safe path segments we never want surfaced as findings.
/// `token_env` is the NAME of an env var, not a secret; `allowed_tokens`
/// is a declarative allowlist.
const SECRET_SUFFIX_IGNORE_SEGMENTS: &[&str] = &[
    "password_env",
    "token_env",
    "secret_env",
    "key_env",
    "allowed_tokens",
    "allowed_keys",
    "allowed_origins",
    "algorithms",
];

/// Known demo-token strings that MUST not reach a production DSL tree.
/// Sourced from shipped sample DSL under `DSL/samples/` and
/// `DSL/guarded-demo/`.
pub const DEMO_TOKEN_NEEDLES: &[&str] = &["demo-secret", "your-token-here"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Fatal,
    Warn,
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub path: String,
    pub kind: Kind,
    pub preview: String,
    pub msg: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvMode {
    Dev,
    Staging,
    Prod,
}

impl EnvMode {
    pub fn from_env() -> Self {
        let raw = std::env::var("APP_ENV")
            .or_else(|_| std::env::var("ENVIRONMENT"))
            .or_else(|_| std::env::var("DEPLOY_ENV"))
            .unwrap_or_default();
        match raw.trim().to_ascii_lowercase().as_str() {
            "dev" | "development" | "" => EnvMode::Dev,
            "staging" | "stage" | "test" => EnvMode::Staging,
            _ => EnvMode::Prod,
        }
    }

    fn is_strict(self) -> bool {
        matches!(self, EnvMode::Prod | EnvMode::Staging)
    }
}

#[derive(Deserialize)]
#[allow(clippy::struct_field_names)]
struct Registry {
    banned_literal_values: Vec<String>,
    banned_substrings: Vec<String>,
    #[serde(default)]
    banned_env_combinations: Vec<EnvCombo>,
}

#[derive(Deserialize)]
struct EnvCombo {
    #[serde(default)]
    component: String,
    env: String,
    #[serde(default)]
    missing_in_prod: Option<String>,
    #[serde(default)]
    banned_values_match: Option<String>,
}

fn load_registry() -> Registry {
    serde_json::from_str(REGISTRY_JSON)
        .expect("preflight/banned-defaults.json must parse at build time")
}

/// Walk the config JSON + env combinations + (optional) DSL tree.
/// Returns `Err(findings)` on at least one Fatal; `Ok(findings)` otherwise.
pub fn run(
    cfg_json: &Value,
    env_mode: EnvMode,
    dsl_root: Option<&Path>,
) -> Result<Vec<Finding>, Vec<Finding>> {
    let registry = load_registry();
    let mut out = Vec::new();
    walk(cfg_json, "", &registry, env_mode, &mut out);
    check_env(&registry, env_mode, &mut out);
    if let Some(root) = dsl_root {
        scan_dsl_for_demo_tokens(root, env_mode, &mut out);
    }
    if out.iter().any(|f| f.kind == Kind::Fatal) {
        Err(out)
    } else {
        Ok(out)
    }
}

fn walk(v: &Value, path: &str, reg: &Registry, env_mode: EnvMode, out: &mut Vec<Finding>) {
    match v {
        Value::Object(m) => {
            for (k, v2) in m {
                walk(v2, &format!("{path}/{k}"), reg, env_mode, out);
            }
        }
        Value::Array(a) => {
            for (i, v2) in a.iter().enumerate() {
                walk(v2, &format!("{path}/{i}"), reg, env_mode, out);
            }
        }
        Value::String(s) => check_leaf(path, s, reg, env_mode, out),
        _ => {}
    }
}

fn is_secret_field(path: &str) -> bool {
    for ignore in SECRET_SUFFIX_IGNORE_SEGMENTS {
        if path.contains(&format!("/{ignore}/")) || path.ends_with(&format!("/{ignore}")) {
            return false;
        }
    }
    let suffix = path.rsplit('/').next().unwrap_or("");
    SECRET_FIELD_SUFFIXES
        .iter()
        .any(|needle| suffix == *needle || suffix.ends_with(&format!("_{needle}")))
}

fn check_leaf(path: &str, s: &str, reg: &Registry, env_mode: EnvMode, out: &mut Vec<Finding>) {
    if !is_secret_field(path) || s.is_empty() {
        return;
    }
    let kind = if env_mode.is_strict() {
        Kind::Fatal
    } else {
        Kind::Warn
    };
    if reg
        .banned_literal_values
        .iter()
        .any(|b| b.eq_ignore_ascii_case(s))
    {
        out.push(Finding {
            path: path.into(),
            kind,
            preview: redact(s),
            msg: "value matches banned-defaults registry literal".into(),
        });
    }
    for needle in &reg.banned_substrings {
        if s.contains(needle) {
            out.push(Finding {
                path: path.into(),
                kind: Kind::Fatal,
                preview: redact(s),
                msg: format!("value contains banned substring `{needle}`"),
            });
        }
    }
}

fn check_env(reg: &Registry, env_mode: EnvMode, out: &mut Vec<Finding>) {
    for combo in &reg.banned_env_combinations {
        if !combo.component.eq_ignore_ascii_case("Ruuter") {
            continue;
        }
        let val = std::env::var(&combo.env).unwrap_or_default();
        if val.is_empty() {
            if combo.missing_in_prod.as_deref() == Some("FATAL") && env_mode.is_strict() {
                out.push(Finding {
                    path: format!("env/{}", combo.env),
                    kind: Kind::Fatal,
                    preview: "<unset>".into(),
                    msg: format!(
                        "{} is unset / empty and required in production-class environments",
                        combo.env
                    ),
                });
            }
            continue;
        }
        if combo.banned_values_match.as_deref() == Some("banned_literal_values")
            && reg
                .banned_literal_values
                .iter()
                .any(|b| b.eq_ignore_ascii_case(&val))
        {
            out.push(Finding {
                path: format!("env/{}", combo.env),
                kind: Kind::Fatal,
                preview: redact(&val),
                msg: format!("{} matches banned-defaults registry literal", combo.env),
            });
        }
    }
}

/// NW-8 — refuse (prod) / warn (dev) if any file under the active DSL
/// root contains a known demo-token string. Caps the walk at 10 000
/// files to keep boot bounded; matches on raw bytes so a token embedded
/// in a comment still trips the check.
///
/// Uses a hand-rolled recursive `std::fs::read_dir` walk (bounded by
/// max_files + max_depth) to avoid pulling in `walkdir` as a runtime
/// dependency for one call site.
fn scan_dsl_for_demo_tokens(dsl_root: &Path, env_mode: EnvMode, out: &mut Vec<Finding>) {
    if !dsl_root.is_dir() {
        return;
    }
    let kind = if env_mode.is_strict() {
        Kind::Fatal
    } else {
        Kind::Warn
    };
    let mut scanned = 0usize;
    let max_files: usize = 10_000;
    let max_depth: usize = 32;
    let mut stack: Vec<(std::path::PathBuf, usize)> = vec![(dsl_root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > max_depth {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if scanned >= max_files {
                return;
            }
            let path = entry.path();
            let Ok(ftype) = entry.file_type() else {
                continue;
            };
            if ftype.is_dir() {
                stack.push((path, depth + 1));
                continue;
            }
            if !ftype.is_file() {
                continue;
            }
            // Only inspect DSL-shaped text files; skip binaries.
            let ext_ok = path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|e| matches!(e, "yml" | "yaml" | "md" | "txt"));
            if !ext_ok {
                continue;
            }
            scanned += 1;
            let Ok(body) = std::fs::read_to_string(&path) else {
                continue;
            };
            for needle in DEMO_TOKEN_NEEDLES {
                if body.contains(needle) {
                    let rel = path
                        .strip_prefix(dsl_root)
                        .unwrap_or(&path)
                        .display()
                        .to_string();
                    out.push(Finding {
                        path: format!("dsl/{rel}"),
                        kind,
                        preview: (*needle).to_string(),
                        msg: format!(
                            "DSL file contains known demo-token string `{needle}` — must not be loaded in a production environment"
                        ),
                    });
                    break;
                }
            }
        }
    }
}

fn redact(s: &str) -> String {
    if s.len() <= 4 {
        "[REDACTED]".into()
    } else {
        format!("{}***{}", &s[..2], &s[s.len() - 2..])
    }
}

pub fn log_findings(findings: &[Finding]) {
    for f in findings {
        match f.kind {
            Kind::Fatal => tracing::error!(
                event = "preflight_banned_default",
                severity = "fatal",
                path = %f.path,
                preview = %f.preview,
                message = %f.msg,
            ),
            Kind::Warn => tracing::warn!(
                event = "preflight_banned_default",
                severity = "warn",
                path = %f.path,
                preview = %f.preview,
                message = %f.msg,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn registry_parses_at_build_time() {
        let _ = load_registry();
    }

    #[test]
    fn plain_config_passes_in_dev() {
        let cfg = json!({"server": {"bind": "127.0.0.1:3000"}});
        let findings = run(&cfg, EnvMode::Dev, None).unwrap();
        assert!(findings.is_empty(), "unexpected: {findings:?}");
    }

    #[test]
    fn banned_literal_in_token_field_is_fatal_in_prod() {
        let cfg = json!({"admin": {"bearer_token": "changeme"}});
        let err = run(&cfg, EnvMode::Prod, None).unwrap_err();
        assert!(err
            .iter()
            .any(|f| f.kind == Kind::Fatal && f.path == "/admin/bearer_token"));
    }

    #[test]
    fn env_name_in_declarative_field_is_ignored() {
        let cfg = json!({"admin": {"token_env": "RUUTER_ADMIN_TOKEN"}});
        let findings = run(&cfg, EnvMode::Prod, None).unwrap();
        assert!(findings.is_empty(), "unexpected: {findings:?}");
    }

    #[test]
    fn dsl_demo_token_is_fatal_in_prod() {
        let tmp = tempfile::tempdir().unwrap();
        let yml = tmp.path().join("evil.yml");
        std::fs::write(&yml, "x:\n  bearer: demo-secret\n").unwrap();
        let cfg = json!({});
        let err = run(&cfg, EnvMode::Prod, Some(tmp.path())).unwrap_err();
        assert!(err.iter().any(|f| f.kind == Kind::Fatal
            && f.path.starts_with("dsl/")
            && f.path.ends_with("evil.yml")));
    }

    #[test]
    fn dsl_demo_token_is_warn_in_dev() {
        let tmp = tempfile::tempdir().unwrap();
        let yml = tmp.path().join("evil.yml");
        std::fs::write(&yml, "x:\n  bearer: your-token-here\n").unwrap();
        let cfg = json!({});
        let findings = run(&cfg, EnvMode::Dev, Some(tmp.path())).unwrap();
        assert!(findings
            .iter()
            .any(|f| f.kind == Kind::Warn && f.path.ends_with("evil.yml")));
    }
}
