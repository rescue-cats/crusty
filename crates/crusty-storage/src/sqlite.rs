use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use async_trait::async_trait;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use time::OffsetDateTime;
use tokio::sync::{mpsc, oneshot};

use crate::error::StorageError;
use crate::traits::StorageBackend;
use crate::types::{
    HistoryCursor, IgnoreRule, MessageKind, NewMessage, ReadMarker, RetentionPolicy, SearchFilter,
    StoredId, StoredMessage, TargetKind, TargetSummary,
};

/// Current forward-only SQLite schema version.
pub const SCHEMA_VERSION: u32 = 4;

const MIGRATIONS: &[(u32, &str)] = &[
    (1, include_str!("../migrations/0001_init.sql")),
    (2, include_str!("../migrations/0002_indexes.sql")),
    (3, include_str!("../migrations/0003_unique_msgid.sql")),
    (4, include_str!("../migrations/0004_ignores.sql")),
];

const WORKER_CHANNEL_CAPACITY: usize = 1024;

enum WorkerCmd {
    InsertBatch {
        msgs: Vec<NewMessage>,
        reply: oneshot::Sender<Result<Vec<StoredId>, StorageError>>,
    },
    FetchHistory {
        network: String,
        target: String,
        cursor: HistoryCursor,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<StoredMessage>, StorageError>>,
    },
    SearchMessages {
        query: String,
        filter: SearchFilter,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<StoredMessage>, StorageError>>,
    },
    GetReadMarker {
        network: String,
        target: String,
        reply: oneshot::Sender<Result<Option<ReadMarker>, StorageError>>,
    },
    SetReadMarker {
        marker: ReadMarker,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    ListTargets {
        network: String,
        since_ts_ms: Option<i64>,
        reply: oneshot::Sender<Result<Vec<TargetSummary>, StorageError>>,
    },
    Prune {
        policy: RetentionPolicy,
        now_ms: i64,
        reply: oneshot::Sender<Result<u64, StorageError>>,
    },
    AddIgnore {
        network: String,
        pattern: String,
        reply: oneshot::Sender<Result<IgnoreRule, StorageError>>,
    },
    RemoveIgnore {
        network: String,
        pattern: String,
        reply: oneshot::Sender<Result<bool, StorageError>>,
    },
    ListIgnores {
        network: Option<String>,
        reply: oneshot::Sender<Result<Vec<IgnoreRule>, StorageError>>,
    },
    SchemaVersion {
        reply: oneshot::Sender<Result<u32, StorageError>>,
    },
}

enum OpenTarget {
    File(PathBuf),
    Directory(PathBuf),
    Memory,
}

enum StorageEngine {
    Single(Connection),
    PerNetwork {
        dir: PathBuf,
        conns: BTreeMap<String, Connection>,
    },
}

impl StorageEngine {
    fn init(target: OpenTarget) -> Result<Self, StorageError> {
        match target {
            OpenTarget::File(path) => Ok(Self::Single(init_connection(OpenTarget::File(path))?)),
            OpenTarget::Memory => Ok(Self::Single(init_connection(OpenTarget::Memory)?)),
            OpenTarget::Directory(dir) => {
                std::fs::create_dir_all(&dir)?;
                Ok(Self::PerNetwork {
                    dir,
                    conns: BTreeMap::new(),
                })
            }
        }
    }

    fn network_file_key(network: &str) -> String {
        crate::sink::sanitize_path_segment(network).to_ascii_lowercase()
    }

    fn network_db_path(dir: &Path, key: &str) -> PathBuf {
        dir.join(format!("{key}.db"))
    }

    fn get_or_open_network(&mut self, network: &str) -> Result<&mut Connection, StorageError> {
        match self {
            Self::Single(conn) => Ok(conn),
            Self::PerNetwork { dir, conns } => {
                let key = Self::network_file_key(network);
                if !conns.contains_key(&key) {
                    let path = Self::network_db_path(dir, &key);
                    let conn = init_connection(OpenTarget::File(path))?;
                    conns.insert(key.clone(), conn);
                }
                Ok(conns.get_mut(&key).expect("just inserted"))
            }
        }
    }

    fn get_existing_network(
        &mut self,
        network: &str,
    ) -> Result<Option<&mut Connection>, StorageError> {
        match self {
            Self::Single(conn) => Ok(Some(conn)),
            Self::PerNetwork { dir, conns } => {
                let key = Self::network_file_key(network);
                if !conns.contains_key(&key) {
                    let path = Self::network_db_path(dir, &key);
                    if !path.exists() {
                        return Ok(None);
                    }
                    let conn = init_connection(OpenTarget::File(path))?;
                    conns.insert(key.clone(), conn);
                }
                Ok(conns.get_mut(&key))
            }
        }
    }

