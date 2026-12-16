//! Types and limits shared by the integration suites.

use std::path::PathBuf;

/// The result of a test or a helper: any error fails the test with its
/// message.
pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The installed worker directory that `LEAN_HOST_MCP_WORKERS_DIR` names, for
/// a test that starts workers.
///
/// The worker Cargo builds in `target/` refuses to serve: it needs the
/// `worker.json` and shims that `install-worker` puts beside it. Without the
/// variable the server looks under the Lake root's
/// `.local/lean-host-mcp/workers`, whose worker, if any, has no tie to the
/// tree under test: a suite can pass, or measure other behaviour, against a
/// worker built months earlier. One worker-memory measurement here was lost
/// that way.
///
/// # Errors
///
/// Fails when `LEAN_HOST_MCP_WORKERS_DIR` is not set.
pub fn installed_workers_dir() -> TestResult<PathBuf> {
    let dir =
        std::env::var_os("LEAN_HOST_MCP_WORKERS_DIR").ok_or("set LEAN_HOST_MCP_WORKERS_DIR to an installed worker")?;
    Ok(PathBuf::from(dir))
}

/// Lower end of the intended normal response-size range for model-controlled
/// MCP calls.
pub const MODEL_RESPONSE_TARGET_MIN_BYTES: usize = 16 * 1024;

/// Upper end of the intended normal response-size range for model-controlled
/// MCP calls.
pub const MODEL_RESPONSE_TARGET_MAX_BYTES: usize = 32 * 1024;

/// Default hard budget for ordinary model-facing MCP responses.
pub const MODEL_RESPONSE_HARD_BUDGET_BYTES: usize = 64 * 1024;
