//! Acceptance test for the `http.patch` DSL step (task 023).
//!
//! Every case proves the outgoing HTTP method is literally PATCH and
//! that the response shape reaches the caller intact.

use indexmap::IndexMap;
use ruuter_on_rust::config::AppConfig;
use ruuter_on_rust::context::ExecutionContext;
use ruuter_on_rust::dsl::Dsl;
use ruuter_on_rust::http_client::HttpClient;
use ruuter_on_rust::steps::engine::StepEngine;
use ruuter_on_rust::steps::{DslStep, HttpArgs, HttpStep};
use serde_json::json;
use std::collections::HashMap;

async fn run_patch(url: String, timeout_ms: Option<u64>) -> Result<serde_json::Value, String> {
    let mut steps: IndexMap<String, DslStep> = IndexMap::new();
    steps.insert(
        "call".into(),
        DslStep::Http(HttpStep {
            call: "http.patch".into(),
            args: HttpArgs {
                url,
                url_resolved: None,
                body: Some(json!({"note": "ratchet"})),
                query: None,
                headers: None,
                content_type: None,
            },
            result: Some("out".into()),
            next: Some("end".into()),
            error: None,
            timeout: timeout_ms,
            base: Default::default(),
        }),
    );
    let dsl = Dsl::new(steps);

    let mut cfg = AppConfig::default();
    // The mockito fixture binds on 127.0.0.1; disable the N4 default
    // private-network block so the acceptance test can hit it.
    cfg.internal_requests.block_private_networks = false;
    let engine = StepEngine::new(
        HttpClient::new(&cfg),
        ruuter_on_rust::steps::engine::empty_shared_guards(),
        cfg.guards.mode,
    );
    let ctx = ExecutionContext::new(
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        "test".into(),
    );
    engine.run(&dsl, &ctx).await.map_err(|e| e.to_string())?;
    ctx.get_variable("out")
        .ok_or_else(|| "result binding missing".to_string())
}

#[tokio::test]
async fn http_patch_200_ok_preserves_body() {
    let mut server = mockito::Server::new_async().await;
    let m = server
        .mock("PATCH", "/orders/o-1")
        .match_body(mockito::Matcher::JsonString(
            r#"{"note":"ratchet"}"#.to_string(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"id":"o-1","stop_price":123.45}"#)
        .create_async()
        .await;

    let out = run_patch(format!("{}/orders/o-1", server.url()), None)
        .await
        .expect("step");
    assert_eq!(out["response"]["status"], 200);
    assert_eq!(out["response"]["body"]["id"], "o-1");
    assert_eq!(out["response"]["body"]["stop_price"], 123.45);
    m.assert_async().await;
}

#[tokio::test]
async fn http_patch_4xx_response_reaches_caller_intact() {
    let mut server = mockito::Server::new_async().await;
    let m = server
        .mock("PATCH", "/orders/o-2")
        .with_status(409)
        .with_header("content-type", "application/json")
        .with_body(r#"{"error":"already_filled"}"#)
        .create_async()
        .await;

    let out = run_patch(format!("{}/orders/o-2", server.url()), None)
        .await
        .expect("step");
    assert_eq!(out["response"]["status"], 409);
    assert_eq!(out["response"]["body"]["error"], "already_filled");
    m.assert_async().await;
}

#[tokio::test]
async fn http_patch_5xx_bubbles_status() {
    let mut server = mockito::Server::new_async().await;
    let m = server
        .mock("PATCH", "/orders/o-3")
        .with_status(503)
        .with_body("service unavailable")
        .create_async()
        .await;

    let out = run_patch(format!("{}/orders/o-3", server.url()), None)
        .await
        .expect("step");
    assert_eq!(out["response"]["status"], 503);
    m.assert_async().await;
}

#[tokio::test]
async fn http_patch_timeout_binds_stub_response() {
    // Pre-#89 this test pinned "timeout raises → run_patch returns
    // Err". After #89 (http.* transport failures are catchable),
    // timeout binds a stub `HttpResponse { status: 0, error:
    // Some("timeout") }` to the DSL's `result:` and the step
    // returns Ok. This test now pins the new contract: timeout
    // still visibly fails the upstream call, just via the in-band
    // stub instead of a raise.
    let mut server = mockito::Server::new_async().await;
    let _m = server
        .mock("PATCH", "/orders/slow")
        .with_status(200)
        .with_chunked_body(|w| {
            std::thread::sleep(std::time::Duration::from_millis(500));
            w.write_all(b"{}")
        })
        .create_async()
        .await;

    let result = run_patch(format!("{}/orders/slow", server.url()), Some(50)).await;
    let out = result.expect("step must complete (returns stub, not Err) after #89");
    // The stub carries status:0 and a transport-error kind. The
    // exact kind depends on where reqwest raised — could be
    // "timeout" (request-level timeout fired) or "body" (chunked
    // read got a timeout from the socket layer). Both are valid
    // transport-failure signals; assert on status:0 which is stable.
    let status = out
        .pointer("/response/status")
        .and_then(|v| v.as_u64())
        .unwrap_or(u64::MAX);
    assert_eq!(
        status, 0,
        "stub status must be 0 on transport failure: {out:?}"
    );
    let error_kind = out
        .pointer("/response/error")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert!(
        !error_kind.is_empty(),
        "response.error must name the transport-error kind: {out:?}"
    );
}
