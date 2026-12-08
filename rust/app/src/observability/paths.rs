//! Where a server keeps its logs, shared by `serve`, `t3 trace` and the service commands.

use std::env;
use std::path::{Path, PathBuf};

/// `<state dir>/logs`, as in Node's `deriveServerPaths`.
pub(crate) fn logs_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("logs")
}

/// The trace file: `T3CODE_TRACE_FILE`, else `<logs>/server.trace.ndjson`.
pub(crate) fn server_trace_path(state_dir: &Path) -> PathBuf {
    match env::var_os("T3CODE_TRACE_FILE") {
        Some(path) if !path.is_empty() => path.into(),
        _ => logs_dir(state_dir).join("server.trace.ndjson"),
    }
}

/// Provider event logs live here.
#[allow(dead_code)] // Written by the provider event logs, which are a later change.
pub(crate) fn provider_logs_dir(state_dir: &Path) -> PathBuf {
    logs_dir(state_dir).join("provider")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_follow_the_state_directory() {
        let state = Path::new("state");
        assert_eq!(logs_dir(state), state.join("logs"));
        assert_eq!(
            provider_logs_dir(state),
            state.join("logs").join("provider")
        );
    }
}
