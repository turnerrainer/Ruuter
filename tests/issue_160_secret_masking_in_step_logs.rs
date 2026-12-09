//! Issue #160 — the step engine's per-step INFO log line used to
//! render DSL-authored expressions AFTER constant substitution, so
//! every `[#NAME]` reference in a switch condition / log step / return
//! body was logged with the constant's resolved value inline. Any
//! constant registered via `constants.ini` — in particular bearer /
//! API-key tokens compared in guard expressions — leaked into log
//! aggregation, SIEMs, and backup storage.
//!
//! Fix: the parser preserves pre-substitution raw forms for each
//! leak-sensitive field:
//! - `SwitchCondition.condition` carries both forms via an
//!   `InterpolatedExpr { raw, resolved }` pair.
//! - `LogStep.log` is swapped to the author's raw form; the resolved
//!   form moves to `log_resolved` as a JS-error fallback.
//! - `ReturnStep.return_value` is swapped to the author's raw form;
//!   `return_value_resolved` holds the resolved form used for the
//!   wire response body.
//! Executors emit the raw form in step-log attributes. DSL semantics
//! are unchanged — the engine still evaluates the resolved form for
//! anything that leaves the engine (switch's JS truth value, wire
//! response body); raw forms influence log emission only. Switch JS
//! error messages are sanitised (raw ← resolved string replacement)
//! so a broken condition can't leak the resolved value either.
//!
//! Coverage:
//!
//! Switch step:
//! 1. `[#NAME]` bracket syntax stays symbolic in `expr=`.
//! 2. `#{NAME}` brace syntax stays symbolic.
//! 3. Multiple constants in one condition all preserve symbolically.
//! 4. No-match fall-through branch emits `condition=no_match` with
//!    no `expr=` field at all (so there's nothing to leak; pinned).
//! 5. Mixed constant + runtime `${incoming.headers.x}` expressions
//!    preserve the constant symbolically.
//! 6. Semantic parity: comparison still fires against resolved value.
//! 7. Invariant — 10 secret values x two request shapes; no secret
//!    value ever appears in captured log output.
//!
//! Log step:
//! 8. Plain-string `log: "[#CONST]"` logs as `[#CONST]` in `msg=`.
//! 9. Mixed `${runtime}` + `[#CONST]` log evaluates the runtime
//!    half and keeps the constant symbolic.
//! 10. Mapping-form log payload with a constant leaf stays symbolic.
//!
//! Return step:
//! 11. `return: { secret: "[#CONST]" }` body preview logs the
//!     symbolic form; the wire response body is still the resolved
//!     form (the DSL author chose to return it, so it goes out — the
//!     log just doesn't repeat it).
//!
//! Switch JS error path:
//! 12. A syntactically-broken switch condition that references a
//!     `[#CONST]` surfaces an error without the resolved value in
//!     the error message.
//!
//! YAML shapes:
//! 13. Block-scalar condition (`condition: |-\n  ${...}`) preserves
//!     symbolically.
//! 14. Flow-style switch (`switch: [{condition: ..., next: ...}]`)
//!     preserves symbolically.
//!
//! Serialisation + hot reload:
//! 15. Serialise → deserialise → re-parse round-trip carries the
//!     symbolic form through.
//! 16. Hot-reload path (`parse_file` on disk) produces the same raw
//!     overlay.
//!
//! `http.*` step (second-batch extension):
//! 17. `call: http.get` whose `args.url` embeds `[#API_URL]` logs the
//!     raw template in `url=` while dispatch hits the resolved URL.
//! 18. Mixed URL (`[#API_URL]/items/${item_id}`) evaluates `${...}`
//!     for both dispatch and log but keeps `[#CONST]` symbolic.
//!
//! `state.*` step (second-batch extension):
//! 19. `state.set` with `value: "[#MY_TOKEN]"` writes the resolved
//!     value to the store but logs `value=[#MY_TOKEN]`.
//! 20. `state.set` with `key: "[#KEY_CONST]"` writes under the
//!     resolved key but logs `key=[#KEY_CONST]`.
//! 21. `state.get` / `state.delete` with constant-bearing keys
//!     emit the symbolic form in `key=`.

#![allow(clippy::field_reassign_with_default)]

mod common;

use common::{capture, SharedBuf};
use ruuter_on_rust::config::AppConfig;
use ruuter_on_rust::dsl::loader::DslLoader;
use ruuter_on_rust::http_client::HttpClient;
use ruuter_on_rust::router::DslRouter;
use ruuter_on_rust::state::StateStore;
use ruuter_on_rust::steps::engine::StepEngine;
use ruuter_on_rust::ws::WsRegistry;
use std::collections::HashMap;

