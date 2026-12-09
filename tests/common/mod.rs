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

use std::io;
use std::sync::{Arc, Mutex};
use tracing_subscriber::fmt::MakeWriter;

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
