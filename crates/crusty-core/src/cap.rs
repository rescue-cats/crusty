use std::collections::{BTreeMap, BTreeSet};

use crate::wire::Message;

/// Default IRCv3 capabilities requested by `crusty-core` (aligned with `docs/protocol-irc.md`).
pub const DEFAULT_CAPABILITIES: &[&str] = &[
    // Session & Auth
    "sasl",
    "cap-notify",
    "account-notify",
    "account-tag",
    "extended-join",
    "away-notify",
    "setname",
    "multi-prefix",
    // Messaging & Sync
    "message-tags",
    "server-time",
    "echo-message",
    "msgid",
    "batch",
    "labeled-response",
    "standard-replies",
    // History & Read State
    "draft/chathistory",
    "chathistory",
    "draft/event-playback",
    "draft/read-marker",
    // Optional / Nice-to-have
    "invite-notify",
    "chghost",
    "userhost-in-names",
    "utf8only",
    "bot",
];

/// Outcome of processing an inbound `CAP` message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapAction {
    /// No further action yet (e.g., waiting for more `CAP LS *` lines or `CAP ACK`s).
    Wait,
    /// Send these outbound `CAP` commands (e.g., `CAP REQ ...`).
    Send(Vec<Message>),
    /// Initial negotiation finished (`CAP ACK`/`NAK` settled).
    /// If `sasl_available` is `true`, caller should run SASL before sending `CAP END`.
    NegotiationReady { sasl_available: bool },
    /// Live `cap-notify` update (`CAP NEW` / `CAP DEL`) after registration.
    Updated {
        added: Vec<String>,
        removed: Vec<String>,
        outbound: Vec<Message>,
    },
}

/// Pure state machine for IRCv3 `CAP LS 302` negotiation and `cap-notify`.
#[derive(Debug, Clone)]
pub struct CapNegotiator {
    desired: BTreeSet<String>,
    available: BTreeMap<String, Option<String>>,
    active: BTreeMap<String, Option<String>>,
    pending_reqs: usize,
    ls_complete: bool,
    negotiation_finished: bool,
    wants_sasl: bool,
}

impl CapNegotiator {
    #[must_use]
    pub fn new(desired: impl IntoIterator<Item = String>, wants_sasl: bool) -> Self {
        Self {
            desired: desired.into_iter().collect(),
            available: BTreeMap::new(),
            active: BTreeMap::new(),
            pending_reqs: 0,
            ls_complete: false,
            negotiation_finished: false,
            wants_sasl,
        }
    }

    #[must_use]
    pub fn default_caps(wants_sasl: bool) -> Self {
        Self::new(
            DEFAULT_CAPABILITIES.iter().map(|s| (*s).to_string()),
            wants_sasl,
        )
    }

    /// Returns the initial `CAP LS 302` command.
    #[must_use]
    pub fn start_message(&self) -> Message {
        Message::new("CAP", vec!["LS".into(), "302".into()])
    }

    /// Returns `CAP END`.
    #[must_use]
    pub fn end_message(&self) -> Message {
        Message::new("CAP", vec!["END".into()])
    }

    /// All capabilities currently advertised by the server (name -> optional value).
    #[must_use]
    pub fn available(&self) -> &BTreeMap<String, Option<String>> {
        &self.available
    }

    /// All capabilities currently acknowledged/active on this connection.
    #[must_use]
    pub fn active(&self) -> &BTreeMap<String, Option<String>> {
        &self.active
    }