    fn open_all_existing(&mut self) -> Result<(), StorageError> {
        let Self::PerNetwork { dir, conns } = self else {
            return Ok(());
        };
        if !dir.exists() {
            return Ok(());
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("db") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    let key = stem.to_ascii_lowercase();
                    if let std::collections::btree_map::Entry::Vacant(e) = conns.entry(key) {
                        let conn = init_connection(OpenTarget::File(path))?;
                        e.insert(conn);
                    }
                }
            }
        }
        Ok(())
    }

    fn insert_batch(&mut self, msgs: &[NewMessage]) -> Result<Vec<StoredId>, StorageError> {
        match self {
            Self::Single(conn) => db_insert_batch(conn, msgs),
            Self::PerNetwork { .. } => {
                let mut grouped: BTreeMap<String, Vec<(usize, &NewMessage)>> = BTreeMap::new();
                for (idx, msg) in msgs.iter().enumerate() {
                    grouped
                        .entry(Self::network_file_key(&msg.network))
                        .or_default()
                        .push((idx, msg));
                }
                let mut out = vec![StoredId(0); msgs.len()];
                for (_key, items) in grouped {
                    let net_name = &items[0].1.network;
                    let batch: Vec<NewMessage> = items.iter().map(|(_, m)| (*m).clone()).collect();
                    let conn = self.get_or_open_network(net_name)?;
                    let ids = db_insert_batch(conn, &batch)?;
                    for ((orig_idx, _), id) in items.into_iter().zip(ids.into_iter()) {
                        out[orig_idx] = id;
                    }
                }
                Ok(out)
            }
        }
    }

    fn fetch_history(
        &mut self,
        network: &str,
        target: &str,
        cursor: HistoryCursor,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, StorageError> {
        let Some(conn) = self.get_existing_network(network)? else {
            return Ok(Vec::new());
        };
        db_fetch_history(conn, network, target, cursor, limit)
    }

    fn search_messages(
        &mut self,
        query: &str,
        filter: &SearchFilter,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, StorageError> {
        if let Some(ref net) = filter.network {
            let Some(conn) = self.get_existing_network(net)? else {
                return Ok(Vec::new());
            };
            return db_search_messages(conn, query, filter, limit);
        }
        match self {
            Self::Single(conn) => db_search_messages(conn, query, filter, limit),
            Self::PerNetwork { .. } => {
                self.open_all_existing()?;
                let Self::PerNetwork { conns, .. } = self else {
                    unreachable!();
                };
                let mut combined = Vec::new();
                for conn in conns.values() {
                    combined.extend(db_search_messages(conn, query, filter, limit)?);
                }
                combined.sort_by(|a, b| b.ts_ms.cmp(&a.ts_ms).then_with(|| b.id.0.cmp(&a.id.0)));
                combined.truncate(limit);
                Ok(combined)
            }
        }
    }

    fn get_read_marker(
        &mut self,
        network: &str,
        target: &str,
    ) -> Result<Option<ReadMarker>, StorageError> {
        let Some(conn) = self.get_existing_network(network)? else {
            return Ok(None);
        };
        db_get_read_marker(conn, network, target)
    }

    fn set_read_marker(&mut self, marker: &ReadMarker) -> Result<(), StorageError> {
        let conn = self.get_or_open_network(&marker.network)?;
        db_set_read_marker(conn, marker)
    }

    fn list_targets(
        &mut self,
        network: &str,
        since_ts_ms: Option<i64>,
    ) -> Result<Vec<TargetSummary>, StorageError> {
        let Some(conn) = self.get_existing_network(network)? else {
            return Ok(Vec::new());
        };
        db_list_targets(conn, network, since_ts_ms)
    }

    fn prune(&mut self, policy: &RetentionPolicy, now_ms: i64) -> Result<u64, StorageError> {
        match self {
            Self::Single(conn) => db_prune(conn, policy, now_ms),
            Self::PerNetwork { .. } => {
                self.open_all_existing()?;
                let Self::PerNetwork { conns, .. } = self else {
                    unreachable!();
                };
                let mut total = 0u64;
                for conn in conns.values_mut() {
                    total += db_prune(conn, policy, now_ms)?;
                }
                Ok(total)
            }
        }
    }

    fn schema_version(&self) -> Result<u32, StorageError> {
        match self {
            Self::Single(conn) => db_schema_version(conn),
            Self::PerNetwork { conns, .. } => {
                if let Some(conn) = conns.values().next() {
                    db_schema_version(conn)
                } else {
                    Ok(SCHEMA_VERSION)
                }
            }
        }
    }

    fn add_ignore(&mut self, network: &str, pattern: &str) -> Result<IgnoreRule, StorageError> {
        let conn = self.get_or_open_network(network)?;
        db_add_ignore(conn, network, pattern)
    }

    fn remove_ignore(&mut self, network: &str, pattern: &str) -> Result<bool, StorageError> {
        let Some(conn) = self.get_existing_network(network)? else {
            return Ok(false);
        };
        db_remove_ignore(conn, network, pattern)
    }

    fn list_ignores(&mut self, network: Option<&str>) -> Result<Vec<IgnoreRule>, StorageError> {
        if let Some(net) = network {
            let Some(conn) = self.get_existing_network(net)? else {
                return Ok(Vec::new());
            };
            return db_list_ignores(conn, Some(net));
        }
        match self {
            Self::Single(conn) => db_list_ignores(conn, None),
            Self::PerNetwork { .. } => {
                self.open_all_existing()?;
                let Self::PerNetwork { conns, .. } = self else {
                    unreachable!();
                };
                let mut combined = Vec::new();
                for conn in conns.values() {
                    combined.extend(db_list_ignores(conn, None)?);
                }
                combined.sort_by(|a, b| {
                    a.network.cmp(&b.network).then_with(|| {
                        a.pattern
                            .to_ascii_lowercase()
                            .cmp(&b.pattern.to_ascii_lowercase())
                    })
                });
                Ok(combined)
            }
        }
    }
}

/// Async handle to a SQLite + FTS5 storage worker (WAL mode, forward-only migrations).
///
/// Cloning `SqliteStorage` is cheap and shares the same dedicated single-writer worker thread.
#[derive(Clone)]
pub struct SqliteStorage {
    tx: mpsc::Sender<WorkerCmd>,
}

impl SqliteStorage {
    /// Opens (or creates) a single SQLite database at `path`, applies WAL pragmas, and runs migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        Self::spawn(OpenTarget::File(path))
    }

    /// Opens a directory storing one WAL-mode SQLite database per network (`<dir>/<network>.db`).
    pub fn open_dir(dir: impl AsRef<Path>) -> Result<Self, StorageError> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        Self::spawn(OpenTarget::Directory(dir))
    }

    /// Opens an in-memory SQLite database (`:memory:`) for fast, deterministic tests.
    pub fn open_in_memory() -> Result<Self, StorageError> {
        Self::spawn(OpenTarget::Memory)
    }

    fn spawn(target: OpenTarget) -> Result<Self, StorageError> {
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(), StorageError>>();
        let (tx, mut rx) = mpsc::channel::<WorkerCmd>(WORKER_CHANNEL_CAPACITY);

        std::thread::Builder::new()
            .name("crusty-sqlite".into())
            .spawn(move || {
                let mut engine = match StorageEngine::init(target) {
                    Ok(e) => {
                        let _ = init_tx.send(Ok(()));
                        e
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        WorkerCmd::InsertBatch { msgs, reply } => {
                            let _ = reply.send(engine.insert_batch(&msgs));
                        }
                        WorkerCmd::FetchHistory {
                            network,
                            target,
                            cursor,
                            limit,
                            reply,
                        } => {
                            let _ =
                                reply.send(engine.fetch_history(&network, &target, cursor, limit));
                        }
                        WorkerCmd::SearchMessages {
                            query,
                            filter,
                            limit,
                            reply,
                        } => {
                            let _ = reply.send(engine.search_messages(&query, &filter, limit));
                        }
                        WorkerCmd::GetReadMarker {
                            network,
                            target,
                            reply,
                        } => {
                            let _ = reply.send(engine.get_read_marker(&network, &target));
                        }
                        WorkerCmd::SetReadMarker { marker, reply } => {
                            let _ = reply.send(engine.set_read_marker(&marker));
                        }
                        WorkerCmd::ListTargets {
                            network,
                            since_ts_ms,
                            reply,
                        } => {
                            let _ = reply.send(engine.list_targets(&network, since_ts_ms));
                        }
                        WorkerCmd::Prune {
                            policy,
                            now_ms,
                            reply,
                        } => {
                            let _ = reply.send(engine.prune(&policy, now_ms));
                        }
                        WorkerCmd::AddIgnore {
                            network,
                            pattern,
                            reply,
                        } => {
                            let _ = reply.send(engine.add_ignore(&network, &pattern));
                        }
                        WorkerCmd::RemoveIgnore {
                            network,
                            pattern,
                            reply,
                        } => {
                            let _ = reply.send(engine.remove_ignore(&network, &pattern));
                        }
                        WorkerCmd::ListIgnores { network, reply } => {
                            let _ = reply.send(engine.list_ignores(network.as_deref()));
                        }
                        WorkerCmd::SchemaVersion { reply } => {
                            let _ = reply.send(engine.schema_version());
                        }
                    }
                }
            })?;

        init_rx.recv().map_err(|_| StorageError::WorkerClosed)??;
        Ok(Self { tx })
    }

    /// Returns the highest applied forward-only migration version.
    pub async fn schema_version(&self) -> Result<u32, StorageError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerCmd::SchemaVersion { reply })
            .await
            .map_err(|_| StorageError::WorkerClosed)?;
        rx.await.map_err(|_| StorageError::WorkerClosed)?
    }
}

