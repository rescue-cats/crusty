use crate::wire::message::Message;

/// IRCv3 `standard-replies` message kind (`FAIL`, `WARN`, `NOTE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandardReplyKind {
    Fail,
    Warn,
    Note,
}

impl StandardReplyKind {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Fail => "FAIL",
            Self::Warn => "WARN",
            Self::Note => "NOTE",
        }
    }
}

/// Typed representation of core RFC 1459 and IRCv3 commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Cap {
        target: Option<String>,
        subcommand: String,
        params: Vec<String>,
    },
    Authenticate(String),
    Pass(String),
    Nick(String),
    User {
        username: String,
        realname: String,
    },
    Ping(String),
    Pong(String),
    Quit(Option<String>),
    Join {
        channels: String,
        keys: Option<String>,
    },
    Part {
        channel: String,
        reason: Option<String>,
    },
    Topic {
        channel: String,
        topic: Option<String>,
    },
    Names(Vec<String>),
    List(Vec<String>),
    Invite {
        nick: String,
        channel: String,
    },
    Kick {
        channel: String,
        nick: String,
        reason: Option<String>,
    },
    Privmsg {
        target: String,
        text: String,
    },
    Notice {
        target: String,
        text: String,
    },
    Tagmsg {
        target: String,
    },
    Mode {
        target: String,
        modes: Vec<String>,
    },
    Who(Vec<String>),
    Whois(Vec<String>),
    Away(Option<String>),
    Account(String),
    Chghost {
        user: String,
        host: String,
    },
    Setname(String),
    Batch {
        reference: String,
        batch_type: Option<String>,
        params: Vec<String>,
    },
    Chathistory(Vec<String>),
    Markread {
        target: String,
        timestamp: Option<String>,
    },
    StandardReply {
        kind: StandardReplyKind,
        command: String,
        code: String,
        context: Vec<String>,
        description: String,
    },
    Numeric(u16, Vec<String>),
    Raw(String, Vec<String>),
}

