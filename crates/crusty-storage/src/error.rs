use thiserror::Error;

/// Errors produced by `crusty-storage` backends and log sinks.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("invalid storage input: {0}")]
    InvalidInput(String),

    #[error("storage worker thread closed unexpectedly")]
    WorkerClosed,
}