#[async_trait]
impl StorageBackend for SqliteStorage {
    async fn insert_message(&self, msg: NewMessage) -> Result<StoredId, StorageError> {
        let ids = self.insert_batch(vec![msg]).await?;
        ids.into_iter()
            .next()
            .ok_or_else(|| StorageError::InvalidInput("empty batch result".into()))
    }

    async fn insert_batch(&self, msgs: Vec<NewMessage>) -> Result<Vec<StoredId>, StorageError> {
        if msgs.is_empty() {
            return Ok(Vec::new());
        }
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerCmd::InsertBatch { msgs, reply })
            .await
            .map_err(|_| StorageError::WorkerClosed)?;
        rx.await.map_err(|_| StorageError::WorkerClosed)?
    }

    async fn fetch_history(
        &self,
        network: &str,
        target: &str,
        cursor: HistoryCursor,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, StorageError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerCmd::FetchHistory {
                network: network.to_string(),
                target: target.to_string(),
                cursor,
                limit,
                reply,
            })
            .await
            .map_err(|_| StorageError::WorkerClosed)?;
        rx.await.map_err(|_| StorageError::WorkerClosed)?
    }

    async fn search_messages(
        &self,
        query: &str,
        filter: SearchFilter,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, StorageError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerCmd::SearchMessages {
                query: query.to_string(),
                filter,
                limit,
                reply,
            })
            .await
            .map_err(|_| StorageError::WorkerClosed)?;
        rx.await.map_err(|_| StorageError::WorkerClosed)?
    }

    async fn get_read_marker(
        &self,
        network: &str,
        target: &str,
    ) -> Result<Option<ReadMarker>, StorageError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerCmd::GetReadMarker {
                network: network.to_string(),
                target: target.to_string(),
                reply,
            })
            .await
            .map_err(|_| StorageError::WorkerClosed)?;
        rx.await.map_err(|_| StorageError::WorkerClosed)?
    }

    async fn set_read_marker(&self, marker: ReadMarker) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerCmd::SetReadMarker { marker, reply })
            .await
            .map_err(|_| StorageError::WorkerClosed)?;
        rx.await.map_err(|_| StorageError::WorkerClosed)?
    }

    async fn list_targets(
        &self,
        network: &str,
        since_ts_ms: Option<i64>,
    ) -> Result<Vec<TargetSummary>, StorageError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerCmd::ListTargets {
                network: network.to_string(),
                since_ts_ms,
                reply,
            })
            .await
            .map_err(|_| StorageError::WorkerClosed)?;
        rx.await.map_err(|_| StorageError::WorkerClosed)?
    }

    async fn prune(&self, policy: &RetentionPolicy, now_ms: i64) -> Result<u64, StorageError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerCmd::Prune {
                policy: *policy,
                now_ms,
                reply,
            })
            .await
            .map_err(|_| StorageError::WorkerClosed)?;
        rx.await.map_err(|_| StorageError::WorkerClosed)?
    }

    async fn add_ignore(&self, network: &str, pattern: &str) -> Result<IgnoreRule, StorageError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerCmd::AddIgnore {
                network: network.to_string(),
                pattern: pattern.to_string(),
                reply,
            })
            .await
            .map_err(|_| StorageError::WorkerClosed)?;
        rx.await.map_err(|_| StorageError::WorkerClosed)?
    }

    async fn remove_ignore(&self, network: &str, pattern: &str) -> Result<bool, StorageError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerCmd::RemoveIgnore {
                network: network.to_string(),
                pattern: pattern.to_string(),
                reply,
            })
            .await
            .map_err(|_| StorageError::WorkerClosed)?;
        rx.await.map_err(|_| StorageError::WorkerClosed)?
    }

    async fn list_ignores(&self, network: Option<&str>) -> Result<Vec<IgnoreRule>, StorageError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WorkerCmd::ListIgnores {
                network: network.map(ToString::to_string),
                reply,
            })
            .await
            .map_err(|_| StorageError::WorkerClosed)?;
        rx.await.map_err(|_| StorageError::WorkerClosed)?
    }
}

fn init_connection(target: OpenTarget) -> Result<Connection, StorageError> {
    let mut conn = match target {
        OpenTarget::File(path) => Connection::open(path)?,
        OpenTarget::Memory => Connection::open_in_memory()?,
        OpenTarget::Directory(_) => {
            return Err(StorageError::InvalidInput(
                "init_connection requires a file or memory target".into(),
            ));
        }
    };

    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )?;

    run_migrations(&mut conn)?;
    Ok(conn)
}