impl Command {
    /// Converts a parsed wire [`Message`] into a typed [`Command`].
    #[must_use]
    pub fn from_message(msg: &Message) -> Self {
        if let Some(num) = msg.numeric() {
            return Self::Numeric(num, msg.params.clone());
        }

        let p = &msg.params;
        match msg.command.as_str() {
            "CAP" if p.len() >= 2 => {
                // Server->client: `CAP <target> <subcmd> [params...]`
                // Client->server: `CAP <subcmd> [params...]`
                let sub_upper = p[0].to_ascii_uppercase();
                if matches!(
                    sub_upper.as_str(),
                    "LS" | "LIST" | "REQ" | "ACK" | "NAK" | "END" | "NEW" | "DEL"
                ) {
                    Self::Cap {
                        target: None,
                        subcommand: sub_upper,
                        params: p[1..].to_vec(),
                    }
                } else {
                    Self::Cap {
                        target: Some(p[0].clone()),
                        subcommand: p[1].to_ascii_uppercase(),
                        params: p[2..].to_vec(),
                    }
                }
            }
            "CAP" if p.len() == 1 => Self::Cap {
                target: None,
                subcommand: p[0].to_ascii_uppercase(),
                params: Vec::new(),
            },
            "AUTHENTICATE" if !p.is_empty() => Self::Authenticate(p[0].clone()),
            "PASS" if !p.is_empty() => Self::Pass(p[0].clone()),
            "NICK" if !p.is_empty() => Self::Nick(p[0].clone()),
            "USER" if p.len() >= 4 => Self::User {
                username: p[0].clone(),
                realname: p[3].clone(),
            },
            "PING" if !p.is_empty() => Self::Ping(p[0].clone()),
            "PONG" if !p.is_empty() => Self::Pong(p.last().cloned().unwrap_or_default()),
            "QUIT" => Self::Quit(p.first().cloned()),
            "JOIN" if !p.is_empty() => Self::Join {
                channels: p[0].clone(),
                keys: p.get(1).cloned(),
            },
            "PART" if !p.is_empty() => Self::Part {
                channel: p[0].clone(),
                reason: p.get(1).cloned(),
            },
            "TOPIC" if !p.is_empty() => Self::Topic {
                channel: p[0].clone(),
                topic: p.get(1).cloned(),
            },
            "NAMES" => Self::Names(p.clone()),
            "LIST" => Self::List(p.clone()),
            "INVITE" if p.len() >= 2 => Self::Invite {
                nick: p[0].clone(),
                channel: p[1].clone(),
            },
            "KICK" if p.len() >= 2 => Self::Kick {
                channel: p[0].clone(),
                nick: p[1].clone(),
                reason: p.get(2).cloned(),
            },
            "PRIVMSG" if p.len() >= 2 => Self::Privmsg {
                target: p[0].clone(),
                text: p[1].clone(),
            },
            "NOTICE" if p.len() >= 2 => Self::Notice {
                target: p[0].clone(),
                text: p[1].clone(),
            },
            "TAGMSG" if !p.is_empty() => Self::Tagmsg {
                target: p[0].clone(),
            },
            "MODE" if !p.is_empty() => Self::Mode {
                target: p[0].clone(),
                modes: p[1..].to_vec(),
            },
            "WHO" => Self::Who(p.clone()),
            "WHOIS" => Self::Whois(p.clone()),
            "AWAY" => Self::Away(p.first().cloned().filter(|s| !s.is_empty())),
            "ACCOUNT" if !p.is_empty() => Self::Account(p[0].clone()),
            "CHGHOST" if p.len() >= 2 => Self::Chghost {
                user: p[0].clone(),
                host: p[1].clone(),
            },
            "SETNAME" if !p.is_empty() => Self::Setname(p[0].clone()),
            "BATCH" if !p.is_empty() => Self::Batch {
                reference: p[0].clone(),
                batch_type: p.get(1).cloned(),
                params: if p.len() > 2 {
                    p[2..].to_vec()
                } else {
                    Vec::new()
                },
            },
            "CHATHISTORY" => Self::Chathistory(p.clone()),
            "MARKREAD" if !p.is_empty() => Self::Markread {
                target: p[0].clone(),
                timestamp: p.get(1).cloned(),
            },
            kind @ ("FAIL" | "WARN" | "NOTE") if p.len() >= 3 => {
                let kind = match kind {
                    "FAIL" => StandardReplyKind::Fail,
                    "WARN" => StandardReplyKind::Warn,
                    _ => StandardReplyKind::Note,
                };
                let description = p.last().cloned().unwrap_or_default();
                let context = if p.len() > 3 {
                    p[2..p.len() - 1].to_vec()
                } else {
                    Vec::new()
                };
                Self::StandardReply {
                    kind,
                    command: p[0].clone(),
                    code: p[1].clone(),
                    context,
                    description,
                }
            }
            _ => Self::Raw(msg.command.clone(), p.clone()),
        }
    }

