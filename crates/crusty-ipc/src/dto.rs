use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Current `crusty-ipc` protocol version (`MAJOR.MINOR`).
pub const PROTOCOL_VERSION: &str = "1.0";

/// Returns `true` if `client_version` and `server_version` share the same MAJOR version.
#[must_use]
pub fn is_protocol_compatible(client_version: &str, server_version: &str) -> bool {
    let parse_major = |v: &str| v.split('.').next().and_then(|m| m.parse::<u32>().ok());
    match (parse_major(client_version), parse_major(server_version)) {
        (Some(c), Some(s)) => c == s,
        _ => false,
    }
}

/// Canonical RPC method names per `docs/ipc-protocol.md`.
pub mod methods {
    // session.*
    pub const SESSION_HELLO: &str = "session.hello";
    pub const SESSION_PING: &str = "session.ping";
    pub const SESSION_SUBSCRIBE: &str = "session.subscribe";
    pub const SESSION_DETACH: &str = "session.detach";

    // daemon.*
    pub const DAEMON_STATUS: &str = "daemon.status";
    pub const DAEMON_RELOAD: &str = "daemon.reload";
    pub const DAEMON_SHUTDOWN: &str = "daemon.shutdown";

    // network.*
    pub const NETWORK_LIST: &str = "network.list";
    pub const NETWORK_CONNECT: &str = "network.connect";
    pub const NETWORK_DISCONNECT: &str = "network.disconnect";
    pub const NETWORK_ADD: &str = "network.add";
    pub const NETWORK_REMOVE: &str = "network.remove";
    pub const NETWORK_MOTD: &str = "network.motd";

    // channel.*
    pub const CHANNEL_LIST: &str = "channel.list";
    pub const CHANNEL_JOIN: &str = "channel.join";
    pub const CHANNEL_PART: &str = "channel.part";
    pub const CHANNEL_TOPIC: &str = "channel.topic";
    pub const CHANNEL_NAMES: &str = "channel.names";
    pub const CHANNEL_MODE: &str = "channel.mode";

    // message.*
    pub const MESSAGE_SEND: &str = "message.send";
    pub const MESSAGE_NOTICE: &str = "message.notice";
    pub const MESSAGE_ACTION: &str = "message.action";
    pub const MESSAGE_CTCP: &str = "message.ctcp";
    pub const MESSAGE_RAW: &str = "message.raw";

    // history.*
    pub const HISTORY_FETCH: &str = "history.fetch";
    pub const HISTORY_SEARCH: &str = "history.search";
    pub const HISTORY_MARK_READ: &str = "history.mark_read";

    // nick.*
    pub const NICK_CHANGE: &str = "nick.change";
    pub const NICK_WHOIS: &str = "nick.whois";
    pub const NICK_AWAY: &str = "nick.away";

    // Push event notification method
    pub const EVENT_PUSH: &str = "event";
}

// -----------------------------------------------------------------------------
// Session DTOs
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionFilter {
    /// If `Some`, only deliver events belonging to these network names (plus global events).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub networks: Option<Vec<String>>,
    /// If `Some`, only deliver events whose `kind` string is in this list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_kinds: Option<Vec<String>>,
}

