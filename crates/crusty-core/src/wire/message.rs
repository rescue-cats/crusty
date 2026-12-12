use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use crate::error::ParseError;
use crate::wire::prefix::Prefix;
use crate::wire::tags::Tags;

/// Classic RFC 1459 line length limit (bytes, including `\r\n`).
pub const MAX_CLASSIC_LINE_LEN: usize = 512;

/// IRCv3 maximum tags section length (bytes, including leading `@` and trailing space).
pub const MAX_TAGS_LEN: usize = 8191;

/// Safe upper bound for incoming IRC frames to prevent OOM on untrusted input.
/// Covers 8191-byte IRCv3 tags + generous server message body (e.g. `LINELEN` up to 8192).
pub const MAX_INCOMING_FRAME_LEN: usize = 16_384;

/// A parsed RFC 1459 / IRCv3 wire message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub tags: Tags,
    pub prefix: Option<Prefix>,
    pub command: String,
    pub params: Vec<String>,
}

impl Message {
    /// Creates a new message with no tags or prefix.
    #[must_use]
    pub fn new(command: impl Into<String>, params: Vec<String>) -> Self {
        Self {
            tags: Tags::new(),
            prefix: None,
            command: command.into().to_ascii_uppercase(),
            params,
        }
    }

    #[must_use]
    pub fn with_tags(mut self, tags: Tags) -> Self {
        self.tags = tags;
        self
    }

    #[must_use]
    pub fn with_prefix(mut self, prefix: Prefix) -> Self {
        self.prefix = Some(prefix);
        self
    }

    /// Parses a raw IRC wire line (bytes) with strict UTF-8 primary decoding
    /// and lossy UTF-8 fallback for legacy non-UTF-8 networks.
    pub fn parse_bytes(raw: &[u8]) -> Result<Self, ParseError> {
        Self::parse_bytes_with_limit(raw, MAX_INCOMING_FRAME_LEN)
    }

    /// Parses a raw IRC wire line enforcing a custom maximum byte length.
    pub fn parse_bytes_with_limit(raw: &[u8], max_len: usize) -> Result<Self, ParseError> {
        if raw.len() > max_len {
            return Err(ParseError::LineTooLong {
                max: max_len,
                actual: raw.len(),
            });
        }

        let decoded: Cow<'_, str> = match std::str::from_utf8(raw) {
            Ok(s) => Cow::Borrowed(s),
            Err(_) => String::from_utf8_lossy(raw),
        };

