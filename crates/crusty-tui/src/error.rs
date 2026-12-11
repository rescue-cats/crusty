use crusty_ipc::{IpcError, RpcError};
use thiserror::Error;

/// Top-level error type for `crusty-tui` / `crusty`.
#[derive(Debug, Error)]
pub enum TuiError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("secret resolution error: {0}")]
    Secret(String),

    #[error("invalid endpoint '{endpoint}': {reason}")]
    Endpoint { endpoint: String, reason: String },

    #[error("IPC error: {0}")]
    Ipc(#[from] IpcError),

    #[error("daemon RPC error ({code}): {message}", code = .0.code, message = .0.message)]
    Rpc(RpcError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("failed to auto-spawn crustyd: {0}")]
    SpawnDaemon(String),

    #[error("command error: {0}")]
    Command(String),
}
