//! h2ck.me T-34 — the two UDS short-circuits (explicit `unix://` and
//! `host_alias_map` host-rewrite) must honour the operator's
//! `internal_requests.allowed_urls` allowlist. Pre-fix, both bypassed
//! `check_ssrf` entirely, so a DSL that let the caller supply the URL
//! (`url: "${incoming.body.target}"`) could reach any socket on disk.
//!
//! Policy under the fix:
//!   - Empty allowlist → unchanged (no-op; back-compat).
//!   - Non-empty allowlist → every outbound URL must match an entry.
//!     For `unix://`, entries are literal prefixes of the URL string.
//!
//! The ONE socket this test needs is a Unix socket that the OS will
//! refuse to connect to — the test never completes a real HTTP
//! handshake. What matters is the ORDER of events: the allowlist gate
//! must fire BEFORE Ruuter attempts the UDS connect. We assert this by
//! inspecting the DSL error shape.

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

fn build_router_with_allowlist(dsl_root: &Path, allowed_urls: Vec<String>) -> Arc<DslRouter> {
    let mut config = AppConfig::default();
    config.config_path = dsl_root.to_path_buf();
    config.internal_requests.block_private_networks = false;
    config.internal_requests.allowed_urls = allowed_urls;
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

async fn post_json(router: Arc<DslRouter>, path: &str, body: &str) -> (u16, String) {
    let req = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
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

/// DSL that exposes a pass-through pattern (`url: "${incoming.body.target}"`)
/// — the realistic shape of a DSL that would let T-34 fire on a prod
/// deployment. The step reports the HTTP client error verbatim via the
/// `error:` branch so the test can inspect the message shape.
const PASS_THROUGH_DSL: &str = r#"
fetch:
  call: http.get
  args:
    url: "${incoming.body.target}"
  result: r
  error: on_error
  next: reply
on_error:
  return:
    error: "${r.response.error}"
    body: "${r.response.body}"
  status: 500
reply:
  return: "${r.response.body}"
  status: 200
"#;

// ─────────────────────────────────────────────────────────────────
// T-34 primary — `unix://` URL submitted by caller must be blocked
// when the operator has set an http-only allowlist.
// ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t34_unix_scheme_rejected_when_allowlist_is_http_only() {
    let tmp = TempDir::new().unwrap();
    write_dsl(tmp.path(), "svc/POST/fetch.yml", PASS_THROUGH_DSL);
    let router =
        build_router_with_allowlist(tmp.path(), vec!["https://api.example.com".to_string()]);

    // Attacker-controlled URL — a `unix://` scheme that pre-fix would
    // route straight to UDS code without checking the allowlist.
    let (_status, body) = post_json(
        router,
        "/svc/fetch",
        r#"{"target":"unix:///tmp/ruuter-t34-attack.sock/foo"}"#,
    )
    .await;
    // Either the step hits the error branch (500 with the error body)
    // or the whole pipeline rolls to a 400/500 — what matters is that
    // the response SHOULD NOT look like a successful UDS read. The
    // concrete allow-list rejection shape:
    assert!(
        body.contains("not in internal_requests.allowed_urls"),
        "expected allowlist rejection; got: {body}"
    );
    // Sanity: the attacker's socket path MUST NOT appear in the error
    // — the engine should log the URL but the key signal is the
    // rejection phrase.
    assert!(
        !body.contains("\"ok\":true"),
        "attack landed successfully: {body}"
    );
}

// ─────────────────────────────────────────────────────────────────
// T-34 — host_alias_map path must also enforce the allowlist. Here
// we don't configure any aliases (needs a real socket to configure)
// — the test case is simply that an http://<unknown-alias> URL under
// a path-scoped allowlist entry is still rejected because the host
// doesn't match. This covers the common case that a path-scoped
// allowlist is believed to be the source of truth.
// ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t34_http_unknown_host_rejected_under_path_scoped_allowlist() {
    let tmp = TempDir::new().unwrap();
    write_dsl(tmp.path(), "svc/POST/fetch.yml", PASS_THROUGH_DSL);
    let router = build_router_with_allowlist(
        tmp.path(),
        vec!["https://api.example.com/users/".to_string()],
    );
    let (_status, body) = post_json(
        router,
        "/svc/fetch",
        r#"{"target":"http://api.evil.com/users/42"}"#,
    )
    .await;
    assert!(
        body.contains("not in internal_requests.allowed_urls"),
        "allowlist rejection expected; got: {body}"
    );
}

// ─────────────────────────────────────────────────────────────────
// Boundary — empty allowlist preserves the pre-fix permissive
// behaviour for `unix://`. The operator opts into permissive mode by
// not setting `allowed_urls` at all; the fix is a tightening,
// NOT a new default. Covers back-compat for existing tests that use
// `unix://` without an allowlist (uds_transport.rs, etc).
// ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t34_empty_allowlist_preserves_backcompat_for_unix_scheme() {
    let tmp = TempDir::new().unwrap();
    write_dsl(tmp.path(), "svc/POST/fetch.yml", PASS_THROUGH_DSL);
    let router = build_router_with_allowlist(tmp.path(), vec![]);
    let (_status, body) = post_json(
        router,
        "/svc/fetch",
        r#"{"target":"unix:///tmp/nonexistent-ruuter-t34.sock/foo"}"#,
    )
    .await;
    // No allowlist → no rejection on the URL-shape side. The step
    // gets as far as attempting to connect to the (nonexistent) UDS
    // socket, which fails with a UDS / transport-level error — NOT an
    // allowlist rejection.
    assert!(
        !body.contains("not in internal_requests.allowed_urls"),
        "empty allowlist must NOT reject; got: {body}"
    );
}

// ─────────────────────────────────────────────────────────────────
// Opt-in — operator who DOES intend to allow a specific `unix://`
// target can write it as a prefix entry. Target URL that matches
// the prefix passes the allowlist (then fails later at UDS connect
// because the socket doesn't exist — we only care that the allowlist
// gate passed, not that the socket resolved).
// ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn t34_unix_scheme_allowed_when_prefix_matches() {
    let tmp = TempDir::new().unwrap();
    write_dsl(tmp.path(), "svc/POST/fetch.yml", PASS_THROUGH_DSL);
    let router = build_router_with_allowlist(
        tmp.path(),
        vec!["unix:///tmp/ruuter-t34-permitted.sock".to_string()],
    );
    let (_status, body) = post_json(
        router,
        "/svc/fetch",
        r#"{"target":"unix:///tmp/ruuter-t34-permitted.sock/health"}"#,
    )
    .await;
    assert!(
        !body.contains("not in internal_requests.allowed_urls"),
        "opt-in unix:// must pass the allowlist; got: {body}"
    );
}