        Self::parse_str(decoded.as_ref())
    }

    /// Parses a UTF-8 IRC wire line (with or without trailing `\r\n` / `\n`).
    pub fn parse_str(line: &str) -> Result<Self, ParseError> {
        let mut rest = line
            .strip_suffix("\r\n")
            .or_else(|| line.strip_suffix('\n'))
            .or_else(|| line.strip_suffix('\r'))
            .unwrap_or(line);

        if rest.is_empty() {
            return Err(ParseError::EmptyLine);
        }

        // 1. Optional IRCv3 tags: `@key=val;... `
        let tags = if let Some(after_at) = rest.strip_prefix('@') {
            let (tag_str, remainder) = match after_at.split_once(' ') {
                Some((t, r)) => (t, r),
                None => return Err(ParseError::MissingCommand),
            };
            // Include `@` + space in the 8191-byte IRCv3 limit.
            let section_len = tag_str.len() + 2;
            if section_len > MAX_TAGS_LEN {
                return Err(ParseError::TagsTooLong {
                    max: MAX_TAGS_LEN,
                    actual: section_len,
                });
            }
            rest = remainder.trim_start_matches(' ');
            Tags::parse_raw(tag_str)?
        } else {
            Tags::new()
        };

        // 2. Optional prefix: `:prefix `
        let prefix = if let Some(after_colon) = rest.strip_prefix(':') {
            let (prefix_str, remainder) = match after_colon.split_once(' ') {
                Some((p, r)) => (p, r),
                None => return Err(ParseError::MissingCommand),
            };
            rest = remainder.trim_start_matches(' ');
            Some(Prefix::from_str(prefix_str)?)
        } else {
            None
        };

        // 3. Command token (letters or 3-digit numeric)
        if rest.is_empty() {
            return Err(ParseError::MissingCommand);
        }
        let (cmd_str, mut remainder) = match rest.split_once(' ') {
            Some((c, r)) => (c, r),
            None => (rest, ""),
        };
        if !is_valid_command(cmd_str) {
            return Err(ParseError::InvalidCommand(cmd_str.to_string()));
        }
        let command = cmd_str.to_ascii_uppercase();

        // 4. Parameters & optional `:trailing`
        let mut params = Vec::new();
        while !remainder.is_empty() {
            remainder = remainder.trim_start_matches(' ');
            if remainder.is_empty() {
                break;
            }
            if let Some(trailing) = remainder.strip_prefix(':') {
                params.push(trailing.to_string());
                break;
            }
            match remainder.split_once(' ') {
                Some((param, next)) => {
                    params.push(param.to_string());
                    remainder = next;
                }
                None => {
                    params.push(remainder.to_string());
                    break;
                }
            }
        }

        Ok(Self {
            tags,
            prefix,
            command,
            params,
        })
    }

    /// Serializes the message to an IRC wire line *including* `\r\n`.
    ///
    /// Strips any embedded `\r`, `\n`, or `\0` bytes from all components to prevent
    /// IRC protocol / CRLF injection.
    #[must_use]
    pub fn to_wire(&self) -> String {
        let mut out = String::new();
        if !self.tags.is_empty() {
            out.push('@');
            push_sanitized(&mut out, &self.tags.to_wire_without_at());
            out.push(' ');
        }
        if let Some(ref prefix) = self.prefix {
            out.push(':');
            push_sanitized(&mut out, &prefix.to_string());
            out.push(' ');
        }
        push_sanitized(&mut out, &self.command);

        let last_idx = self.params.len().saturating_sub(1);
        for (idx, param) in self.params.iter().enumerate() {
            out.push(' ');
            let is_last = idx == last_idx;
            let clean = sanitize_wire_str(param);
            let needs_colon =
                is_last && (clean.is_empty() || clean.contains(' ') || clean.starts_with(':'));
            if needs_colon {
                out.push(':');
            }
            if is_last {
                out.push_str(&clean);
            } else {
                // Non-final parameters cannot contain spaces or start with ':'.
                let mut first = true;
                for ch in clean.chars() {
                    if ch == ' ' || (first && ch == ':') {
                        continue;
                    }
                    first = false;
                    out.push(ch);
                }
            }
        }

        out.push_str("\r\n");
        out
    }

    /// Returns the 3-digit numeric code if `command` is a numeric reply.
    #[must_use]
    pub fn numeric(&self) -> Option<u16> {
        if self.command.len() == 3 && self.command.bytes().all(|b| b.is_ascii_digit()) {
            self.command.parse::<u16>().ok()
        } else {
            None
        }
    }
}

impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let wire = self.to_wire();
        f.write_str(wire.trim_end_matches("\r\n"))
    }
}

impl FromStr for Message {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_str(s)
    }
}

fn push_sanitized(out: &mut String, s: &str) {
    for ch in s.chars() {
        if ch != '\r' && ch != '\n' && ch != '\0' {
            out.push(ch);
        }
    }
}

fn sanitize_wire_str(s: &str) -> String {
    let mut clean = String::with_capacity(s.len());
    push_sanitized(&mut clean, s);
    clean
}