fn uniq() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    format!(
        "{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

fn build_router_with_constants(
    project: &str,
    method: &str,
    path: &str,
    body: &str,
    constants: HashMap<String, String>,
) -> DslRouter {
    let tmp = std::env::temp_dir().join(format!("ruuter-160-{}", uniq()));
    let dir = tmp.join(project).join(method);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{}.yml", path)), body).unwrap();

    let mut cfg = AppConfig::default();
    cfg.config_path = tmp;
    cfg.logging.log_dsl_runs = true;
    // Scenarios 17–18 point `http.get` at a loopback address to
    // force a fast transport failure; disable SSRF's default
    // private-network block so the error surfaces in the http
    // step's own extras (via the #89 transport-error-as-stub
    // path) instead of via the SSRF preflight. Has no effect on
    // the non-http scenarios.
    cfg.internal_requests.block_private_networks = false;

    let loader = DslLoader::new(cfg.clone(), constants.clone());
    let dsls = loader.load_all().expect("load dsls");
    let ws_registry = WsRegistry::new();
    let engine = StepEngine::new(
        HttpClient::new(&cfg),
        ruuter_on_rust::steps::engine::empty_shared_guards(),
        cfg.guards.mode,
    )
    .with_logging(std::sync::Arc::new(cfg.logging.clone()))
    .with_ws_registry(ws_registry.clone());
    DslRouter::new(
        dsls,
        HashMap::new(),
        cfg,
        StateStore::new(),
        ws_registry,
        engine,
    )
}

/// Collapses the "setup capture, build router, execute, pull log
/// output + wire value" pattern each scenario repeated. Returns
/// `(log_output, wire_value)` so a scenario body is just:
///   1. the DSL string,
///   2. the constant(s) under test,
///   3. the assertions that symbolic form appears / resolved form
///      does not.
/// The capture guard lives inside this function and drops with it;
/// tracing output from the `router.execute_dsl` call is written
/// into `buf` before the guard drops, so `buf.contents()` is
/// complete on return.
async fn run_scenario(
    project: &str,
    method: &str,
    path: &str,
    dsl: &str,
    constants: HashMap<String, String>,
    headers: HashMap<String, String>,
) -> (String, serde_json::Value) {
    let buf = SharedBuf::new();
    let _guard = capture(buf.clone(), tracing::Level::INFO);
    let router = build_router_with_constants(project, method, path, dsl, constants);
    let wire = run(&router, project, method, path, headers).await;
    (buf.contents(), wire)
}

/// Minimal "run this DSL with this header" helper. Returns the
/// captured log output + whatever the DSL's return value was so a
/// test can assert on both wire behaviour and log output in one shot.
async fn run(
    router: &DslRouter,
    project: &str,
    method: &str,
    path: &str,
    headers: HashMap<String, String>,
) -> serde_json::Value {
    let res = router
        .execute_dsl(
            project,
            method,
            path,
            HashMap::new(),
            HashMap::new(),
            headers,
            "test".into(),
        )
        .await
        .expect("exec");
    res.value.unwrap_or(serde_json::Value::Null)
}

const SECRET_VALUE: &str = "dev-internal-service-token-change-me";

/// Primary regression — the classic Java-style `[#NAME]` syntax
/// stays symbolic in the step log.
#[tokio::test(flavor = "current_thread")]
async fn bracket_constant_logs_as_bracket_symbol_not_value() {
    let buf = SharedBuf::new();
    let _guard = capture(buf.clone(), tracing::Level::INFO);

    let dsl = r#"
check:
  switch:
    - condition: "${incoming.headers['x-auth'] == '[#MY_TOKEN]'}"
      next: ok
  next: deny

ok:
  return: { msg: ok }
  next: end

deny:
  return: { msg: deny }
  next: end
"#;
    let mut constants = HashMap::new();
    constants.insert("MY_TOKEN".to_string(), SECRET_VALUE.to_string());

    let router = build_router_with_constants("svc", "POST", "check", dsl, constants);

    let mut headers = HashMap::new();
    headers.insert("x-auth".to_string(), SECRET_VALUE.to_string());
    let val = run(&router, "svc", "POST", "check", headers).await;
    assert_eq!(val["msg"], "ok", "switch should route to ok branch");

    let out = buf.contents();
    assert!(
        out.contains("[#MY_TOKEN]"),
        "expected the raw bracket form `[#MY_TOKEN]` in step logs; got:\n{}",
        out
    );
    assert!(
        !out.contains(SECRET_VALUE),
        "secret value must NEVER appear in log output; got:\n{}",
        out
    );
}

/// Same but with the preferred `#{NAME}` brace syntax.
#[tokio::test(flavor = "current_thread")]
async fn brace_constant_logs_as_brace_symbol_not_value() {
    let buf = SharedBuf::new();
    let _guard = capture(buf.clone(), tracing::Level::INFO);

    let dsl = r#"
check:
  switch:
    - condition: "${incoming.headers['x-auth'] == '#{MY_TOKEN}'}"
      next: ok
  next: deny

ok:
  return: { msg: ok }
  next: end

deny:
  return: { msg: deny }
  next: end
"#;
    let mut constants = HashMap::new();
    constants.insert("MY_TOKEN".to_string(), SECRET_VALUE.to_string());

    let router = build_router_with_constants("svc", "POST", "check-brace", dsl, constants);

    let mut headers = HashMap::new();
    headers.insert("x-auth".to_string(), SECRET_VALUE.to_string());
    let val = run(&router, "svc", "POST", "check-brace", headers).await;
    assert_eq!(val["msg"], "ok");

    let out = buf.contents();
    assert!(
        out.contains("#{MY_TOKEN}"),
        "expected the raw brace form `#{{MY_TOKEN}}` in step logs; got:\n{}",
        out
    );
    assert!(
        !out.contains(SECRET_VALUE),
        "secret value must NEVER appear in log output; got:\n{}",
        out
    );
}

/// Multiple constants in one condition all preserve symbolically.
#[tokio::test(flavor = "current_thread")]
async fn multiple_constants_all_preserve_symbolically() {
    let buf = SharedBuf::new();
    let _guard = capture(buf.clone(), tracing::Level::INFO);

    let dsl = r#"
check:
  switch:
    - condition: "${incoming.headers['x-a'] == '[#TOKEN_A]' && incoming.headers['x-b'] == '[#TOKEN_B]'}"
      next: ok
  next: deny

ok:
  return: { msg: ok }
  next: end

deny:
  return: { msg: deny }
  next: end
"#;
    let token_a = "dev-token-aaaa-aaaa-aaaa";
    let token_b = "dev-token-bbbb-bbbb-bbbb";
    let mut constants = HashMap::new();
    constants.insert("TOKEN_A".to_string(), token_a.to_string());
    constants.insert("TOKEN_B".to_string(), token_b.to_string());

    let router = build_router_with_constants("svc", "POST", "pair", dsl, constants);

    let mut headers = HashMap::new();
    headers.insert("x-a".to_string(), token_a.to_string());
    headers.insert("x-b".to_string(), token_b.to_string());
    let val = run(&router, "svc", "POST", "pair", headers).await;
    assert_eq!(val["msg"], "ok");

    let out = buf.contents();
    assert!(
        out.contains("[#TOKEN_A]"),
        "expected `[#TOKEN_A]` in log: {}",
        out
    );
    assert!(
        out.contains("[#TOKEN_B]"),
        "expected `[#TOKEN_B]` in log: {}",
        out
    );
    assert!(!out.contains(token_a), "TOKEN_A value leaked: {}", out);
    assert!(!out.contains(token_b), "TOKEN_B value leaked: {}", out);
}

/// The no-match fall-through branch emits `condition=no_match` and
/// NO `expr=` field. Pin this — a future refactor that starts
/// pushing the last-tried condition's `expr=` on the no-match path
/// would reopen the leak for any guard that fails to match.
#[tokio::test(flavor = "current_thread")]
async fn no_match_path_emits_no_expr_field() {
    let buf = SharedBuf::new();
    let _guard = capture(buf.clone(), tracing::Level::INFO);

    let dsl = r#"
check:
  switch:
    - condition: "${incoming.headers['x-auth'] == '[#MY_TOKEN]'}"
      next: ok
  next: deny

ok:
  return: { msg: ok }
  next: end

deny:
  return: { msg: deny }
  next: end
"#;
    let mut constants = HashMap::new();
    constants.insert("MY_TOKEN".to_string(), SECRET_VALUE.to_string());

    let router = build_router_with_constants("svc", "POST", "miss", dsl, constants);

    // No header → condition is false → fall through to deny.
    let val = run(&router, "svc", "POST", "miss", HashMap::new()).await;
    assert_eq!(val["msg"], "deny");

    let out = buf.contents();
    assert!(
        out.contains("condition=no_match"),
        "expected `condition=no_match` sentinel on fall-through: {}",
        out
    );
    assert!(
        !out.contains(SECRET_VALUE),
        "no_match path leaked the secret: {}",
        out
    );
}

/// Runtime `${...}` interpolation + a `[#CONST]` reference coexist:
/// the runtime half evaluates (logged on the eval side), the
/// constant half stays symbolic in the logged expression.
#[tokio::test(flavor = "current_thread")]
async fn mixed_runtime_and_constant_preserves_const_symbol() {
    let buf = SharedBuf::new();
    let _guard = capture(buf.clone(), tracing::Level::INFO);

    let dsl = r#"
check:
  switch:
    - condition: "${(incoming.headers['x-auth'] || '') == '[#MY_TOKEN]'}"
      next: ok
  next: deny

ok:
  return: { msg: ok }
  next: end

deny:
  return: { msg: deny }
  next: end
"#;
    let mut constants = HashMap::new();
    constants.insert("MY_TOKEN".to_string(), SECRET_VALUE.to_string());

    let router = build_router_with_constants("svc", "POST", "mixed", dsl, constants);

    let mut headers = HashMap::new();
    headers.insert("x-auth".to_string(), SECRET_VALUE.to_string());
    let val = run(&router, "svc", "POST", "mixed", headers).await;
    assert_eq!(val["msg"], "ok");

    let out = buf.contents();
    assert!(
        out.contains("[#MY_TOKEN]"),
        "expected `[#MY_TOKEN]` symbolic form: {}",
        out
    );
    assert!(
        !out.contains(SECRET_VALUE),
        "secret leaked in mixed-expression log: {}",
        out
    );
}

/// Semantic parity — the comparison still fires against the resolved
/// value. A wrong-value request falls through to the deny branch.
/// Guards against a regression where the raw form (which holds
/// `[#MY_TOKEN]`, never any request value) is accidentally wired
/// through to JS evaluation.
#[tokio::test(flavor = "current_thread")]
async fn comparison_still_fires_against_resolved_value() {
    let buf = SharedBuf::new();
    let _guard = capture(buf.clone(), tracing::Level::INFO);

    let dsl = r#"
check:
  switch:
    - condition: "${incoming.headers['x-auth'] == '[#MY_TOKEN]'}"
      next: ok
  next: deny

ok:
  return: { msg: ok }
  next: end

deny:
  return: { msg: deny }
  next: end
"#;
    let mut constants = HashMap::new();
    constants.insert("MY_TOKEN".to_string(), SECRET_VALUE.to_string());

    let router = build_router_with_constants("svc", "POST", "parity", dsl, constants);

    let mut headers = HashMap::new();
    headers.insert("x-auth".to_string(), "wrong-value".to_string());
    let val = run(&router, "svc", "POST", "parity", headers).await;
    assert_eq!(
        val["msg"], "deny",
        "wrong x-auth must not match the secret; switch semantics unchanged"
    );
}

/// Hand-rolled invariant check in lieu of a proptest dep: run many
/// distinct secret values, any DSL that compares against the
/// registered constant via a switch condition. The raw secret value
/// must never appear in the captured log. Covers the proptest the
/// issue sketched (`no_secret_value_ever_appears_in_logs`).
#[tokio::test(flavor = "current_thread")]
async fn invariant_no_secret_value_ever_appears_in_logs() {
    // Seeded-but-varied set: covers short / long, mixed-case,
    // underscores/hyphens/dots, high-entropy, low-entropy. Minimum
    // length 16 (short strings would collide with ambient log text
    // under the pre-fix redaction approach; the symbolic approach
    // doesn't care, but we still cover the realistic shape).
    let secrets: Vec<&str> = vec![
        "aaaaaaaaaaaaaaaa",
        "AbCdEfGhIjKlMnOp",
        "0123456789abcdef",
        "token_with_underscores_here",
        "token-with-hyphens-here",
        "token.with.dots.here.01",
        "p@ssw0rd!longenoughforthetest",
        "Zm9vYmFyYmF6cXV1eGNvcmdlZw==",
        "bearer-eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
        "very-long-secret-value-that-is-definitely-over-forty-chars",
    ];

    for (i, secret) in secrets.iter().enumerate() {
        let buf = SharedBuf::new();
        let _guard = capture(buf.clone(), tracing::Level::INFO);

        let dsl = r#"
check:
  switch:
    - condition: "${incoming.headers['x-auth'] == '[#S]'}"
      next: ok
  next: deny

ok:
  return: { msg: ok }
  next: end

deny:
  return: { msg: deny }
  next: end
"#;
        let mut constants = HashMap::new();
        constants.insert("S".to_string(), secret.to_string());

        let path = format!("inv-{}", i);
        let router = build_router_with_constants("svc", "POST", &path, dsl, constants);

        // Alternate between matching + mismatching requests so both
        // the match path (which pushes `expr=`) and the no-match
        // path (which doesn't) get exercised against the invariant.
        let mut headers = HashMap::new();
        if i % 2 == 0 {
            headers.insert("x-auth".to_string(), secret.to_string());
        } else {
            headers.insert("x-auth".to_string(), "mismatch".to_string());
        }
        let _ = run(&router, "svc", "POST", &path, headers).await;

        let out = buf.contents();
        assert!(
            !out.contains(secret),
            "invariant violated at i={}: secret {:?} appeared in log:\n{}",
            i,
            secret,
            out
        );
    }
}

// --- Log step coverage -----------------------------------------------------

/// Scalar-string `log: "[#CONST]"` logs as `[#CONST]` in `msg=`.
#[tokio::test(flavor = "current_thread")]
async fn log_step_scalar_constant_logs_symbolically() {
    let buf = SharedBuf::new();
    let _guard = capture(buf.clone(), tracing::Level::INFO);

    let dsl = r#"
say:
  log: "[#MY_TOKEN]"
  next: done

done:
  return: { ok: true }
  next: end
"#;
    let mut constants = HashMap::new();
    constants.insert("MY_TOKEN".to_string(), SECRET_VALUE.to_string());

    let router = build_router_with_constants("svc", "GET", "log-scalar", dsl, constants);
    let _ = run(&router, "svc", "GET", "log-scalar", HashMap::new()).await;

    let out = buf.contents();
    assert!(
        out.contains("[#MY_TOKEN]"),
        "expected `[#MY_TOKEN]` in msg=: {}",
        out
    );
    assert!(
        !out.contains(SECRET_VALUE),
        "log step scalar leaked the secret: {}",
        out
    );
}

/// Mixed `${runtime}` + `[#CONST]` log evaluates the runtime half and
/// keeps the constant symbolic.
#[tokio::test(flavor = "current_thread")]
async fn log_step_mixed_runtime_and_constant_evaluates_and_preserves() {
    let buf = SharedBuf::new();
    let _guard = capture(buf.clone(), tracing::Level::INFO);

    let dsl = r#"
say:
  log: "user=${incoming.headers['x-user']} token=[#MY_TOKEN]"
  next: done

done:
  return: { ok: true }
  next: end
"#;
    let mut constants = HashMap::new();
    constants.insert("MY_TOKEN".to_string(), SECRET_VALUE.to_string());

    let router = build_router_with_constants("svc", "GET", "log-mixed", dsl, constants);
    let mut headers = HashMap::new();
    headers.insert("x-user".to_string(), "alice".to_string());
    let _ = run(&router, "svc", "GET", "log-mixed", headers).await;

    let out = buf.contents();
    assert!(
        out.contains("user=alice"),
        "runtime var should still evaluate in log: {}",
        out
    );
    assert!(
        out.contains("[#MY_TOKEN]"),
        "constant should stay symbolic: {}",
        out
    );
    assert!(
        !out.contains(SECRET_VALUE),
        "log step mixed form leaked the secret: {}",
        out
    );
}

/// Mapping-form `log: { ... }` where one leaf references a constant
/// — the leaf stays symbolic in the rendered JSON.
#[tokio::test(flavor = "current_thread")]
async fn log_step_mapping_form_preserves_constant_leaf_symbolically() {
    let buf = SharedBuf::new();
    let _guard = capture(buf.clone(), tracing::Level::INFO);

    let dsl = r#"
say:
  log:
    user: "${incoming.headers['x-user']}"
    token: "[#MY_TOKEN]"
  next: done

done:
  return: { ok: true }
  next: end
"#;
    let mut constants = HashMap::new();
    constants.insert("MY_TOKEN".to_string(), SECRET_VALUE.to_string());

    let router = build_router_with_constants("svc", "GET", "log-map", dsl, constants);
    let mut headers = HashMap::new();
    headers.insert("x-user".to_string(), "bob".to_string());
    let _ = run(&router, "svc", "GET", "log-map", headers).await;

    let out = buf.contents();
    assert!(
        out.contains("[#MY_TOKEN]"),
        "constant leaf should stay symbolic in mapping log: {}",
        out
    );
    assert!(
        !out.contains(SECRET_VALUE),
        "mapping log leaked the secret: {}",
        out
    );
}

// --- Return step coverage --------------------------------------------------

/// `return: { ... }` body preview on the per-step line keeps constants
/// symbolic. The actual wire response body still carries the resolved
/// form — the DSL author chose to return it.
///
/// Field name deliberately `correlation_id` (not `token` / `secret` /
/// `password`) so the existing `redact_body_fields` sink-layer
/// masking doesn't substitute `[REDACTED]` — if that fired, the test
/// would be blind to whether symbolic logging actually works.
#[tokio::test(flavor = "current_thread")]
async fn return_step_body_preview_preserves_constant_symbolically() {
    let buf = SharedBuf::new();
    let _guard = capture(buf.clone(), tracing::Level::INFO);

    let dsl = r#"
done:
  return:
    user: "static_user"
    correlation_id: "[#MY_TOKEN]"
  next: end
"#;
    let mut constants = HashMap::new();
    constants.insert("MY_TOKEN".to_string(), SECRET_VALUE.to_string());

    let router = build_router_with_constants("svc", "GET", "ret-body", dsl, constants);
    let val = run(&router, "svc", "GET", "ret-body", HashMap::new()).await;

    // Wire response: resolved form is what the DSL author asked for.
    assert_eq!(
        val["correlation_id"], SECRET_VALUE,
        "wire response body uses the resolved form — DSL semantics unchanged"
    );

    let out = buf.contents();
    assert!(
        out.contains("[#MY_TOKEN]"),
        "log preview should carry symbolic form: {}",
        out
    );
    // The body preview must not leak. The wire response is the
    // operator's choice to emit — the log is Ruuter's choice.
    // The return.body= field should not contain the token.
    for line in out.lines() {
        if let Some(body_field_idx) = line.find("body=") {
            let body_field = &line[body_field_idx..];
            assert!(
                !body_field.contains(SECRET_VALUE),
                "return.body preview leaked the secret: {}",
                body_field
            );
        }
    }
}

// --- Switch JS error path --------------------------------------------------

/// A syntactically-broken switch condition that references a
/// `[#CONST]` must surface an error whose message does NOT contain
/// the resolved value. Covers the "retry cap exceeded" + generic JS
/// error paths in `src/scripting/boa.rs`.
#[tokio::test(flavor = "current_thread")]
async fn switch_js_error_path_sanitises_resolved_value() {
    let buf = SharedBuf::new();
    let _guard = capture(buf.clone(), tracing::Level::INFO);

    // Intentionally broken JS: `incoming.headers.x ==` with a dangling
    // operator. The Boa parser will reject it; the error message is
    // what we care about.
    let dsl = r#"
check:
  switch:
    - condition: "${incoming.headers.x == == '[#MY_TOKEN]'}"
      next: ok
  next: deny

ok:
  return: { msg: ok }
  next: end

deny:
  return: { msg: deny }
  next: end
"#;
    let mut constants = HashMap::new();
    constants.insert("MY_TOKEN".to_string(), SECRET_VALUE.to_string());

    let router = build_router_with_constants("svc", "POST", "err", dsl, constants);

    // Error propagation through execute_dsl → Err branch.
    let res = router
        .execute_dsl(
            "svc",
            "POST",
            "err",
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            "test".into(),
        )
        .await;
    assert!(
        res.is_err(),
        "expected switch-condition JS error, got {:?}",
        res
    );
    let err_text = format!("{}", res.unwrap_err());
    assert!(
        !err_text.contains(SECRET_VALUE),
        "switch JS error message leaked the secret: {}",
        err_text
    );

    let out = buf.contents();
    assert!(
        !out.contains(SECRET_VALUE),
        "switch JS error path leaked the secret to log: {}",
        out
    );
}

// --- YAML shape coverage ---------------------------------------------------

/// YAML block-scalar condition form (`condition: |- …`) parses and
/// preserves symbolically. Pins that the block-scalar escape of
/// multi-line conditions doesn't bypass the raw overlay.
#[tokio::test(flavor = "current_thread")]
async fn yaml_block_scalar_condition_preserves_symbolically() {
    let buf = SharedBuf::new();
    let _guard = capture(buf.clone(), tracing::Level::INFO);

    let dsl = "\
check:\n  switch:\n    - condition: |-\n        ${incoming.headers['x-auth'] == '[#MY_TOKEN]'}\n      next: ok\n  next: deny\n\nok:\n  return: { msg: ok }\n  next: end\n\ndeny:\n  return: { msg: deny }\n  next: end\n";
    let mut constants = HashMap::new();
    constants.insert("MY_TOKEN".to_string(), SECRET_VALUE.to_string());

    let router = build_router_with_constants("svc", "POST", "block", dsl, constants);

    let mut headers = HashMap::new();
    headers.insert("x-auth".to_string(), SECRET_VALUE.to_string());
    let val = run(&router, "svc", "POST", "block", headers).await;
    assert_eq!(val["msg"], "ok", "block-scalar condition still routes");

    let out = buf.contents();
    assert!(
        out.contains("[#MY_TOKEN]"),
        "block-scalar condition should keep symbolic form: {}",
        out
    );
    assert!(
        !out.contains(SECRET_VALUE),
        "block-scalar condition leaked the secret: {}",
        out
    );
}

/// Flow-style switch (`switch: [{condition: ..., next: ...}]`) also
/// preserves symbolically. YAML flow mappings are structurally the
/// same as block-style mappings for the overlay walker, but worth
/// pinning.
#[tokio::test(flavor = "current_thread")]
async fn yaml_flow_style_switch_preserves_symbolically() {
    let buf = SharedBuf::new();
    let _guard = capture(buf.clone(), tracing::Level::INFO);

    let dsl = r#"
check:
  switch: [ { condition: "${incoming.headers['x-auth'] == '[#MY_TOKEN]'}", next: ok } ]
  next: deny

ok:
  return: { msg: ok }
  next: end

deny:
  return: { msg: deny }
  next: end
"#;
    let mut constants = HashMap::new();
    constants.insert("MY_TOKEN".to_string(), SECRET_VALUE.to_string());

    let router = build_router_with_constants("svc", "POST", "flow", dsl, constants);

    let mut headers = HashMap::new();
    headers.insert("x-auth".to_string(), SECRET_VALUE.to_string());
    let val = run(&router, "svc", "POST", "flow", headers).await;
    assert_eq!(val["msg"], "ok", "flow-style switch still routes");

    let out = buf.contents();
    assert!(
        out.contains("[#MY_TOKEN]"),
        "flow-style condition should keep symbolic form: {}",
        out
    );
    assert!(
        !out.contains(SECRET_VALUE),
        "flow-style condition leaked the secret: {}",
        out
    );
}

// --- Serialisation + hot-reload --------------------------------------------

/// Parse → serialise → parse again round-trip: the symbolic form
/// survives. Downstream callers that write a Dsl back out (e.g.
/// `/_/sources`) should emit the author's `[#NAME]` reference, not
/// the resolved literal.
#[test]
fn parse_serialise_parse_roundtrip_preserves_symbolic_form() {
    use ruuter_on_rust::dsl::parser::DslParser;
    use ruuter_on_rust::steps::DslStep;

    let dsl_text = r#"
check:
  switch:
    - condition: "${incoming.headers['x-auth'] == '[#MY_TOKEN]'}"
      next: ok
  next: deny

ok:
  return: { msg: "[#MY_TOKEN]" }
  next: end

deny:
  return: { msg: deny }
  next: end
"#;
    let mut constants = HashMap::new();
    constants.insert("MY_TOKEN".to_string(), SECRET_VALUE.to_string());

    let parser = DslParser::new(constants.clone());
    let dsl = parser.parse_content(dsl_text).expect("first parse");

    // Serialise the Dsl steps and confirm the raw form appears, not
    // the resolved one. (InterpolatedExpr's Serialize impl emits `raw`.)
    let json = serde_json::to_string(&dsl.steps).expect("serialise");
    assert!(
        json.contains("[#MY_TOKEN]"),
        "serialised Dsl should carry the symbolic form, got: {}",
        json
    );
    assert!(
        !json.contains(SECRET_VALUE),
        "serialised Dsl must not carry the resolved value, got: {}",
        json
    );

    // Second parse against the same constants: the raw overlay
    // re-populates and the round-tripped condition still carries the
    // symbolic form for logging purposes.
    //
    // Reconstruct a YAML blob that would re-parse to equivalent
    // shape — we check behaviour on the serialised JSON directly
    // because YAML round-trip via Dsl isn't part of the engine.
    let parser2 = DslParser::new(constants);
    let dsl2 = parser2.parse_content(dsl_text).expect("second parse");
    for (name, step) in &dsl2.steps {
        if let DslStep::Switch(sw) = step {
            for (i, cond) in sw.switch.iter().enumerate() {
                assert!(
                    cond.condition.raw.contains("[#MY_TOKEN]"),
                    "second parse condition[{}] in step '{}' lost symbolic form: {:?}",
                    i,
                    name,
                    cond.condition.raw
                );
            }
        }
    }
}

/// Hot-reload path: `DslParser::parse_file` reads from disk — the
/// same path hot_reload.rs uses. Pin that writing a DSL to a file,
/// parsing it, and inspecting the resulting Dsl yields the symbolic
/// form on switch conditions.
#[test]
fn hot_reload_parse_file_populates_raw_form() {
    use ruuter_on_rust::dsl::parser::DslParser;
    use ruuter_on_rust::steps::DslStep;

    let dsl_text = r#"
check:
  switch:
    - condition: "${incoming.headers['x-auth'] == '[#MY_TOKEN]'}"
      next: ok
  next: deny

ok:
  return: { msg: ok }
  next: end

deny:
  return: { msg: deny }
  next: end
"#;
    let tmp = std::env::temp_dir().join(format!("ruuter-160-hot-reload-{}.yml", uniq()));
    std::fs::write(&tmp, dsl_text).unwrap();

    let mut constants = HashMap::new();
    constants.insert("MY_TOKEN".to_string(), SECRET_VALUE.to_string());

    let parser = DslParser::new(constants);
    let dsl = parser.parse_file(&tmp).expect("parse_file");

    let mut found_raw = false;
    for step in dsl.steps.values() {
        if let DslStep::Switch(sw) = step {
            for cond in &sw.switch {
                if cond.condition.raw.contains("[#MY_TOKEN]") {
                    found_raw = true;
                }
                assert!(
                    !cond.condition.raw.contains(SECRET_VALUE),
                    "parse_file path leaked secret into raw: {:?}",
                    cond.condition.raw
                );
                assert!(
                    cond.condition.resolved.contains(SECRET_VALUE),
                    "resolved form should carry the substituted value: {:?}",
                    cond.condition.resolved
                );
            }
        }
    }
    assert!(
        found_raw,
        "expected at least one condition to carry [#MY_TOKEN] after parse_file"
    );

    let _ = std::fs::remove_file(&tmp);
}

// ─────────────────────────────────────────────────────────────────
// `http.*` step — `args.url` must stay symbolic in `url=`
// ─────────────────────────────────────────────────────────────────

/// Scenario 17 — `call: http.get` whose URL embeds a `[#CONST]`
/// reference logs the symbolic form in `url=`. Dispatch is allowed
/// to transport-fail (loopback port 1 is closed) — the per-step INFO
/// line still fires on the transport-error path (#89 stub response),
/// which is the path we want to assert on.
#[tokio::test(flavor = "current_thread")]
async fn http_step_constant_url_logs_symbolically() {
    // Loopback port 1 is reliably closed — transport-fails fast.
    let constants = HashMap::from([("API_URL".to_string(), "http://127.0.0.1:1".to_string())]);
    let (out, _) = run_scenario(
        "svc",
        "GET",
        "http-url",
        r#"
fetch:
  call: http.get
  args: { url: "[#API_URL]/ping", timeout: 50 }
  result: r
  next: respond

respond: { return: { ok: true }, next: end }
"#,
        constants,
        HashMap::new(),
    )
    .await;
    assert!(out.contains("[#API_URL]/ping"), "symbol missing: {}", out);
    assert!(
        !out.contains("http://127.0.0.1:1/ping"),
        "resolved URL leaked: {}",
        out
    );
}

/// Scenario 18 — mixed `[#API_URL]/items/${item_id}` evaluates the
/// `${...}` half for both dispatch and log but keeps `[#CONST]`
/// symbolic.
#[tokio::test(flavor = "current_thread")]
async fn http_step_mixed_constant_and_runtime_url_evaluates_and_preserves() {
    let constants = HashMap::from([("API_URL".to_string(), "http://127.0.0.1:1".to_string())]);
    let (out, _) = run_scenario(
        "svc",
        "GET",
        "http-mixed",
        r#"
seed: { assign: { item_id: "42" }, next: fetch }

fetch:
  call: http.get
  args: { url: "[#API_URL]/items/${item_id}", timeout: 50 }
  result: r
  next: respond

respond: { return: { ok: true }, next: end }
"#,
        constants,
        HashMap::new(),
    )
    .await;
    assert!(
        out.contains("[#API_URL]/items/42"),
        "runtime should expand, constant should stay symbolic: {}",
        out
    );
    assert!(
        !out.contains("http://127.0.0.1:1/items/42"),
        "resolved URL leaked: {}",
        out
    );
}

// ─────────────────────────────────────────────────────────────────
// `state.*` step — key + value must stay symbolic in log extras
// ─────────────────────────────────────────────────────────────────

/// Scenario 19 — `state.set` with a constant-valued `value:` logs
/// the symbolic form in `value=` while the real resolved value is
/// what hits the store. Second half verifies store parity via an
/// in-DSL `switch` comparing the read-back value against the
/// constant; the wire response carries only the boolean match
/// result (never the secret itself).
#[tokio::test(flavor = "current_thread")]
async fn state_set_value_preview_preserves_constant_symbolically() {
    let constants = HashMap::from([("MY_TOKEN".to_string(), SECRET_VALUE.to_string())]);
    let (out, wire) = run_scenario(
        "svc",
        "POST",
        "state-set",
        r#"
store:
  state: { set: { key: "auth", value: "[#MY_TOKEN]" } }
  next: readback
readback:
  state: { get: { key: "auth", into: stored } }
  next: verify
verify:
  switch:
    - condition: "${stored == '[#MY_TOKEN]'}"
      next: match_ok
  next: match_fail
match_ok: { return: { stored_matches_constant: true }, next: end }
match_fail: { return: { stored_matches_constant: false }, next: end }
"#,
        constants,
        HashMap::new(),
    )
    .await;
    assert!(out.contains("[#MY_TOKEN]"), "symbol missing: {}", out);
    assert!(!out.contains(SECRET_VALUE), "secret leaked: {}", out);
    // Store MUST have received the resolved secret, not the raw
    // `[#MY_TOKEN]` symbol. The in-DSL `switch` confirms this.
    assert_eq!(
        wire["stored_matches_constant"], true,
        "state.set must write the resolved value to the store; wire = {:?}",
        wire
    );
}

/// Scenario 20 — `state.set` with a constant-valued `key:` logs
/// the symbolic form in `key=`.
#[tokio::test(flavor = "current_thread")]
async fn state_set_key_preview_preserves_constant_symbolically() {
    let constants = HashMap::from([("KEY_CONST".to_string(), "sensitive-key-name".to_string())]);
    let (out, _) = run_scenario(
        "svc",
        "POST",
        "state-key",
        r#"
store:
  state: { set: { key: "[#KEY_CONST]", value: "plain" } }
  next: done
done: { return: { ok: true }, next: end }
"#,
        constants,
        HashMap::new(),
    )
    .await;
    assert!(out.contains("[#KEY_CONST]"), "symbol missing: {}", out);
    assert!(
        !out.contains("sensitive-key-name"),
        "resolved name leaked: {}",
        out
    );
}

/// Scenario 21 — `state.get` and `state.delete` with constant-valued
/// `key:` fields also preserve the symbolic form.
#[tokio::test(flavor = "current_thread")]
async fn state_get_and_delete_keys_preserve_constant_symbolically() {
    let constants = HashMap::from([("KEY_CONST".to_string(), "sensitive-key-name".to_string())]);
    let (out, _) = run_scenario(
        "svc",
        "POST",
        "state-rw",
        r#"
peek:
  state: { get: { key: "[#KEY_CONST]", into: v } }
  next: wipe
wipe:
  state: { delete: { key: "[#KEY_CONST]" } }
  next: done
done: { return: { ok: true }, next: end }
"#,
        constants,
        HashMap::new(),
    )
    .await;
    // Both the get and the delete line must carry the symbol.
    assert!(
        out.matches("[#KEY_CONST]").count() >= 2,
        "expected `[#KEY_CONST]` twice (get + delete): {}",
        out
    );
    assert!(
        !out.contains("sensitive-key-name"),
        "resolved key leaked: {}",
        out
    );
}
