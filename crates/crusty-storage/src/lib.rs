//! Durable storage (`StorageBackend` + SQLite/FTS5) and pluggable flat-file `LogSink`s.

pub mod error;
pub mod sink;
pub mod sqlite;
pub mod traits;
pub mod types;

pub use error::StorageError;
pub use sink::{sanitize_path_segment, JsonlSink, PlainTextSink};
pub use sqlite::{SqliteStorage, SCHEMA_VERSION};
pub use traits::{LogSink, StorageBackend};
pub use types::{
    HistoryCursor, IgnoreRule, MessageKind, NewMessage, ReadMarker, RetentionPolicy, SearchFilter,
    StoredId, StoredMessage, TargetKind, TargetSummary,
};
