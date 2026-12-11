use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::wire::Message;

const CTCP_DELIM: char = '\x01';

/// Parsed CTCP message framed inside `PRIVMSG` (request) or `NOTICE` (reply).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CtcpMessage {
    Action(String),
    Version(Option<String>),
    Ping(String),
    Time(Option<String>),
    ClientInfo(Option<String>),
    Unknown { tag: String, params: Option<String> },
}

impl CtcpMessage {
    /// Parses a CTCP-framed string (`\x01TAG[ PARAMS]\x01`).
    /// Returns `None` if `text` is not a CTCP message.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let inner = text.strip_prefix(CTCP_DELIM)?;
        let inner = inner.strip_suffix(CTCP_DELIM).unwrap_or(inner);
        if inner.is_empty() {
            return None;
        }

        let (tag_raw, params_raw) = match inner.split_once(' ') {
            Some((t, p)) => (t, Some(p)),
            None => (inner, None),
        };
        let tag = tag_raw.to_ascii_uppercase();
        let params = params_raw
            .filter(|p| !p.is_empty())
            .map(ToString::to_string);

        Some(match tag.as_str() {
            "ACTION" => Self::Action(params.unwrap_or_default()),
            "VERSION" => Self::Version(params),
            "PING" => Self::Ping(params.unwrap_or_default()),
            "TIME" => Self::Time(params),
            "CLIENTINFO" => Self::ClientInfo(params),
            _ => Self::Unknown { tag, params },
        })
    }

    /// Formats this CTCP message into `\x01TAG[ PARAMS]\x01`.
    #[must_use]
    pub fn to_wire(&self) -> String {
        let (tag, params): (&str, Option<&str>) = match self {
            Self::Action(text) => ("ACTION", Some(text.as_str())),
            Self::Version(p) => ("VERSION", p.as_deref()),
            Self::Ping(p) => ("PING", if p.is_empty() { None } else { Some(p.as_str()) }),
            Self::Time(p) => ("TIME", p.as_deref()),
            Self::ClientInfo(p) => ("CLIENTINFO", p.as_deref()),
            Self::Unknown { tag, params } => (tag.as_str(), params.as_deref()),
        };

        match params {
            Some(p) if !p.is_empty() => format!("{CTCP_DELIM}{tag} {p}{CTCP_DELIM}"),
            _ => format!("{CTCP_DELIM}{tag}{CTCP_DELIM}"),
        }
    }
}

/// Configuration for automated CTCP replies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CtcpConfig {
    /// Whether automated CTCP replies (`VERSION`, `PING`, `TIME`, `CLIENTINFO`) are enabled.
    pub reply_enabled: bool,
    /// `VERSION` reply payload.
    pub version_reply: String,
    /// Sliding-window duration for global CTCP reply rate limiting.
    pub rate_window: Duration,
    /// Maximum automated CTCP replies allowed per `rate_window`.
    pub max_replies_per_window: usize,
}

impl Default for CtcpConfig {
    fn default() -> Self {
        Self {
            reply_enabled: true,
            version_reply: format!("crusty {}", env!("CARGO_PKG_VERSION")),
            rate_window: Duration::from_secs(10),
            max_replies_per_window: 3,
        }
    }
}

/// Rate-limited responder for inbound CTCP requests.
#[derive(Debug, Clone)]
pub struct CtcpResponder {
    config: CtcpConfig,
    recent_replies: VecDeque<Instant>,
}

impl CtcpResponder {
    #[must_use]
    pub fn new(config: CtcpConfig) -> Self {
        Self {
            config,
            recent_replies: VecDeque::new(),
        }
    }

    /// Builds a rate-limited `NOTICE` reply for an inbound CTCP request, if applicable.
    /// Never replies to `ACTION` or `Unknown` requests, and respects `reply_enabled` and rate limits.
    pub fn build_reply(
        &mut self,
        sender_nick: &str,
        ctcp: &CtcpMessage,
        now: Instant,
        utc_time_str: &str,
    ) -> Option<Message> {
        if !self.config.reply_enabled {
            return None;
        }

        let reply = match ctcp {
            CtcpMessage::Version(_) => {
                CtcpMessage::Version(Some(self.config.version_reply.clone()))
            }
            CtcpMessage::Ping(payload) => CtcpMessage::Ping(payload.clone()),
            CtcpMessage::Time(_) => CtcpMessage::Time(Some(utc_time_str.to_string())),
            CtcpMessage::ClientInfo(_) => {
                CtcpMessage::ClientInfo(Some("ACTION VERSION PING TIME CLIENTINFO".into()))
            }
            CtcpMessage::Action(_) | CtcpMessage::Unknown { .. } => return None,
        };

        // Prune expired timestamps from the sliding window.
        while let Some(&front) = self.recent_replies.front() {
            if now.saturating_duration_since(front) >= self.config.rate_window {
                self.recent_replies.pop_front();
            } else {
                break;
            }
        }

        if self.recent_replies.len() >= self.config.max_replies_per_window {
            return None;
        }

        self.recent_replies.push_back(now);
        Some(Message::new(
            "NOTICE",
            vec![sender_nick.to_string(), reply.to_wire()],
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_ctcp() {
        let action = CtcpMessage::parse("\x01ACTION waves hello\x01").unwrap();
        assert_eq!(action, CtcpMessage::Action("waves hello".into()));
        assert_eq!(action.to_wire(), "\x01ACTION waves hello\x01");

        let ver = CtcpMessage::parse("\x01VERSION\x01").unwrap();
        assert_eq!(ver, CtcpMessage::Version(None));
        assert_eq!(ver.to_wire(), "\x01VERSION\x01");

        assert!(CtcpMessage::parse("normal message").is_none());
    }

    #[test]
    fn ctcp_responder_rate_limits_and_toggle() {
        let start = Instant::now();
        let cfg = CtcpConfig {
            reply_enabled: true,
            version_reply: "crusty-test".into(),
            rate_window: Duration::from_secs(10),
            max_replies_per_window: 2,
        };
        let mut responder = CtcpResponder::new(cfg);

        assert!(responder
            .build_reply("alice", &CtcpMessage::Version(None), start, "2026-12-11Z")
            .is_some());
        assert!(responder
            .build_reply(
                "bob",
                &CtcpMessage::Ping("12345".into()),
                start,
                "2026-12-11Z"
            )
            .is_some());
        // 3rd reply within window is rate-limited
        assert!(responder
            .build_reply("carol", &CtcpMessage::Time(None), start, "2026-12-11Z")
            .is_none());
        // After window elapses, replies resume
        let later = start + Duration::from_secs(11);
        let msg = responder
            .build_reply("carol", &CtcpMessage::Time(None), later, "2026-12-11Z")
            .expect("allowed after window");
        assert_eq!(msg.command, "NOTICE");
        assert_eq!(msg.params, vec!["carol", "\x01TIME 2026-12-11Z\x01"]);

        // Disabled responder never replies
        let mut disabled = CtcpResponder::new(CtcpConfig {
            reply_enabled: false,
            ..CtcpConfig::default()
        });
        assert!(disabled
            .build_reply("alice", &CtcpMessage::Version(None), start, "2026-12-11Z")
            .is_none());
    }
}
