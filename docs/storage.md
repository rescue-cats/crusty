---
id: storage
title: Storage & Logging Specification (crusty-storage)
summary: StorageBackend trait, SQLite + FTS5 schema for history/bouncer replay/read-markers, and pluggable flat-file LogSink.
status: active
scope: [crusty-storage]
depends_on: [architecture]
---

# Storage & Logging Specification (`crusty-storage`)

`crusty-storage` provides durable message persistence, full-text search, bouncer replay state, and optional flat-file archival logging behind clean traits.

## Trait Boundaries

- **`StorageBackend` (async trait):** Primary structured store (default: SQLite).
  - `insert_message(msg) -> StoredId`
  - `fetch_history(network, target, cursor, limit) -> Vec<StoredMessage>`
  - `search_messages(query, filter, limit) -> Vec<StoredMessage>`
  - `get_read_marker(network, target) -> Option<ReadMarker>` / `set_read_marker(...)`
  - `list_targets(network, since_ts) -> Vec<TargetSummary>` (supports `CHATHISTORY TARGETS` & TUI buffer list)
- **`LogSink` (async trait):** Pluggable append-only archival sinks (0..N enabled in `daemon.toml`).
  - Built-in implementations: `PlainTextSink` (human/grep-friendly) and `JsonlSink` (structured archival).

## Primary Store: SQLite + FTS5

- **Location:** Per-network SQLite databases under `$XDG_CONFIG_HOME/crusty/logs/<network>.db` (configurable via `storage.db_dir`; legacy single-file `storage.db_path` still supported).
- **Pragmas:** `journal_mode = WAL`, `synchronous = NORMAL`, `foreign_keys = ON`, `busy_timeout = 5000`.
- **Migrations:** Versioned SQL migrations embedded in binary (`0001_init.sql` through `0004_ignores.sql` for replay deduplication and persistent ignore rules), applied automatically on startup.

### Core Schema

| Table | Key Columns | Purpose |
| :--- | :--- | :--- |
| `networks` | `id`, `name` (UNIQUE), `created_at` | Canonical network IDs. |
| `targets` | `id`, `network_id`, `name` (casefolded), `display_name`, `kind` (`channel`\|`query`\|`server`), `last_message_id` | Buffers/channels/DMs; fast `TARGETS` lookup. |
| `messages` | `id` (INTEGER PK), `network_id`, `target_id`, `ts_ms` (UTC), `msgid` (TEXT, indexed), `kind` (`privmsg`\|`notice`\|`action`\|`join`\|`part`\|`quit`\|`nick`\|`topic`\|`mode`\|`kick`), `sender_nick`, `sender_mask`, `account`, `body`, `tags_json`, `is_highlight` | Primary append-only event log; indexed on `(target_id, ts_ms, id)` and `(network_id, msgid)`. |
| `messages_fts` | Virtual table `USING fts5(body, sender_nick, content='messages', content_rowid='id')` | Fast full-text search via triggers on `messages`. |
| `read_markers` | `network_id`, `target_id` (PK), `last_read_ts_ms`, `last_read_msg_id`, `updated_at` | Shared read state across `crusty-tui`, `crusty-bouncer`, and `draft/read-marker`. |

### Write Path & Retention

- Single dedicated writer task (or `tokio::task::spawn_blocking` batch writer) drains incoming events in small transactions (e.g., flush every 50ms or 100 messages) to maximize WAL throughput without blocking `EventBus`.
- Optional per-network / global retention policy (`max_age_days` or `max_messages_per_target`, default: unlimited) run as a periodic background prune job.

## Flat-File `LogSink` (Optional)

- **Directory layout:** `$XDG_DATA_HOME/crusty/logs/<network>/<target>/<YYYY-MM-DD>.<log|jsonl>` (sanitized target filenames to prevent path traversal).
- **Plain-text format:** `[2026-12-11T18:00:00Z] <nick> message text` (and `* nick action`, `--> nick joined`).
- **JSONL format:** One compact JSON object per line matching `StoredMessage` fields.
- **Rotation:** Automatic daily rollover on UTC date change; buffered writes with periodic flush + flush on shutdown.