impl SubscriptionFilter {
    /// Returns `true` if `event` passes this subscription filter.
    #[must_use]
    pub fn matches(&self, event: &IpcEvent) -> bool {
        if let Some(ref kinds) = self.event_kinds {
            if !kinds.iter().any(|k| k == event.kind_name()) {
                return false;
            }
        }
        if let Some(ref nets) = self.networks {
            if let Some(ev_net) = event.network() {
                if !nets.iter().any(|n| n == ev_net) {
                    return false;
                }
            }
        }
        true
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHelloParams {
    pub protocol_version: String,
    pub client_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscriptions: Option<SubscriptionFilter>,
}

impl std::fmt::Debug for SessionHelloParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHelloParams")
            .field("protocol_version", &self.protocol_version)
            .field("client_name", &self.client_name)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("subscriptions", &self.subscriptions)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHelloResult {
    pub server_version: String,
    pub protocol_version: String,
    pub session_id: String,
    pub last_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSubscribeParams {
    pub subscriptions: SubscriptionFilter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPingResult {
    pub ts: String,
}

// -----------------------------------------------------------------------------
// Daemon DTOs
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatusResult {
    pub version: String,
    pub protocol_version: String,
    pub uptime_secs: u64,
    pub connected_networks: usize,
    pub active_ipc_sessions: usize,
    pub bouncer_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonReloadResult {
    pub reloaded: bool,
    pub message: String,
}

// -----------------------------------------------------------------------------
// Network DTOs
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionPhaseDto {
    Disconnected,
    Connecting,
    NegotiatingCaps,
    Authenticating,
    Registering,
    Registered,
    Reconnecting,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkSummary {
    pub name: String,
    pub phase: ConnectionPhaseDto,
    pub nick: String,
    pub server: String,
    pub port: u16,
    pub tls: bool,
    pub active_caps: Vec<String>,
    pub channels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkListResult {
    pub networks: Vec<NetworkSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkConnectParams {
    pub network: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkDisconnectParams {
    pub network: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkAddParams {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub nick: String,
    #[serde(default)]
    pub auto_join: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkRemoveParams {
    pub network: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkMotdParams {
    pub network: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

// -----------------------------------------------------------------------------
// Channel DTOs
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelMemberDto {
    pub nick: String,
    pub prefixes: Vec<char>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub away: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelSummary {
    pub network: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    pub member_count: usize,
    pub modes: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelListResult {
    pub channels: Vec<ChannelSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelJoinParams {
    pub network: String,
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelPartParams {
    pub network: String,
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelTopicParams {
    pub network: String,
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelNamesParams {
    pub network: String,
    pub channel: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelNamesResult {
    pub network: String,
    pub channel: String,
    pub members: Vec<ChannelMemberDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelModeParams {
    pub network: String,
    pub channel: String,
    pub modes: Vec<String>,
}

// -----------------------------------------------------------------------------
// Message DTOs
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSendParams {
    pub network: String,
    pub target: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageNoticeParams {
    pub network: String,
    pub target: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageActionParams {
    pub network: String,
    pub target: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageCtcpParams {
    pub network: String,
    pub target: String,
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageRawParams {
    pub network: String,
    pub line: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSendResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msgid: Option<String>,
}

// -----------------------------------------------------------------------------
// History & Read-Marker DTOs
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryMessageDto {
    pub id: i64,
    pub network: String,
    pub target: String,
    pub ts_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msgid: Option<String>,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_nick: Option<String>,
    pub body: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: BTreeMap<String, Option<String>>,
    pub is_highlight: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryFetchParams {
    pub network: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_ts_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_ts_ms: Option<i64>,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryFetchResult {
    pub messages: Vec<HistoryMessageDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySearchParams {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_nick: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySearchResult {
    pub messages: Vec<HistoryMessageDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryMarkReadParams {
    pub network: String,
    pub target: String,
    pub last_read_ts_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_read_msg_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadMarkerDto {
    pub network: String,
    pub target: String,
    pub last_read_ts_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_read_msg_id: Option<i64>,
}

// -----------------------------------------------------------------------------
// Nick DTOs
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NickChangeParams {
    pub network: String,
    pub nick: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NickWhoisParams {
    pub network: String,
    pub nick: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NickAwayParams {
    pub network: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

// -----------------------------------------------------------------------------
// Push Event Stream (`method: "event"`)
// -----------------------------------------------------------------------------

/// Envelope for every daemon -> client push event (`method: "event"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub seq: u64,
    pub ts: String,
    #[serde(flatten)]
    pub event: IpcEvent,
}

/// Typed push events matching `docs/ipc-protocol.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data")]
pub enum IpcEvent {
    #[serde(rename = "network.state_changed")]
    NetworkStateChanged {
        network: String,
        phase: ConnectionPhaseDto,
        nick: String,
    },
    #[serde(rename = "channel.joined")]
    ChannelJoined {
        network: String,
        channel: String,
        nick: String,
        is_self: bool,
    },
    #[serde(rename = "channel.parted")]
    ChannelParted {
        network: String,
        channel: String,
        nick: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        is_self: bool,
    },
    #[serde(rename = "channel.kicked")]
    ChannelKicked {
        network: String,
        channel: String,
        nick: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        is_self: bool,
    },
    #[serde(rename = "channel.topic")]
    ChannelTopic {
        network: String,
        channel: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        topic: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        set_by: Option<String>,
    },
    #[serde(rename = "channel.mode")]
    ChannelMode {
        network: String,
        channel: String,
        modes: Vec<String>,
    },
    #[serde(rename = "channel.names_updated")]
    ChannelNamesUpdated {
        network: String,
        channel: String,
        members: Vec<ChannelMemberDto>,
    },
    #[serde(rename = "message.received")]
    MessageReceived {
        network: String,
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender: Option<String>,
        kind: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        msgid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_time: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        tags: BTreeMap<String, Option<String>>,
        is_highlight: bool,
        is_echo: bool,
    },
    #[serde(rename = "user.nick")]
    UserNick {
        network: String,
        old_nick: String,
        new_nick: String,
        is_self: bool,
    },
    #[serde(rename = "user.quit")]
    UserQuit {
        network: String,
        nick: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    #[serde(rename = "user.away")]
    UserAway {
        network: String,
        nick: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    #[serde(rename = "user.account")]
    UserAccount {
        network: String,
        nick: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    #[serde(rename = "read_marker.updated")]
    ReadMarkerUpdated {
        network: String,
        target: String,
        last_read_ts_ms: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_read_msg_id: Option<i64>,
    },
    #[serde(rename = "server.reply")]
    ServerReply {
        network: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        code: String,
        text: String,
    },
    #[serde(rename = "stream.lagged")]
    StreamLagged { dropped_count: u64 },
}

impl IpcEvent {
    #[must_use]
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::NetworkStateChanged { .. } => "network.state_changed",
            Self::ChannelJoined { .. } => "channel.joined",
            Self::ChannelParted { .. } => "channel.parted",
            Self::ChannelKicked { .. } => "channel.kicked",
            Self::ChannelTopic { .. } => "channel.topic",
            Self::ChannelMode { .. } => "channel.mode",
            Self::ChannelNamesUpdated { .. } => "channel.names_updated",
            Self::MessageReceived { .. } => "message.received",
            Self::UserNick { .. } => "user.nick",
            Self::UserQuit { .. } => "user.quit",
            Self::UserAway { .. } => "user.away",
            Self::UserAccount { .. } => "user.account",
            Self::ReadMarkerUpdated { .. } => "read_marker.updated",
            Self::ServerReply { .. } => "server.reply",
            Self::StreamLagged { .. } => "stream.lagged",
        }
    }

    #[must_use]
    pub fn network(&self) -> Option<&str> {
        match self {
            Self::NetworkStateChanged { network, .. }
            | Self::ChannelJoined { network, .. }
            | Self::ChannelParted { network, .. }
            | Self::ChannelKicked { network, .. }
            | Self::ChannelTopic { network, .. }
            | Self::ChannelMode { network, .. }
            | Self::ChannelNamesUpdated { network, .. }
            | Self::MessageReceived { network, .. }
            | Self::UserNick { network, .. }
            | Self::UserQuit { network, .. }
            | Self::UserAway { network, .. }
            | Self::UserAccount { network, .. }
            | Self::ReadMarkerUpdated { network, .. }
            | Self::ServerReply { network, .. } => Some(network),
            Self::StreamLagged { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_compatibility_and_event_filtering() {
        assert!(is_protocol_compatible("1.0", "1.2"));
        assert!(!is_protocol_compatible("2.0", "1.0"));
        assert!(!is_protocol_compatible("bad", "1.0"));

        let ev = IpcEvent::MessageReceived {
            network: "libera".into(),
            target: "#rust".into(),
            sender: Some("alice".into()),
            kind: "privmsg".into(),
            text: "hi".into(),
            msgid: Some("m1".into()),
            server_time: None,
            tags: BTreeMap::new(),
            is_highlight: false,
            is_echo: false,
        };

        let env = EventEnvelope {
            seq: 42,
            ts: "2026-12-11T18:00:00Z".into(),
            event: ev.clone(),
        };
        let json = serde_json::to_string(&env).unwrap();
        assert!(json.contains(r#""kind":"message.received""#));
        let parsed: EventEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, env);

        let filter = SubscriptionFilter {
            networks: Some(vec!["libera".into()]),
            event_kinds: Some(vec!["message.received".into()]),
        };
        assert!(filter.matches(&ev));

        let other_filter = SubscriptionFilter {
            networks: Some(vec!["oftc".into()]),
            event_kinds: None,
        };
        assert!(!other_filter.matches(&ev));
    }
}