fn run_migrations(conn: &mut Connection) -> Result<(), StorageError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             version INTEGER PRIMARY KEY,
             applied_at_ms INTEGER NOT NULL
         );",
    )?;

    let current = db_schema_version(conn)?;
    let now_ms = now_utc_ms();

    for &(version, sql) in MIGRATIONS {
        if version > current {
            let tx = conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.execute(
                "INSERT INTO schema_migrations (version, applied_at_ms) VALUES (?1, ?2)",
                params![version, now_ms],
            )?;
            tx.commit()?;
        }
    }

    Ok(())
}

fn now_utc_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

fn db_schema_version(conn: &Connection) -> Result<u32, StorageError> {
    let ver: Option<u32> = conn
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .optional()?
        .flatten();
    Ok(ver.unwrap_or(0))
}

fn upsert_network(
    tx: &rusqlite::Transaction<'_>,
    name: &str,
    now_ms: i64,
) -> Result<i64, StorageError> {
    tx.execute(
        "INSERT INTO networks (name, created_at_ms) VALUES (?1, ?2)
         ON CONFLICT(name) DO NOTHING",
        params![name, now_ms],
    )?;
    let id: i64 = tx.query_row(
        "SELECT id FROM networks WHERE name = ?1",
        params![name],
        |r| r.get(0),
    )?;
    Ok(id)
}

fn upsert_target(
    tx: &rusqlite::Transaction<'_>,
    network_id: i64,
    name: &str,
    display_name: &str,
    kind: TargetKind,
) -> Result<i64, StorageError> {
    tx.execute(
        "INSERT INTO targets (network_id, name, display_name, kind)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(network_id, name) DO UPDATE SET display_name = excluded.display_name",
        params![network_id, name, display_name, kind.as_str()],
    )?;
    let id: i64 = tx.query_row(
        "SELECT id FROM targets WHERE network_id = ?1 AND name = ?2",
        params![network_id, name],
        |r| r.get(0),
    )?;
    Ok(id)
}

fn db_insert_batch(
    conn: &mut Connection,
    msgs: &[NewMessage],
) -> Result<Vec<StoredId>, StorageError> {
    let tx = conn.transaction()?;
    let now_ms = now_utc_ms();
    let mut ids = Vec::with_capacity(msgs.len());
    let mut latest_by_target: BTreeMap<i64, i64> = BTreeMap::new();

    for msg in msgs {
        let net_id = upsert_network(&tx, &msg.network, now_ms)?;
        let target_id = upsert_target(
            &tx,
            net_id,
            &msg.target,
            &msg.target_display,
            msg.target_kind,
        )?;
        let tags_json = if msg.tags.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&msg.tags)?)
        };

        // Deduplicate pre-join server history replays that lack a stable `msgid`
        // (e.g., `server-time` replay without `msgid`, or servers minting fresh `msgid`s).
        // - Backdated/historical rows (`ts_ms <= now_ms - 5s`) match within ±2s to absorb
        //   local-clock vs `server-time` rounding.
        // - Live rows without `msgid` only match exact `ts_ms` so intentional repeated messages
        //   sent seconds apart are preserved.
        let is_backdated = msg.ts_ms <= now_ms.saturating_sub(5_000);
        let existing_dup_id: Option<i64> = if is_backdated || msg.msgid.is_none() {
            let window_ms: i64 = if is_backdated { 2_000 } else { 0 };
            let lo = msg.ts_ms.saturating_sub(window_ms);
            let hi = msg.ts_ms.saturating_add(window_ms);
            let mut dup_stmt = tx.prepare_cached(
                "SELECT id FROM messages
                 WHERE target_id = ?1
                   AND ts_ms BETWEEN ?2 AND ?3
                   AND network_id = ?4
                   AND kind = ?5
                   AND COALESCE(sender_nick, '') = ?6
                   AND body = ?7
                 LIMIT 1",
            )?;
            dup_stmt
                .query_row(
                    params![
                        target_id,
                        lo,
                        hi,
                        net_id,
                        msg.kind.as_str(),
                        msg.sender_nick.as_deref().unwrap_or(""),
                        msg.body,
                    ],
                    |r| r.get(0),
                )
                .optional()?
        } else {
            None
        };

        let row_id = if let Some(dup_id) = existing_dup_id {
            dup_id
        } else {
            let mut insert_stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO messages (
                    network_id, target_id, ts_ms, msgid, kind,
                    sender_nick, sender_mask, account, body, tags_json, is_highlight
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?;
            let changed = insert_stmt.execute(params![
                net_id,
                target_id,
                msg.ts_ms,
                msg.msgid,
                msg.kind.as_str(),
                msg.sender_nick,
                msg.sender_mask,
                msg.account,
                msg.body,
                tags_json,
                i64::from(msg.is_highlight),
            ])?;
            if changed > 0 {
                let id = tx.last_insert_rowid();
                latest_by_target.insert(target_id, id);
                id
            } else if let Some(ref mid) = msg.msgid {
                let mut lookup = tx.prepare_cached(
                    "SELECT id FROM messages WHERE network_id = ?1 AND msgid = ?2",
                )?;
                lookup.query_row(params![net_id, mid], |r| r.get(0))?
            } else {
                tx.last_insert_rowid()
            }
        };
        ids.push(StoredId(row_id));
    }

    {
        let mut upd_stmt =
            tx.prepare_cached("UPDATE targets SET last_message_id = ?1 WHERE id = ?2")?;
        for (target_id, row_id) in latest_by_target {
            upd_stmt.execute(params![row_id, target_id])?;
        }
    }

    tx.commit()?;
    Ok(ids)
}

fn row_to_stored_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredMessage> {
    let id: i64 = row.get(0)?;
    let network: String = row.get(1)?;
    let target: String = row.get(2)?;
    let target_display: String = row.get(3)?;
    let target_kind_str: String = row.get(4)?;
    let ts_ms: i64 = row.get(5)?;
    let msgid: Option<String> = row.get(6)?;
    let kind_str: String = row.get(7)?;
    let sender_nick: Option<String> = row.get(8)?;
    let sender_mask: Option<String> = row.get(9)?;
    let account: Option<String> = row.get(10)?;
    let body: String = row.get(11)?;
    let tags_json: Option<String> = row.get(12)?;
    let is_highlight: i64 = row.get(13)?;

    let target_kind = TargetKind::from_str(&target_kind_str).unwrap_or(TargetKind::Channel);
    let kind = MessageKind::from_str(&kind_str).unwrap_or(MessageKind::Privmsg);
    let tags: BTreeMap<String, Option<String>> = tags_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();

    Ok(StoredMessage {
        id: StoredId(id),
        network,
        target,
        target_display,
        target_kind,
        ts_ms,
        msgid,
        kind,
        sender_nick,
        sender_mask,
        account,
        body,
        tags,
        is_highlight: is_highlight != 0,
    })
}