fn is_valid_command(cmd: &str) -> bool {
    if cmd.is_empty() {
        return false;
    }
    let is_alpha = cmd.bytes().all(|b| b.is_ascii_alphabetic());
    let is_numeric = cmd.len() == 3 && cmd.bytes().all(|b| b.is_ascii_digit());
    is_alpha || is_numeric
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn parse_full_ircv3_message() {
        let raw = b"@time=2026-12-11T19:00:00.000Z;msgid=abc123 :alice!~a@host.example PRIVMSG #rust :hello :world\r\n";
        let msg = Message::parse_bytes(raw).expect("parse");
        assert_eq!(msg.tags.get("time"), Some("2026-12-11T19:00:00.000Z"));
        assert_eq!(msg.tags.get("msgid"), Some("abc123"));
        assert_eq!(msg.prefix.as_ref().and_then(Prefix::nick), Some("alice"));
        assert_eq!(msg.command, "PRIVMSG");
        assert_eq!(msg.params, vec!["#rust", "hello :world"]);

        let wire = msg.to_wire();
        let reparsed = Message::parse_bytes(wire.as_bytes()).expect("reparse");
        assert_eq!(reparsed, msg);
    }

    #[test]
    fn parse_lossy_non_utf8_fallback() {
        let raw = b":nick!u@h PRIVMSG #legacy :caf\xe9\r\n";
        let msg = Message::parse_bytes(raw).expect("lossy parse");
        assert_eq!(msg.params[1], "caf\u{FFFD}");
    }

    #[test]
    fn reject_oversized_frame_and_tags() {
        let huge = vec![b'A'; MAX_INCOMING_FRAME_LEN + 1];
        assert!(matches!(
            Message::parse_bytes(&huge),
            Err(ParseError::LineTooLong { .. })
        ));

        let mut big_tags = String::from("@k=");
        big_tags.push_str(&"a".repeat(MAX_TAGS_LEN));
        big_tags.push_str(" PING :x\r\n");
        assert!(matches!(
            Message::parse_str(&big_tags),
            Err(ParseError::TagsTooLong { .. })
        ));
    }

    #[test]
    fn trailing_empty_and_colon_params_round_trip() {
        let m1 = Message::new("PRIVMSG", vec!["#chan".into(), String::new()]);
        assert_eq!(m1.to_wire(), "PRIVMSG #chan :\r\n");
        assert_eq!(Message::parse_str(&m1.to_wire()).unwrap(), m1);

        let m2 = Message::new("PRIVMSG", vec!["#chan".into(), ":leading".into()]);
        assert_eq!(m2.to_wire(), "PRIVMSG #chan ::leading\r\n");
        assert_eq!(Message::parse_str(&m2.to_wire()).unwrap(), m2);
    }

    #[test]
    fn to_wire_strips_crlf_and_nul_preventing_injection() {
        let injected = Message::new(
            "PRIVMSG",
            vec!["#chan\r\nQUIT :evil".into(), "hi\r\nQUIT :bye\0!".into()],
        );
        let wire = injected.to_wire();
        assert!(wire.ends_with("\r\n"));
        let body = &wire[..wire.len() - 2];
        assert!(!body.contains('\r'));
        assert!(!body.contains('\n'));
        assert!(!body.contains('\0'));
    }

    proptest! {
        #[test]
        fn untrusted_bytes_never_panic(data in prop::collection::vec(any::<u8>(), 0..512)) {
            let _ = Message::parse_bytes(&data);
        }

        #[test]
        fn valid_message_round_trip(
            cmd in "[A-Z]{2,10}",
            middle in prop::collection::vec("[a-zA-Z0-9#&_+-]{1,16}", 0..4),
            trailing in prop::option::of("[^\0\r\n]{0,64}")
        ) {
            let mut params = middle;
            if let Some(t) = trailing {
                params.push(t);
            }
            let msg = Message::new(cmd, params);
            let wire = msg.to_wire();
            let parsed = Message::parse_bytes(wire.as_bytes()).expect("round-trip");
            prop_assert_eq!(parsed, msg);
        }
    }
}
