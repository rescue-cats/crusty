use async_trait::async_trait;

use crate::error::StorageError;
use crate::types::{
    HistoryCursor, IgnoreRule, NewMessage, ReadMarker, RetentionPolicy, SearchFilter, StoredId,
    StoredMessage, TargetSummary,
};

/// Primary structured persistence backend (default: SQLite + FTS5).
#[async_trait]
pub trait StorageBackend: Send + Sync {
    async fn insert_message(&self, msg: NewMessage) -> Result<StoredId, StorageError>;

    async fn insert_batch(&self, msgs: Vec<NewMessage>) -> Result<Vec<StoredId>, StorageError>;

    async fn fetch_history(
        &self,
        network: &str,
        target: &str,
        cursor: HistoryCursor,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, StorageError>;

    async fn search_messages(
        &self,
        query: &str,
        filter: SearchFilter,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, StorageError>;

    async fn get_read_marker(
        &self,
        network: &str,
        target: &str,
    ) -> Result<Option<ReadMarker>, StorageError>;

    async fn set_read_marker(&self, marker: ReadMarker) -> Result<(), StorageError>;

    async fn list_targets(
        &self,
        network: &str,
        since_ts_ms: Option<i64>,
    ) -> Result<Vec<TargetSummary>, StorageError>;

    async fn prune(&self, policy: &RetentionPolicy, now_ms: i64) -> Result<u64, StorageError>;

    async fn add_ignore(&self, network: &str, pattern: &str) -> Result<IgnoreRule, StorageError>;

    async fn remove_ignore(&self, network: &str, pattern: &str) -> Result<bool, StorageError>;

    async fn list_ignores(&self, network: Option<&str>) -> Result<Vec<IgnoreRule>, StorageError>;
}

/// Pluggable append-only archival log sink (`PlainTextSink`, `JsonlSink`, etc.).
#[async_trait]
pub trait LogSink: Send + Sync {
    async fn write(&self, msg: &StoredMessage) -> Result<(), StorageError>;

    async fn flush(&self) -> Result<(), StorageError>;
}