const SELECT_MESSAGE_COLUMNS: &str = "
    m.id, n.name, t.name, t.display_name, t.kind,
    m.ts_ms, m.msgid, m.kind, m.sender_nick, m.sender_mask,
    m.account, m.body, m.tags_json, m.is_highlight
";

fn db_fetch_history(
    conn: &Connection,
    network: &str,
    target: &str,
    cursor: HistoryCursor,
    limit: usize,
) -> Result<Vec<StoredMessage>, StorageError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let lim = limit as i64;

    let (sql, reverse_result) = match cursor {
        HistoryCursor::Latest => (
            format!(
                "SELECT {SELECT_MESSAGE_COLUMNS}
                 FROM messages m
                 JOIN networks n ON n.id = m.network_id
                 JOIN targets t ON t.id = m.target_id
                 WHERE n.name = ?1 AND t.name = ?2
                 ORDER BY m.ts_ms DESC, m.id DESC
                 LIMIT ?3"
            ),
            true,
        ),
        HistoryCursor::BeforeId(_) => (
            format!(
                "SELECT {SELECT_MESSAGE_COLUMNS}
                 FROM messages m
                 JOIN networks n ON n.id = m.network_id
                 JOIN targets t ON t.id = m.target_id
                 WHERE n.name = ?1 AND t.name = ?2 AND m.id < ?3
                 ORDER BY m.id DESC
                 LIMIT ?4"
            ),
            true,
        ),
        HistoryCursor::AfterId(_) => (
            format!(
                "SELECT {SELECT_MESSAGE_COLUMNS}
                 FROM messages m
                 JOIN networks n ON n.id = m.network_id
                 JOIN targets t ON t.id = m.target_id
                 WHERE n.name = ?1 AND t.name = ?2 AND m.id > ?3
                 ORDER BY m.id ASC
                 LIMIT ?4"
            ),
            false,
        ),
        HistoryCursor::BeforeTsMs(_) => (
            format!(
                "SELECT {SELECT_MESSAGE_COLUMNS}
                 FROM messages m
                 JOIN networks n ON n.id = m.network_id
                 JOIN targets t ON t.id = m.target_id
                 WHERE n.name = ?1 AND t.name = ?2 AND m.ts_ms < ?3
                 ORDER BY m.ts_ms DESC, m.id DESC
                 LIMIT ?4"
            ),
            true,
        ),
        HistoryCursor::AfterTsMs(_) => (
            format!(
                "SELECT {SELECT_MESSAGE_COLUMNS}
                 FROM messages m
                 JOIN networks n ON n.id = m.network_id
                 JOIN targets t ON t.id = m.target_id
                 WHERE n.name = ?1 AND t.name = ?2 AND m.ts_ms > ?3
                 ORDER BY m.ts_ms ASC, m.id ASC
                 LIMIT ?4"
            ),
            false,
        ),
    };

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = match cursor {
        HistoryCursor::Latest => stmt
            .query_map(params![network, target, lim], row_to_stored_message)?
            .collect::<Result<Vec<_>, _>>()?,
        HistoryCursor::BeforeId(id) | HistoryCursor::AfterId(id) => stmt
            .query_map(params![network, target, id, lim], row_to_stored_message)?
            .collect::<Result<Vec<_>, _>>()?,
        HistoryCursor::BeforeTsMs(ts) | HistoryCursor::AfterTsMs(ts) => stmt
            .query_map(params![network, target, ts, lim], row_to_stored_message)?
            .collect::<Result<Vec<_>, _>>()?,
    };

    if reverse_result {
        rows.reverse();
    }
    Ok(rows)
}

fn quote_fts5_literal(raw: &str) -> String {
    raw.split_whitespace()
        .map(|tok| format!("\"{}\"", tok.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

fn run_fts_query(
    conn: &Connection,
    fts_expr: &str,
    filter: &SearchFilter,
    limit: usize,
) -> Result<Vec<StoredMessage>, rusqlite::Error> {
    let mut sql = format!(
        "SELECT {SELECT_MESSAGE_COLUMNS}
         FROM messages_fts f
         JOIN messages m ON m.id = f.rowid
         JOIN networks n ON n.id = m.network_id
         JOIN targets t ON t.id = m.target_id
         WHERE messages_fts MATCH ?1"
    );

    let mut bind_values: Vec<rusqlite::types::Value> = vec![fts_expr.to_string().into()];

    if let Some(ref net) = filter.network {
        bind_values.push(net.clone().into());
        sql.push_str(&format!(" AND n.name = ?{}", bind_values.len()));
    }
    if let Some(ref target) = filter.target {
        bind_values.push(target.clone().into());
        sql.push_str(&format!(" AND t.name = ?{}", bind_values.len()));
    }
    if let Some(ref sender) = filter.sender_nick {
        bind_values.push(sender.clone().into());
        sql.push_str(&format!(
            " AND m.sender_nick = ?{} COLLATE NOCASE",
            bind_values.len()
        ));
    }
    if let Some(since) = filter.since_ts_ms {
        bind_values.push(since.into());
        sql.push_str(&format!(" AND m.ts_ms >= ?{}", bind_values.len()));
    }
    if let Some(until) = filter.until_ts_ms {
        bind_values.push(until.into());
        sql.push_str(&format!(" AND m.ts_ms <= ?{}", bind_values.len()));
    }

    bind_values.push((limit as i64).into());
    sql.push_str(&format!(
        " ORDER BY m.ts_ms DESC, m.id DESC LIMIT ?{}",
        bind_values.len()
    ));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(bind_values), row_to_stored_message)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn db_search_messages(
    conn: &Connection,
    query: &str,
    filter: &SearchFilter,
    limit: usize,
) -> Result<Vec<StoredMessage>, StorageError> {
    if query.trim().is_empty() || limit == 0 {
        return Ok(Vec::new());
    }

    match run_fts_query(conn, query, filter, limit) {
        Ok(rows) => Ok(rows),
        Err(_) => {
            // Fall back to quoted literal token search when user input contains punctuation
            // or FTS5 column/operator syntax (e.g. `https://...`, `foo-bar`, `c++`).
            let escaped = quote_fts5_literal(query);
            if escaped.is_empty() {
                return Ok(Vec::new());
            }
            Ok(run_fts_query(conn, &escaped, filter, limit)?)
        }
    }
}

fn db_add_ignore(
    conn: &mut Connection,
    network: &str,
    pattern: &str,
) -> Result<IgnoreRule, StorageError> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidInput(
            "ignore pattern cannot be empty".into(),
        ));
    }
    let tx = conn.transaction()?;
    let now_ms = now_utc_ms();
    let net_id = upsert_network(&tx, network, now_ms)?;
    tx.execute(
        "INSERT INTO ignores(network_id, pattern, created_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(network_id, pattern) DO UPDATE SET created_at = excluded.created_at",
        params![net_id, trimmed, now_ms],
    )?;
    tx.commit()?;
    Ok(IgnoreRule {
        network: network.to_string(),
        pattern: trimmed.to_string(),
        created_at_ms: now_ms,
    })
}

