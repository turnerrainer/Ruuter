//! h2ck.me T-33 — end-to-end regression tests for URL-template
//! path-traversal. Each test registers a mock on the "ESCAPE PATH" and
//! a mock on the "EXPECTED PATH" (under the author-intended prefix).
//! Pre-fix the `escape` mock fires (the attack lands). Post-fix the
//! `expected` mock fires with the attacker's input rendered as a
//! percent-encoded path segment.
//!
//! Variants covered (see `v1/BREAK-TESTS/findings/<ts>/url_normalisation_probe.md`):
//!   V1 plain `..`, V2 `%2e%2e`, V3 `%2E%2E`, V4 mixed `.%2e`,
//!   V5 `\` (WHATWG special-scheme quirk), V6 `?` query injection,
//!   V7 `#` fragment truncation.
//!
//! The `parallel_http` step shares the same interpolator; one
//! parallel-fan-out variant is tested too.

#![allow(clippy::field_reassign_with_default)]

use axum::body::{to_bytes, Body};
use axum::http::Request;
use ruuter_on_rust::config::AppConfig;
use ruuter_on_rust::dsl::loader::DslLoader;
use ruuter_on_rust::http_client::HttpClient;
use ruuter_on_rust::router::DslRouter;
use ruuter_on_rust::state::StateStore;
use ruuter_on_rust::steps::engine::StepEngine;
use ruuter_on_rust::ws::WsRegistry;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

fn write_dsl(dsl_root: &Path, rel: &str, body: &str) {
    let path = dsl_root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn build_router(dsl_root: &Path) -> Arc<DslRouter> {
    let mut config = AppConfig::default();
    config.config_path = dsl_root.to_path_buf();
    // mockito runs on 127.0.0.1 — needs this.
    config.internal_requests.block_private_networks = false;
    let loader = DslLoader::new(config.clone(), HashMap::new());
    let loaded = loader.load_everything().expect("initial load");
    let http = Arc::new(arc_swap::ArcSwap::from_pointee(loaded.http));
    let guards = Arc::new(arc_swap::ArcSwap::from_pointee(loaded.guards));
    let state = StateStore::new();
    let ws = WsRegistry::new();
    let engine = StepEngine::new(
        HttpClient::new(&config),
        ruuter_on_rust::steps::engine::empty_shared_guards(),
        config.guards.mode,
    )
    .with_ws_registry(ws.clone())
    .with_dsls_shared(http.clone());
    Arc::new(DslRouter::from_shared(
        http, guards, config, state, ws, engine,
    ))
}

async fn get(router: Arc<DslRouter>, path_and_query: &str) -> (u16, String) {
    let req = Request::builder()
        .method("GET")
        .uri(path_and_query)
        .body(Body::empty())
        .unwrap();
    let resp = router
        .build_axum_router_from_arc()
        .oneshot(req)
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

// ─────────────────────────────────────────────────────────────────
// Scenario helper: author template points at `/users/${incoming.params.id}`.
// Caller passes a `?id=<attacker-input>` query. The function returns the
// URL that the mock server actually received (path_and_query).
// ─────────────────────────────────────────────────────────────────

/// Standalone harness around the T-33 variant table. Spawns a mockito
/// server, wires a DSL whose `http.get` points at
/// `{mock}/users/${incoming.params.id}`, calls it with `?id=<input>`,
/// and asserts: (a) exactly one request landed under `/users/`, (b)
/// zero requests landed at `/escape-target`. The percent-encoding of
/// the substituted segment is covered by the unit tests in
/// `src/steps/url_interp.rs`; here we only pin the integration
/// contract that the ESCAPE SURFACE is not reachable.
async fn exercise_path_substitution(variant_label: &str, attacker_input: &str) {
    let mut server = mockito::Server::new_async().await;
    let expected_prefix = server
        .mock("GET", mockito::Matcher::Regex("^/users/.+$".into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"ok":"expected"}"#)
        .expect(1)
        .create_async()
        .await;
    let escape_target = server
        .mock("GET", "/escape-target")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"ok":"escape"}"#)
        .expect(0)
        .create_async()
        .await;

    let tmp = TempDir::new().unwrap();
    let base_url = server.url();
    write_dsl(
        tmp.path(),
        "svc/GET/fetch.yml",
        &format!(
            r#"
fetch:
  call: http.get
  args:
    url: "{base}/users/${{incoming.params.id}}"
  result: r
  next: reply
reply:
  return: "${{r.response.body.ok}}"
  status: 200
"#,
            base = base_url
        ),
    );

    // axum terminates the URI at an unencoded `#`; encode it so the
    // query-parser layer still sees a literal `#` inside the value.
    let safe_input = attacker_input.replace('#', "%23");
    let caller_path = format!("/svc/fetch?id={}", safe_input);

    let (status, body) = get(build_router(tmp.path()), &caller_path).await;
    assert_eq!(
        status, 200,
        "[{}] DSL run should succeed; got {} body={}",
        variant_label, status, body
    );
    assert!(
        body.contains("expected"),
        "[{}] DSL returned the wrong mock's body: {}",
        variant_label,
        body
    );
    expected_prefix.assert_async().await;
    escape_target.assert_async().await;
}

// ─────────────────────────────────────────────────────────────────
// V1 — plain `..` traversal.
// ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t33_v1_plain_dotdot_in_path_does_not_escape() {
    exercise_path_substitution("V1", "../../../escape-target").await;
}

// ─────────────────────────────────────────────────────────────────
// V2 — percent-encoded dot segments (lowercase `%2e`).
// ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t33_v2_lowercase_percent_dotdot_is_double_encoded() {
    exercise_path_substitution("V2", "%2e%2e/%2e%2e/escape-target").await;
}

