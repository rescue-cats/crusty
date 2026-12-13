use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::StorageError;

/// Monotonic database row ID for a persisted message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct StoredId(pub i64);

/// Kind of IRC buffer/target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Channel,
    Query,
    Server,
}

impl TargetKind {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Channel => "channel",
            Self::Query => "query",
            Self::Server => "server",
        }
    }
}

impl fmt::Display for TargetKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TargetKind {
    type Err = StorageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "channel" => Ok(Self::Channel),
            "query" => Ok(Self::Query),
            "server" => Ok(Self::Server),
            other => Err(StorageError::InvalidInput(format!(
                "unknown target kind: {other}"
            ))),
        }
    }
}

/// Persisted message/event kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Privmsg,
    Notice,
    Action,
    Join,
    Part,
    Quit,
    Nick,
    Topic,
    Mode,
    Kick,
}

impl MessageKind {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Privmsg => "privmsg",
            Self::Notice => "notice",
            Self::Action => "action",
            Self::Join => "join",
            Self::Part => "part",
            Self::Quit => "quit",
            Self::Nick => "nick",
            Self::Topic => "topic",
            Self::Mode => "mode",
            Self::Kick => "kick",
        }
    }
}

impl fmt::Display for MessageKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MessageKind {
    type Err = StorageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "privmsg" => Ok(Self::Privmsg),
            "notice" => Ok(Self::Notice),
            "action" => Ok(Self::Action),
            "join" => Ok(Self::Join),
            "part" => Ok(Self::Part),
            "quit" => Ok(Self::Quit),
            "nick" => Ok(Self::Nick),
            "topic" => Ok(Self::Topic),
            "mode" => Ok(Self::Mode),
            "kick" => Ok(Self::Kick),
            other => Err(StorageError::InvalidInput(format!(
                "unknown message kind: {other}"
            ))),
        }
    }
}

/// Input payload for inserting a new event/message into [`crate::StorageBackend`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewMessage {
    pub network: String,
    /// Case-folded canonical target name (e.g., `#rust` or `alice`).
    pub target: String,
    /// Display target name (e.g., `#Rust` or `Alice`).
    pub target_display: String,
    pub target_kind: TargetKind,
    /// UTC timestamp in milliseconds since Unix epoch.
    pub ts_ms: i64,
    pub msgid: Option<String>,
    pub kind: MessageKind,
    pub sender_nick: Option<String>,
    pub sender_mask: Option<String>,
    pub account: Option<String>,
    pub body: String,
    pub tags: BTreeMap<String, Option<String>>,
    pub is_highlight: bool,
}

/// Persisted message record returned by history and FTS5 search queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMessage {
    pub id: StoredId,
    pub network: String,
    pub target: String,
    pub target_display: String,
    pub target_kind: TargetKind,
    pub ts_ms: i64,
    pub msgid: Option<String>,
    pub kind: MessageKind,
    pub sender_nick: Option<String>,
    pub sender_mask: Option<String>,
    pub account: Option<String>,
    pub body: String,
    pub tags: BTreeMap<String, Option<String>>,
    pub is_highlight: bool,
}

/// Pagination cursor for `fetch_history`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryCursor {
    /// Most recent `limit` messages (returned in chronological order).
    Latest,
    /// Messages strictly older than `id` (returned in chronological order).
    BeforeId(i64),
    /// Messages strictly newer than `id` (returned in chronological order).
    AfterId(i64),
    /// Messages with `ts_ms < ts` (returned in chronological order).
    BeforeTsMs(i64),
    /// Messages with `ts_ms > ts` (returned in chronological order).
    AfterTsMs(i64),
}

/// Optional filters for FTS5 `search_messages`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchFilter {
    pub network: Option<String>,
    pub target: Option<String>,
    pub sender_nick: Option<String>,
    pub since_ts_ms: Option<i64>,
    pub until_ts_ms: Option<i64>,
}

/// Shared read-marker state across `crusty-tui`, `crusty-bouncer`, and `draft/read-marker`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadMarker {
    pub network: String,
    pub target: String,
    pub last_read_ts_ms: i64,
    pub last_read_msg_id: Option<StoredId>,
    pub updated_at_ms: i64,
}

/// Summary of a stored target/buffer (supports `CHATHISTORY TARGETS` and TUI buffer list).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetSummary {
    pub network: String,
    pub name: String,
    pub display_name: String,
    pub kind: TargetKind,
    pub last_message_id: Option<StoredId>,
    pub last_message_ts_ms: Option<i64>,
}

/// Optional retention policy for periodic pruning.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    /// Delete messages older than this many days (`None` = unlimited).
    pub max_age_days: Option<u32>,
    /// Keep at most this many newest messages per target (`None` = unlimited).
    pub max_messages_per_target: Option<usize>,
}

/// Persistent per-network ignore rule stored in SQLite (`0004_ignores.sql`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnoreRule {
    pub network: String,
    pub pattern: String,
    pub created_at_ms: i64,
}