fn db_remove_ignore(
    conn: &mut Connection,
    network: &str,
    pattern: &str,
) -> Result<bool, StorageError> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    let rows = conn.execute(
        "DELETE FROM ignores
         WHERE network_id = (SELECT id FROM networks WHERE name = ?1)
           AND pattern = ?2 COLLATE NOCASE",
        params![network, trimmed],
    )?;
    Ok(rows > 0)
}

fn db_list_ignores(
    conn: &Connection,
    network: Option<&str>,
) -> Result<Vec<IgnoreRule>, StorageError> {
    let mut out = Vec::new();
    if let Some(net) = network {
        let mut stmt = conn.prepare(
            "SELECT n.name, i.pattern, i.created_at
             FROM ignores i
             JOIN networks n ON n.id = i.network_id
             WHERE n.name = ?1
             ORDER BY LOWER(i.pattern) ASC",
        )?;
        let rows = stmt.query_map(params![net], |r| {
            Ok(IgnoreRule {
                network: r.get(0)?,
                pattern: r.get(1)?,
                created_at_ms: r.get(2)?,
            })
        })?;
        for row in rows {
            out.push(row?);
        }
    } else {
        let mut stmt = conn.prepare(
            "SELECT n.name, i.pattern, i.created_at
             FROM ignores i
             JOIN networks n ON n.id = i.network_id
             ORDER BY n.name ASC, LOWER(i.pattern) ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(IgnoreRule {
                network: r.get(0)?,
                pattern: r.get(1)?,
                created_at_ms: r.get(2)?,
            })
        })?;
        for row in rows {
            out.push(row?);
        }
    }
    Ok(out)
}