// ─────────────────────────────────────────────────────────────────
// V3 — uppercase percent-encoded dot segments (`%2E`).
// ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t33_v3_uppercase_percent_dotdot_is_double_encoded() {
    exercise_path_substitution("V3", "%2E%2E/%2E%2E/escape-target").await;
}

// ─────────────────────────────────────────────────────────────────
// V4 — mixed `.%2e` segments.
// ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t33_v4_mixed_dot_and_percent_encoded_dot_does_not_escape() {
    exercise_path_substitution("V4", ".%2e/.%2e/escape-target").await;
}

// ─────────────────────────────────────────────────────────────────
// V5 — backslash traversal (WHATWG treats `\` as `/` for special
// schemes).
// ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t33_v5_backslash_traversal_is_encoded() {
    exercise_path_substitution("V5", "..\\..\\escape-target").await;
}

// ─────────────────────────────────────────────────────────────────
// V6 — `?`-smuggling: a `?` inside the substitution must NOT become
// a query-string delimiter that clobbers the author's intended query
// (or, as here, injects a query where the author wrote none).
// ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t33_v6_question_mark_does_not_split_into_query() {
    exercise_path_substitution("V6", "..?injected=1").await;
}

// ─────────────────────────────────────────────────────────────────
// V7 — `#`-truncation: a `#` inside the substitution must NOT become
// a fragment delimiter (which would silently truncate the request
// URL on the wire — the audit trail would show one URL, the request
// would hit another).
// ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t33_v7_hash_does_not_truncate_as_fragment() {
    exercise_path_substitution("V7", "..#escape-target").await;
}

// ─────────────────────────────────────────────────────────────────
// Boundary — a legitimate value round-trips verbatim (percent-
// encoding is a no-op for safe chars).
// ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t33_boundary_legitimate_value_round_trips() {
    exercise_path_substitution("boundary", "alice-42").await;
}

// ─────────────────────────────────────────────────────────────────
// parallel_http parity — same encoder, same step shape.
// ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t33_parallel_http_dotdot_in_peer_url_does_not_escape() {
    let mut server = mockito::Server::new_async().await;
    let expected = server
        .mock("GET", mockito::Matcher::Regex("^/users/.+$".into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"ok":true}"#)
        .expect_at_least(1)
        .create_async()
        .await;
    let escape = server
        .mock("GET", "/escape-target")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"ok":"escape"}"#)
        .expect(0)
        .create_async()
        .await;

    let tmp = TempDir::new().unwrap();
    let base_url = server.url();
    write_dsl(
        tmp.path(),
        "svc/GET/fanout.yml",
        &format!(
            r#"
init:
  assign:
    peers:
      - {{ id: "../../../escape-target" }}
  next: fan
fan:
  parallel_http:
    call: http.get
    peers: "${{peers}}"
    args:
      url: "{base}/users/${{peer.id}}"
    aggregate: collect_ok
    result: results
  next: reply
reply:
  return: "${{results}}"
  wrapper: false
  status: 200
"#,
            base = base_url
        ),
    );

    let (status, _body) = get(build_router(tmp.path()), "/svc/fanout").await;
    assert_eq!(status, 200);
    expected.assert_async().await;
    escape.assert_async().await;
}
