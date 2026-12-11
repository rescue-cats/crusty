use std::fmt;
use std::str::FromStr;

use crate::error::ParseError;

/// IRC message source prefix (`:nick!user@host` or `:server.name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prefix {
    User {
        nick: String,
        user: Option<String>,
        host: Option<String>,
    },
    Server(String),
}

impl Prefix {
    /// Returns the nickname if this is a user prefix.
    #[must_use]
    pub fn nick(&self) -> Option<&str> {
        match self {
            Self::User { nick, .. } => Some(nick),
            Self::Server(_) => None,
        }
    }

    /// Returns the server name if this is a server prefix.
    #[must_use]
    pub fn server(&self) -> Option<&str> {
        match self {
            Self::Server(name) => Some(name),
            Self::User { .. } => None,
        }
    }
}

impl FromStr for Prefix {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.strip_prefix(':').unwrap_or(s);
        if s.is_empty() {
            return Err(ParseError::EmptyPrefix);
        }

        if let Some((nick, rest)) = s.split_once('!') {
            let (user, host) = match rest.split_once('@') {
                Some((u, h)) => (Some(u.to_string()), Some(h.to_string())),
                None => (Some(rest.to_string()), None),
            };
            Ok(Self::User {
                nick: nick.to_string(),
                user,
                host,
            })
        } else if let Some((nick, host)) = s.split_once('@') {
            Ok(Self::User {
                nick: nick.to_string(),
                user: None,
                host: Some(host.to_string()),
            })
        } else if s.contains('.') {
            Ok(Self::Server(s.to_string()))
        } else {
            Ok(Self::User {
                nick: s.to_string(),
                user: None,
                host: None,
            })
        }
    }
}

impl fmt::Display for Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Server(name) => write!(f, "{name}"),
            Self::User { nick, user, host } => {
                write!(f, "{nick}")?;
                if let Some(u) = user {
                    write!(f, "!{u}")?;
                }
                if let Some(h) = host {
                    write!(f, "@{h}")?;
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_user_and_server_prefixes() {
        let full: Prefix = "alice!~alice@example.org".parse().unwrap();
        assert_eq!(
            full,
            Prefix::User {
                nick: "alice".into(),
                user: Some("~alice".into()),
                host: Some("example.org".into()),
            }
        );
        assert_eq!(full.to_string(), "alice!~alice@example.org");

        let server: Prefix = "irc.libera.chat".parse().unwrap();
        assert_eq!(server, Prefix::Server("irc.libera.chat".into()));
        assert_eq!(server.to_string(), "irc.libera.chat");

        let nick_host: Prefix = "bob@10.0.0.1".parse().unwrap();
        assert_eq!(
            nick_host,
            Prefix::User {
                nick: "bob".into(),
                user: None,
                host: Some("10.0.0.1".into()),
            }
        );

        let nick_only: Prefix = "charlie".parse().unwrap();
        assert_eq!(
            nick_only,
            Prefix::User {
                nick: "charlie".into(),
                user: None,
                host: None,
            }
        );
    }
}