    /// Converts this typed [`Command`] into a wire [`Message`].
    #[must_use]
    pub fn into_message(self) -> Message {
        match self {
            Self::Cap {
                target,
                subcommand,
                params,
            } => {
                let mut all = Vec::new();
                if let Some(t) = target {
                    all.push(t);
                }
                all.push(subcommand);
                all.extend(params);
                Message::new("CAP", all)
            }
            Self::Authenticate(data) => Message::new("AUTHENTICATE", vec![data]),
            Self::Pass(pw) => Message::new("PASS", vec![pw]),
            Self::Nick(nick) => Message::new("NICK", vec![nick]),
            Self::User { username, realname } => {
                Message::new("USER", vec![username, "0".into(), "*".into(), realname])
            }
            Self::Ping(token) => Message::new("PING", vec![token]),
            Self::Pong(token) => Message::new("PONG", vec![token]),
            Self::Quit(reason) => {
                let params = reason.into_iter().collect();
                Message::new("QUIT", params)
            }
            Self::Join { channels, keys } => {
                let mut params = vec![channels];
                if let Some(k) = keys {
                    params.push(k);
                }
                Message::new("JOIN", params)
            }
            Self::Part { channel, reason } => {
                let mut params = vec![channel];
                if let Some(r) = reason {
                    params.push(r);
                }
                Message::new("PART", params)
            }
            Self::Topic { channel, topic } => {
                let mut params = vec![channel];
                if let Some(t) = topic {
                    params.push(t);
                }
                Message::new("TOPIC", params)
            }
            Self::Names(params) => Message::new("NAMES", params),
            Self::List(params) => Message::new("LIST", params),
            Self::Invite { nick, channel } => Message::new("INVITE", vec![nick, channel]),
            Self::Kick {
                channel,
                nick,
                reason,
            } => {
                let mut params = vec![channel, nick];
                if let Some(r) = reason {
                    params.push(r);
                }
                Message::new("KICK", params)
            }
            Self::Privmsg { target, text } => Message::new("PRIVMSG", vec![target, text]),
            Self::Notice { target, text } => Message::new("NOTICE", vec![target, text]),
            Self::Tagmsg { target } => Message::new("TAGMSG", vec![target]),
            Self::Mode { target, modes } => {
                let mut params = vec![target];
                params.extend(modes);
                Message::new("MODE", params)
            }
            Self::Who(params) => Message::new("WHO", params),
            Self::Whois(params) => Message::new("WHOIS", params),
            Self::Away(msg) => Message::new("AWAY", msg.into_iter().collect()),
            Self::Account(acct) => Message::new("ACCOUNT", vec![acct]),
            Self::Chghost { user, host } => Message::new("CHGHOST", vec![user, host]),
            Self::Setname(realname) => Message::new("SETNAME", vec![realname]),
            Self::Batch {
                reference,
                batch_type,
                params,
            } => {
                let mut all = vec![reference];
                if let Some(bt) = batch_type {
                    all.push(bt);
                }
                all.extend(params);
                Message::new("BATCH", all)
            }
            Self::Chathistory(params) => Message::new("CHATHISTORY", params),
            Self::Markread { target, timestamp } => {
                let mut params = vec![target];
                if let Some(ts) = timestamp {
                    params.push(ts);
                }
                Message::new("MARKREAD", params)
            }
            Self::StandardReply {
                kind,
                command,
                code,
                context,
                description,
            } => {
                let mut params = vec![command, code];
                params.extend(context);
                params.push(description);
                Message::new(kind.as_str(), params)
            }
            Self::Numeric(code, params) => Message::new(format!("{code:03}"), params),
            Self::Raw(cmd, params) => Message::new(cmd, params),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_standard_reply_and_privmsg() {
        let cmd = Command::StandardReply {
            kind: StandardReplyKind::Fail,
            command: "CHATHISTORY".into(),
            code: "INVALID_TARGET".into(),
            context: vec!["#missing".into()],
            description: "No such channel".into(),
        };
        let msg = cmd.clone().into_message();
        assert_eq!(
            msg.to_wire(),
            "FAIL CHATHISTORY INVALID_TARGET #missing :No such channel\r\n"
        );
        assert_eq!(Command::from_message(&msg), cmd);
    }

    #[test]
    fn round_trip_numeric_and_cap() {
        let msg = Message::parse_str(":irc.example 001 alice :Welcome\r\n").unwrap();
        assert_eq!(
            Command::from_message(&msg),
            Command::Numeric(1, vec!["alice".into(), "Welcome".into()])
        );

        let cap = Command::Cap {
            target: None,
            subcommand: "LS".into(),
            params: vec!["302".into()],
        };
        let wire = cap.clone().into_message();
        assert_eq!(wire.to_wire(), "CAP LS 302\r\n");
        assert_eq!(Command::from_message(&wire), cap);
    }
}
