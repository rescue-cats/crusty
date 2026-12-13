use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// Standard JSON-RPC 2.0 and Crusty IPC error codes (per `docs/ipc-protocol.md`).
pub mod error_code {
    pub const PARSE_ERROR: i32 = -32700;
    pub const INVALID_REQUEST: i32 = -32600;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL_ERROR: i32 = -32603;

    pub const UNAUTHORIZED: i32 = -32000;
    pub const NETWORK_NOT_CONNECTED: i32 = -32001;
    pub const RATE_LIMITED: i32 = -32002;
    pub const STORAGE_ERROR: i32 = -32003;
    pub const VERSION_MISMATCH: i32 = -32004;
    pub const FORBIDDEN: i32 = -32005;
}

/// JSON-RPC 2.0 error object returned in [`crate::RpcResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    #[must_use]
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    #[must_use]
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    #[must_use]
    pub fn unauthorized(msg: impl Into<String>) -> Self {
        Self::new(error_code::UNAUTHORIZED, msg)
    }

    #[must_use]
    pub fn network_not_connected(msg: impl Into<String>) -> Self {
        Self::new(error_code::NETWORK_NOT_CONNECTED, msg)
    }

    #[must_use]
    pub fn version_mismatch(msg: impl Into<String>) -> Self {
        Self::new(error_code::VERSION_MISMATCH, msg)
    }

    #[must_use]
    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(error_code::FORBIDDEN, msg)
    }

    #[must_use]
    pub fn method_not_found(method: &str) -> Self {
        Self::new(
            error_code::METHOD_NOT_FOUND,
            format!("unknown RPC method: {method}"),
        )
    }

    #[must_use]
    pub fn invalid_params(msg: impl Into<String>) -> Self {
        Self::new(error_code::INVALID_PARAMS, msg)
    }
}

/// Errors produced by `crusty-ipc` framing and transports.
#[derive(Debug, Error)]
pub enum IpcError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization/deserialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("NDJSON frame exceeds maximum allowed size of {max} bytes (got {actual})")]
    FrameTooLarge { max: usize, actual: usize },

    #[error("invalid JSON-RPC 2.0 frame: {0}")]
    InvalidFrame(String),

    #[error("TLS error: {0}")]
    Tls(String),

    #[error("RPC error ({code}): {message}", code = .0.code, message = .0.message)]
    Rpc(RpcError),
}
