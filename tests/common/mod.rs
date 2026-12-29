//! Shared test helpers. Lives at `tests/common/mod.rs` (not
//! `tests/common.rs`) so Cargo does NOT build it as its own test
//! binary — each test file imports it via `mod common;`.
//!
//! The eight test files in this repo that capture `tracing` output
//! into a buffer (`SharedBuf` / `MakeWriter` / `capture`) used to
//! copy-paste these ~30 lines of boilerplate. SonarCloud's CPD
//! detector flagged the pattern on every PR that added one more
//! capture-based test. Extracted here once so future test files
//! just `use common::{SharedBuf, capture};`.
//!
//! The capture-guard is parameterised on `tracing::Level` because
//! INFO-level step-log tests and WARN-level config-boot tests both
//! use this harness.
//!
//! Dead-code lint note: Cargo compiles this module into every test
//! binary that imports it, so a binary that uses only `SharedBuf`
//! but not `capture` would warn on the latter. The `#[allow]`
//! attributes let each binary pick what it needs.

#![allow(dead_code)]

use ruuter_on_rust::config::AppConfig;
use ruuter_on_rust::dsl::loader::DslLoader;
use ruuter_on_rust::http_client::HttpClient;
use ruuter_on_rust::router::DslRouter;
use ruuter_on_rust::state::StateStore;
use ruuter_on_rust::steps::engine::StepEngine;
use ruuter_on_rust::ws::WsRegistry;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tracing_subscriber::fmt::MakeWriter;

/// Write a DSL YAML file at `dsl_root/rel`, creating any missing
/// parent directories. The common `write_dsl(tmp.path(), "svc/GET/x.yml", body)`
/// shape used by in-process integration tests.
pub fn write_dsl(dsl_root: &Path, rel: &str, body: &str) {
    let path = dsl_root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// Boot an in-process `DslRouter` against a filesystem DSL tree.
/// `allowed_urls` populates `internal_requests.allowed_urls` — pass
/// an empty vec for the default permissive posture most tests want.
/// `block_private_networks` is set to `false` so mockito / in-process
/// loopback mocks are reachable.
pub fn build_router(dsl_root: &Path, allowed_urls: Vec<String>) -> Arc<DslRouter> {
    let mut config = AppConfig::default();
    config.internal_requests.block_private_networks = false;
    config.internal_requests.allowed_urls = allowed_urls;
    build_router_with_cfg(dsl_root, config)
}

/// Variant that accepts a caller-constructed `AppConfig`. `config_path`
/// is overridden to the given `dsl_root` so test authors never need to
/// think about it — otherwise the config they pass in is used verbatim.
/// Use this when a test needs a non-default knob (admin flag,
/// guards mode, allow-lists, etc.) that `build_router` doesn't expose.
pub fn build_router_with_cfg(dsl_root: &Path, mut config: AppConfig) -> Arc<DslRouter> {
    config.config_path = dsl_root.to_path_buf();
    let loader = DslLoader::new(config.clone(), HashMap::new());
    let loaded = loader.load_everything().expect("initial load");
    let http = Arc::new(arc_swap::ArcSwap::from_pointee(loaded.http));
    let guards = Arc::new(arc_swap::ArcSwap::from_pointee(loaded.guards));
    let state = StateStore::new();
    let ws = WsRegistry::new();
    // Pass the real shared-guards handle (not `empty_shared_guards()`)
    // so the template-step guards check sees the DSLs' actual guards.
    // Mirrors `main.rs` wiring — a test that writes no guard files
    // simply gets an empty tree here, which is harmless.
    let engine = StepEngine::new(HttpClient::new(&config), guards.clone(), config.guards.mode)
        .with_ws_registry(ws.clone())
        .with_dsls_shared(http.clone());
    Arc::new(DslRouter::from_shared(
        http, guards, config, state, ws, engine,
    ))
}

/// Thread-safe byte buffer the `tracing` fmt subscriber writes
/// into. Clone is cheap (`Arc` share) and all clones observe the
/// same captured output.
#[derive(Clone)]
pub struct SharedBuf(pub Arc<Mutex<Vec<u8>>>);

impl SharedBuf {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }

    pub fn contents(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl Default for SharedBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl io::Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for SharedBuf {
    type Writer = SharedBuf;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Install `buf` as the `tracing` sink for the current thread and
/// return a scoped guard. Callers keep the guard alive for the
/// duration of the test body — dropping it restores the previous
/// subscriber so parallel test threads don't inherit ours.
///
/// `level` picks the max-level filter. INFO for step-log tests;
/// WARN for boot-WARN / config-drift tests.
pub fn capture(buf: SharedBuf, level: tracing::Level) -> tracing::subscriber::DefaultGuard {
    use tracing_subscriber::{fmt, EnvFilter};
    let env = match level {
        tracing::Level::ERROR => "error",
        tracing::Level::WARN => "warn",
        tracing::Level::INFO => "info",
        tracing::Level::DEBUG => "debug",
        tracing::Level::TRACE => "trace",
    };
    let subscriber = fmt()
        .with_writer(buf)
        .with_max_level(level)
        .with_env_filter(EnvFilter::new(env))
        .with_ansi(false)
        .without_time()
        .finish();
    tracing::subscriber::set_default(subscriber)
}
