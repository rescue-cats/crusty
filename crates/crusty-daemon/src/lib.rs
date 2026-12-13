//! Headless background IRC daemon (`crustyd`).
//!
//! Owns all IRC connections (`NetworkManager`), internal fan-out (`EventBus`),
//! ordered SQLite/flat-file persistence (`StorageWorker`), and NDJSON JSON-RPC 2.0
//! IPC server (`IpcServer`). Strictly zero TUI dependencies.

pub mod config;
pub mod daemon;
pub mod error;
pub mod event_bus;
pub mod highlight;
pub mod ipc_server;
pub mod network_manager;
pub mod pid;
pub mod storage_worker;

pub use config::{
    DaemonConfig, IpcClientConfig, IpcClientRole, LogFormat, NetworkConfig, SecretSource, XdgPaths,
};
pub use daemon::{DaemonOptions, DaemonRuntime};
pub use error::DaemonError;
pub use event_bus::{CommandHandler, EventBus, EventConsumer};
pub use highlight::HighlightMatcher;
pub use network_manager::{DefaultStreamConnector, NetworkManager, StreamConnector};

/// Returns the daemon banner used for diagnostics and startup logs.
#[must_use]
pub fn daemon_banner() -> String {
    format!(
        "crustyd v{} (ipc={}, core={}, schema={})",
        env!("CARGO_PKG_VERSION"),
        crusty_ipc::PROTOCOL_VERSION,
        crusty_core::CRATE_NAME,
        crusty_storage::SCHEMA_VERSION,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_contains_core_versions() {
        let banner = daemon_banner();
        assert!(banner.contains("crustyd"));
        assert!(banner.contains(&format!("ipc={}", crusty_ipc::PROTOCOL_VERSION)));
        assert!(banner.contains(&format!("schema={}", crusty_storage::SCHEMA_VERSION)));
    }
}
