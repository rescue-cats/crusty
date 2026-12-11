//! StorageBackend (SQLite + FTS5) and pluggable flat-file LogSink traits/implementations.

/// Current forward-only SQLite schema migration version.
pub const SCHEMA_VERSION: u32 = 0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_schema_version() {
        assert_eq!(SCHEMA_VERSION, 0);
    }
}