fn db_get_read_marker(
    conn: &Connection,
    network: &str,
    target: &str,
) -> Result<Option<ReadMarker>, StorageError> {
    let row = conn
        .query_row(
            "SELECT rm.last_read_ts_ms, rm.last_read_msg_id, rm.updated_at_ms
             FROM read_markers rm
             JOIN networks n ON n.id = rm.network_id
             JOIN targets t ON t.id = rm.target_id
             WHERE n.name = ?1 AND t.name = ?2",
            params![network, target],
            |r| {
                let last_read_ts_ms: i64 = r.get(0)?;
                let last_read_msg_id: Option<i64> = r.get(1)?;
                let updated_at_ms: i64 = r.get(2)?;
                Ok(ReadMarker {
                    network: network.to_string(),
                    target: target.to_string(),
                    last_read_ts_ms,
                    last_read_msg_id: last_read_msg_id.map(StoredId),
                    updated_at_ms,
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn db_set_read_marker(conn: &mut Connection, marker: &ReadMarker) -> Result<(), StorageError> {
    let tx = conn.transaction()?;
    let now_ms = now_utc_ms();
    let net_id = upsert_network(&tx, &marker.network, now_ms)?;
    // Preserve existing target display_name and kind instead of clobbering with lowercase/Channel.
    let existing_target_id: Option<i64> = tx
        .query_row(
            "SELECT id FROM targets WHERE network_id = ?1 AND name = ?2",
            params![net_id, &marker.target],
            |r| r.get(0),
        )
        .optional()?;
    let target_id = match existing_target_id {
        Some(id) => id,
        None => {
            let inferred_kind = if marker.target.starts_with('#') || marker.target.starts_with('&')
            {
                TargetKind::Channel
            } else {
                TargetKind::Query
            };
            upsert_target(&tx, net_id, &marker.target, &marker.target, inferred_kind)?
        }
    };

    tx.execute(
        "INSERT INTO read_markers (
            network_id, target_id, last_read_ts_ms, last_read_msg_id, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(network_id, target_id) DO UPDATE SET
            last_read_ts_ms = excluded.last_read_ts_ms,
            last_read_msg_id = excluded.last_read_msg_id,
            updated_at_ms = excluded.updated_at_ms",
        params![
            net_id,
            target_id,
            marker.last_read_ts_ms,
            marker.last_read_msg_id.map(|id| id.0),
            marker.updated_at_ms,
        ],
    )?;

    tx.commit()?;
    Ok(())
}

fn db_list_targets(
    conn: &Connection,
    network: &str,
    since_ts_ms: Option<i64>,
) -> Result<Vec<TargetSummary>, StorageError> {
    let sql = "
        SELECT n.name, t.name, t.display_name, t.kind, t.last_message_id, m.ts_ms
        FROM targets t
        JOIN networks n ON n.id = t.network_id
        LEFT JOIN messages m ON m.id = t.last_message_id
        WHERE n.name = ?1
          AND (?2 IS NULL OR COALESCE(m.ts_ms, 0) >= ?2)
        ORDER BY COALESCE(m.ts_ms, 0) DESC, t.name ASC
    ";

    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(params![network, since_ts_ms], |r| {
            let net: String = r.get(0)?;
            let name: String = r.get(1)?;
            let display_name: String = r.get(2)?;
            let kind_str: String = r.get(3)?;
            let last_id: Option<i64> = r.get(4)?;
            let last_ts: Option<i64> = r.get(5)?;
            Ok(TargetSummary {
                network: net,
                name,
                display_name,
                kind: TargetKind::from_str(&kind_str).unwrap_or(TargetKind::Channel),
                last_message_id: last_id.map(StoredId),
                last_message_ts_ms: last_ts,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn db_prune(
    conn: &mut Connection,
    policy: &RetentionPolicy,
    now_ms: i64,
) -> Result<u64, StorageError> {
    let tx = conn.transaction()?;
    let mut deleted: u64 = 0;

    if let Some(days) = policy.max_age_days {
        let cutoff_ms = now_ms.saturating_sub(i64::from(days) * 86_400_000);
        let n = tx.execute("DELETE FROM messages WHERE ts_ms < ?1", params![cutoff_ms])?;
        deleted += n as u64;
    }

    if let Some(max_per_target) = policy.max_messages_per_target {
        let target_ids: Vec<i64> = {
            let mut stmt = tx.prepare("SELECT id FROM targets")?;
            let mapped = stmt.query_map([], |r| r.get(0))?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };

        for tid in target_ids {
            let n = tx.execute(
                "DELETE FROM messages
                 WHERE target_id = ?1
                   AND id NOT IN (
                       SELECT id FROM messages
                       WHERE target_id = ?1
                       ORDER BY ts_ms DESC, id DESC
                       LIMIT ?2
                   )",
                params![tid, max_per_target as i64],
            )?;
            deleted += n as u64;
        }
    }

    if deleted > 0 {
        tx.execute(
            "UPDATE targets
             SET last_message_id = (
                 SELECT MAX(id) FROM messages WHERE target_id = targets.id
             )",
            [],
        )?;
    }

    tx.commit()?;
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_msg(target: &str, ts_ms: i64, sender: &str, body: &str) -> NewMessage {
        NewMessage {
            network: "libera".into(),
            target: target.to_ascii_lowercase(),
            target_display: target.into(),
            target_kind: TargetKind::Channel,
            ts_ms,
            msgid: Some(format!("m-{ts_ms}")),
            kind: MessageKind::Privmsg,
            sender_nick: Some(sender.into()),
            sender_mask: Some(format!("{sender}!u@h")),
            account: Some(sender.into()),
            body: body.into(),
            tags: BTreeMap::new(),
            is_highlight: false,
        }
    }

    #[tokio::test]
    async fn sqlite_insert_history_fts_read_marker_targets_and_prune() {
        let db = SqliteStorage::open_in_memory().expect("open in-memory");
        assert_eq!(db.schema_version().await.unwrap(), SCHEMA_VERSION);

        let ids = db
            .insert_batch(vec![
                sample_msg("#Rust", 1_000, "alice", "hello rust world"),
                sample_msg("#Rust", 2_000, "bob", "async tokio irc client"),
                sample_msg("#Rust", 3_000, "alice", "sqlite fts5 full text search"),
                sample_msg("#Linux", 4_000, "carol", "alpine musl static binary"),
            ])
            .await
            .unwrap();
        assert_eq!(ids.len(), 4);

        // Latest pagination (chronological order)
        let latest = db
            .fetch_history("libera", "#rust", HistoryCursor::Latest, 2)
            .await
            .unwrap();
        assert_eq!(latest.len(), 2);
        assert_eq!(latest[0].ts_ms, 2_000);
        assert_eq!(latest[1].ts_ms, 3_000);

        // BeforeId pagination
        let older = db
            .fetch_history("libera", "#rust", HistoryCursor::BeforeId(ids[1].0), 10)
            .await
            .unwrap();
        assert_eq!(older.len(), 1);
        assert_eq!(older[0].body, "hello rust world");

        // AfterTsMs pagination
        let newer = db
            .fetch_history("libera", "#rust", HistoryCursor::AfterTsMs(1_500), 10)
            .await
            .unwrap();
        assert_eq!(newer.len(), 2);

        // FTS5 search with filter
        let hits = db
            .search_messages(
                "fts5",
                SearchFilter {
                    network: Some("libera".into()),
                    target: Some("#rust".into()),
                    ..SearchFilter::default()
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].sender_nick.as_deref(), Some("alice"));

        // Read markers
        assert!(db
            .get_read_marker("libera", "#rust")
            .await
            .unwrap()
            .is_none());
        db.set_read_marker(ReadMarker {
            network: "libera".into(),
            target: "#rust".into(),
            last_read_ts_ms: 3_000,
            last_read_msg_id: Some(ids[2]),
            updated_at_ms: 5_000,
        })
        .await
        .unwrap();
        let rm = db
            .get_read_marker("libera", "#rust")
            .await
            .unwrap()
            .expect("marker saved");
        assert_eq!(rm.last_read_ts_ms, 3_000);
        assert_eq!(rm.last_read_msg_id, Some(ids[2]));

        // List targets with since_ts_ms filter
        let targets = db.list_targets("libera", Some(3_500)).await.unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].name, "#linux");

        // Prune to max 1 message per target and verify FTS5 stays synchronized
        let pruned = db
            .prune(
                &RetentionPolicy {
                    max_age_days: None,
                    max_messages_per_target: Some(1),
                },
                10_000,
            )
            .await
            .unwrap();
        assert_eq!(pruned, 2);

        let after_prune = db
            .search_messages("tokio", SearchFilter::default(), 10)
            .await
            .unwrap();
        assert!(after_prune.is_empty());
    }

    #[tokio::test]
    async fn sqlite_file_persistence_and_idempotent_migrations() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("crusty.db");

        {
            let db = SqliteStorage::open(&db_path).unwrap();
            db.insert_message(sample_msg("#general", 1_000, "alice", "persisted"))
                .await
                .unwrap();
        }

        // Reopen existing DB: migrations must be idempotent and data intact.
        let db2 = SqliteStorage::open(&db_path).unwrap();
        assert_eq!(db2.schema_version().await.unwrap(), SCHEMA_VERSION);
        let hist = db2
            .fetch_history("libera", "#general", HistoryCursor::Latest, 10)
            .await
            .unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].body, "persisted");
    }

    #[tokio::test]
    async fn fts5_punctuation_search_read_marker_preservation_and_prune_last_msg() {
        let db = SqliteStorage::open_in_memory().unwrap();
        let mut dm = sample_msg(
            "Alice",
            1_000,
            "Alice",
            "check https://example.com/foo-bar c++",
        );
        dm.target_kind = TargetKind::Query;
        db.insert_message(dm).await.unwrap();

        // FTS5 punctuation queries must not fail with syntax errors
        let hits = db
            .search_messages("https://example.com/foo-bar", SearchFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);

        let hits_cpp = db
            .search_messages("c++", SearchFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(hits_cpp.len(), 1);

        // set_read_marker must preserve target display_name ("Alice") and TargetKind::Query
        db.set_read_marker(ReadMarker {
            network: "libera".into(),
            target: "alice".into(),
            last_read_ts_ms: 1_000,
            last_read_msg_id: None,
            updated_at_ms: 2_000,
        })
        .await
        .unwrap();
        let targets = db.list_targets("libera", None).await.unwrap();
        assert_eq!(targets[0].display_name, "Alice");
        assert_eq!(targets[0].kind, TargetKind::Query);

        // Pruning all messages must clear stale last_message_id on targets
        let deleted = db
            .prune(
                &RetentionPolicy {
                    max_age_days: Some(1),
                    max_messages_per_target: None,
                },
                1_000 + 2 * 86_400_000,
            )
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        let targets_after = db.list_targets("libera", None).await.unwrap();
        assert_eq!(targets_after[0].last_message_id, None);
    }

    #[tokio::test]
    async fn msgid_deduplication_is_idempotent() {
        let db = SqliteStorage::open_in_memory().unwrap();
        let m1 = sample_msg("#rust", 1_000, "alice", "hello");
        let m2 = sample_msg("#rust", 1_000, "alice", "hello"); // same msgid "m-1000"

        let ids = db.insert_batch(vec![m1.clone(), m2]).await.unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], ids[1]);

        let id3 = db.insert_message(m1).await.unwrap();
        assert_eq!(id3, ids[0]);

        let hist = db
            .fetch_history("libera", "#rust", HistoryCursor::Latest, 10)
            .await
            .unwrap();
        assert_eq!(hist.len(), 1);
    }

    #[tokio::test]
    async fn per_network_sqlite_dir_creates_separate_dbs_and_searches_across_them() {
        let dir = tempfile::TempDir::new().unwrap();
        let logs_dir = dir.path().join("logs");

        {
            let db = SqliteStorage::open_dir(&logs_dir).unwrap();
            let mut m_libera = sample_msg("#rust", 1_000, "alice", "rustlang on libera");
            m_libera.network = "libera".into();

            let mut m_brasirc = sample_msg("#brasil", 2_000, "bob", "rustlang on brasirc");
            m_brasirc.network = "brasirc".into();

            let ids = db.insert_batch(vec![m_libera, m_brasirc]).await.unwrap();
            assert_eq!(ids.len(), 2);

            assert!(logs_dir.join("libera.db").exists());
            assert!(logs_dir.join("brasirc.db").exists());
            // Querying a network without a DB does not create an empty file.
            assert!(db
                .fetch_history("unused", "#test", HistoryCursor::Latest, 10)
                .await
                .unwrap()
                .is_empty());
            assert!(!logs_dir.join("unused.db").exists());
        }

        // Reopen directory and verify cross-network search + per-network history + prune
        let db2 = SqliteStorage::open_dir(&logs_dir).unwrap();
        let libera_hist = db2
            .fetch_history("libera", "#rust", HistoryCursor::Latest, 10)
            .await
            .unwrap();
        assert_eq!(libera_hist.len(), 1);
        assert_eq!(libera_hist[0].body, "rustlang on libera");

        let brasirc_hist = db2
            .fetch_history("brasirc", "#brasil", HistoryCursor::Latest, 10)
            .await
            .unwrap();
        assert_eq!(brasirc_hist.len(), 1);
        assert_eq!(brasirc_hist[0].body, "rustlang on brasirc");

        let all_hits = db2
            .search_messages("rustlang", SearchFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(all_hits.len(), 2);
        // Sorted newest-first across networks
        assert_eq!(all_hits[0].network, "brasirc");
        assert_eq!(all_hits[1].network, "libera");

        let deleted = db2
            .prune(
                &RetentionPolicy {
                    max_age_days: Some(1),
                    max_messages_per_target: None,
                },
                2_000 + 2 * 86_400_000,
            )
            .await
            .unwrap();
        assert_eq!(deleted, 2);
    }

    #[tokio::test]
    async fn replay_without_msgid_deduplicates_backdated_and_preserves_live_repeats() {
        let db = SqliteStorage::open_in_memory().unwrap();

        // 1. Historical/backdated message replayed on reconnect without msgid (or with new msgid)
        let mut orig = sample_msg("#brasil", 1_000_000, "hcarpediem", "3 tb");
        orig.msgid = None;
        let id1 = db.insert_message(orig.clone()).await.unwrap();

        let mut replay_no_id = orig.clone();
        replay_no_id.ts_ms = 1_000_500; // within ±2s server-time rounding
        let id2 = db.insert_message(replay_no_id).await.unwrap();
        assert_eq!(id2, id1);

        let mut replay_new_id = orig;
        replay_new_id.msgid = Some("replayed-fresh-id".into());
        let id3 = db.insert_message(replay_new_id).await.unwrap();
        assert_eq!(id3, id1);

        let hist = db
            .fetch_history("libera", "#brasil", HistoryCursor::Latest, 10)
            .await
            .unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].body, "3 tb");

        // 2. Two live identical messages sent 500ms apart without msgid are both preserved
        let now_ms = now_utc_ms();
        let mut live1 = sample_msg("#brasil", now_ms, "alice", "lol");
        live1.msgid = None;
        let mut live2 = sample_msg("#brasil", now_ms + 500, "alice", "lol");
        live2.msgid = None;
        let live_ids = db.insert_batch(vec![live1, live2]).await.unwrap();
        assert_ne!(live_ids[0], live_ids[1]);

        let hist2 = db
            .fetch_history("libera", "#brasil", HistoryCursor::Latest, 10)
            .await
            .unwrap();
        assert_eq!(hist2.len(), 3);
    }

    #[tokio::test]
    async fn ignores_add_list_remove_and_case_insensitive_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let db = SqliteStorage::open_dir(dir.path()).unwrap();

        db.add_ignore("libera", "SpamBot").await.unwrap();
        db.add_ignore("libera", "spambot").await.unwrap(); // case-insensitive upsert
        db.add_ignore("libera", "*!*@evil.example").await.unwrap();
        db.add_ignore("oftc", "troll*").await.unwrap();

        let libera_rules = db.list_ignores(Some("libera")).await.unwrap();
        assert_eq!(libera_rules.len(), 2);

        let all_rules = db.list_ignores(None).await.unwrap();
        assert_eq!(all_rules.len(), 3);

        assert!(db.remove_ignore("libera", "SPAMBOT").await.unwrap());
        assert!(!db.remove_ignore("libera", "nonexistent").await.unwrap());
        assert_eq!(db.list_ignores(Some("libera")).await.unwrap().len(), 1);
    }
}
