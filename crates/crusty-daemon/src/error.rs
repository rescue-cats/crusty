use crusty_core::CoreError;
use crusty_ipc::{error_code, IpcError, RpcError};
use crusty_storage::StorageError;
use thiserror::Error;

/// Top-level error type for `crusty-daemon`.
#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("secret resolution error: {0}")]
    Secret(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("storage error: {0}")]
    Storage(#[from] StorageError),

    #[error("IPC error: {0}")]
    Ipc(#[from] IpcError),

    #[error("IRC core error: {0}")]
    Core(#[from] CoreError),

    #[error("network not found: {0}")]
    NetworkNotFound(String),

    #[error("network not connected: {0}")]
    NetworkNotConnected(String),

    #[error("rate limited / outbound queue full for network: {0}")]
    RateLimited(String),

    #[error("another crustyd instance is already running (pid={pid})")]
    AlreadyRunning { pid: u32 },

    #[error("reload failed: {0}")]
    Reload(String),
}

impl DaemonError {
    /// Converts a [`DaemonError`] into a wire-level JSON-RPC 2.0 [`RpcError`].
    #[must_use]
    pub fn to_rpc_error(&self) -> RpcError {
        match self {
            Self::NetworkNotFound(n) => {
                RpcError::network_not_connected(format!("network_not_found: {n}"))
            }
            Self::NetworkNotConnected(n) => {
                RpcError::network_not_connected(format!("network_not_connected: {n}"))
            }
            Self::RateLimited(n) => {
                RpcError::new(error_code::RATE_LIMITED, format!("rate_limited: {n}"))
            }
            Self::Storage(e) => {
                RpcError::new(error_code::STORAGE_ERROR, format!("storage_error: {e}"))
            }
            Self::Config(msg) | Self::Reload(msg) => {
                RpcError::new(error_code::INTERNAL_ERROR, msg.clone())
            }
            other => RpcError::new(error_code::INTERNAL_ERROR, other.to_string()),
        }
    }
}