    /// Returns the server's advertised SASL mechanisms (from `sasl=PLAIN,EXTERNAL,...`), if any.
    #[must_use]
    pub fn sasl_mechanisms(&self) -> Option<Vec<String>> {
        let val = self
            .active
            .get("sasl")
            .or_else(|| self.available.get("sasl"))?
            .as_deref()?;
        Some(
            val.split(',')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_uppercase())
                .collect(),
        )
    }

    /// Processes a server `CAP <target> <subcommand> [params...]` message.
    pub fn handle_cap(&mut self, subcommand: &str, params: &[String]) -> CapAction {
        match subcommand {
            "LS" => self.handle_ls(params),
            "ACK" => self.handle_ack(params),
            "NAK" => self.handle_nak(params),
            "NEW" => self.handle_new(params),
            "DEL" => self.handle_del(params),
            _ => CapAction::Wait,
        }
    }

    fn handle_ls(&mut self, params: &[String]) -> CapAction {
        let (is_multiline, list_str) = match params {
            [star, list, ..] if star == "*" => (true, list.as_str()),
            [list, ..] => (false, list.as_str()),
            [] => (false, ""),
        };

        for (name, val) in parse_cap_list(list_str) {
            self.available.insert(name, val);
        }

        if is_multiline {
            return CapAction::Wait;
        }

        self.ls_complete = true;
        let to_request: Vec<String> = self
            .available
            .keys()
            .filter(|cap| {
                if cap.as_str() == "sasl" && !self.wants_sasl {
                    return false;
                }
                self.desired.contains(*cap)
            })
            .cloned()
            .collect();

        if to_request.is_empty() {
            self.negotiation_finished = true;
            return CapAction::NegotiationReady {
                sasl_available: false,
            };
        }

        let chunks = chunk_cap_req(&to_request, 400);
        self.pending_reqs = chunks.len();
        CapAction::Send(chunks)
    }

    fn handle_ack(&mut self, params: &[String]) -> CapAction {
        let list_str = params.last().map(String::as_str).unwrap_or("");
        let mut added = Vec::new();
        for (name, _) in parse_cap_list(list_str) {
            if let Some(removed_name) = name.strip_prefix('-') {
                self.active.remove(removed_name);
            } else {
                let val = self.available.get(&name).cloned().flatten();
                self.active.insert(name.clone(), val);
                added.push(name);
            }
        }

        if !self.negotiation_finished {
            self.pending_reqs = self.pending_reqs.saturating_sub(1);
            if self.pending_reqs == 0 {
                self.negotiation_finished = true;
                return CapAction::NegotiationReady {
                    sasl_available: self.wants_sasl && self.active.contains_key("sasl"),
                };
            }
            CapAction::Wait
        } else {
            CapAction::Updated {
                added,
                removed: Vec::new(),
                outbound: Vec::new(),
            }
        }
    }

    fn handle_nak(&mut self, _params: &[String]) -> CapAction {
        if !self.negotiation_finished {
            self.pending_reqs = self.pending_reqs.saturating_sub(1);
            if self.pending_reqs == 0 {
                self.negotiation_finished = true;
                return CapAction::NegotiationReady {
                    sasl_available: self.wants_sasl && self.active.contains_key("sasl"),
                };
            }
        }
        CapAction::Wait
    }

    fn handle_new(&mut self, params: &[String]) -> CapAction {
        let list_str = params.last().map(String::as_str).unwrap_or("");
        let mut to_req = Vec::new();
        for (name, val) in parse_cap_list(list_str) {
            self.available.insert(name.clone(), val);
            if self.desired.contains(&name) && !self.active.contains_key(&name) {
                to_req.push(name);
            }
        }
        let outbound = if to_req.is_empty() {
            Vec::new()
        } else {
            chunk_cap_req(&to_req, 400)
        };
        CapAction::Updated {
            added: Vec::new(),
            removed: Vec::new(),
            outbound,
        }
    }

    fn handle_del(&mut self, params: &[String]) -> CapAction {
        let list_str = params.last().map(String::as_str).unwrap_or("");
        let mut removed = Vec::new();
        for (name, _) in parse_cap_list(list_str) {
            self.available.remove(&name);
            if self.active.remove(&name).is_some() {
                removed.push(name);
            }
        }
        CapAction::Updated {
            added: Vec::new(),
            removed,
            outbound: Vec::new(),
        }
    }
}

fn parse_cap_list(raw: &str) -> Vec<(String, Option<String>)> {
    raw.split_whitespace()
        .filter(|tok| !tok.is_empty())
        .map(|tok| match tok.split_once('=') {
            Some((k, v)) => (k.to_string(), Some(v.to_string())),
            None => (tok.to_string(), None),
        })
        .collect()
}

fn chunk_cap_req(caps: &[String], max_param_bytes: usize) -> Vec<Message> {
    let mut messages = Vec::new();
    let mut current = String::new();

    for cap in caps {
        let needed = if current.is_empty() {
            cap.len()
        } else {
            cap.len() + 1
        };
        if !current.is_empty() && current.len() + needed > max_param_bytes {
            messages.push(Message::new("CAP", vec!["REQ".into(), current]));
            current = String::new();
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(cap);
    }

    if !current.is_empty() {
        messages.push(Message::new("CAP", vec!["REQ".into(), current]));
    }

    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_cap_ls_and_ack() {
        let mut neg = CapNegotiator::default_caps(true);
        assert_eq!(
            neg.handle_cap(
                "LS",
                &["*".into(), "sasl=PLAIN,SCRAM-SHA-256 server-time".into()]
            ),
            CapAction::Wait
        );
        let action = neg.handle_cap("LS", &["echo-message unknown-cap".into()]);
        match action {
            CapAction::Send(msgs) => {
                assert_eq!(msgs.len(), 1);
                assert_eq!(msgs[0].command, "CAP");
                assert_eq!(msgs[0].params[0], "REQ");
                assert!(msgs[0].params[1].contains("sasl"));
                assert!(msgs[0].params[1].contains("server-time"));
                assert!(msgs[0].params[1].contains("echo-message"));
                assert!(!msgs[0].params[1].contains("unknown-cap"));
            }
            other => panic!("expected Send, got {other:?}"),
        }

        let ready = neg.handle_cap("ACK", &["sasl server-time echo-message".into()]);
        assert_eq!(
            ready,
            CapAction::NegotiationReady {
                sasl_available: true
            }
        );
        assert_eq!(
            neg.sasl_mechanisms(),
            Some(vec!["PLAIN".into(), "SCRAM-SHA-256".into()])
        );
    }
}
