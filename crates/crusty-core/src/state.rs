use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use crate::cap::{CapAction, CapNegotiator};
use crate::ctcp::{CtcpConfig, CtcpMessage, CtcpResponder};
use crate::error::{AuthError, CoreError};
use crate::isupport::ServerCapabilities;
use crate::sasl::{SaslConfig, SaslStateMachine, SaslStep};
use crate::wire::{Command, Message, Prefix, StandardReplyKind, Tags};

/// Connection lifecycle phase per `docs/protocol-irc.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionPhase {
    Disconnected,
    Connecting,
    NegotiatingCaps,
    Authenticating,
    Registering,
    Registered,
    Reconnecting,
}

/// Identity & negotiation configuration for [`NetworkState`].
#[derive(Clone)]
pub struct IdentityConfig {
    pub nick: String,
    pub alt_nicks: Vec<String>,
    pub username: String,
    pub realname: String,
    pub server_password: Option<String>,
    pub sasl: Option<SaslConfig>,
    pub requested_caps: Option<Vec<String>>,
    pub ctcp: CtcpConfig,
}

impl std::fmt::Debug for IdentityConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdentityConfig")
            .field("nick", &self.nick)
            .field("alt_nicks", &self.alt_nicks)
            .field("username", &self.username)
            .field("realname", &self.realname)
            .field(
                "server_password",
                &self.server_password.as_ref().map(|_| "<redacted>"),
            )
            .field("sasl", &self.sasl)
            .field("requested_caps", &self.requested_caps)
            .field("ctcp", &self.ctcp)
            .finish()
    }
}

/// Default IRC realname (GECOS) advertised in `USER` / `WHOIS` when not overridden.
#[must_use]
pub fn default_realname() -> String {
    format!(
        "crusty {} - https://github.com/rescue-cats/crusty",
        env!("CARGO_PKG_VERSION")
    )
}

impl IdentityConfig {
    #[must_use]
    pub fn new(nick: impl Into<String>) -> Self {
        let nick = nick.into();
        Self {
            username: nick.clone(),
            realname: default_realname(),
            nick,
            alt_nicks: Vec::new(),
            server_password: None,
            sasl: None,
            requested_caps: None,
            ctcp: CtcpConfig::default(),
        }
    }
}

/// State of a single member inside a joined channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberState {
    pub nick: String,
    pub prefixes: Vec<char>,
    pub account: Option<String>,
    pub away: Option<String>,
    pub realname: Option<String>,
    pub user: Option<String>,
    pub host: Option<String>,
}

/// Canonical in-memory state of a joined channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelState {
    pub name: String,
    pub topic: Option<String>,
    pub topic_set_by: Option<String>,
    pub topic_set_at: Option<u64>,
    pub modes: BTreeSet<char>,
    /// Keyed by case-folded nickname.
    pub members: BTreeMap<String, MemberState>,
}

impl ChannelState {
    #[must_use]
    pub fn new(name: String) -> Self {
        Self {
            name,
            topic: None,
            topic_set_by: None,
            topic_set_at: None,
            modes: BTreeSet::new(),
            members: BTreeMap::new(),
        }
    }
}

/// In-flight IRCv3 `BATCH` accumulator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingBatch {
    pub reference: String,
    pub batch_type: String,
    pub params: Vec<String>,
    pub messages: Vec<Message>,
}

/// Typed events emitted by [`NetworkState`] for downstream consumers (`crusty-daemon`, `crusty-bouncer`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEvent {
    PhaseChanged(ConnectionPhase),
    Registered {
        nick: String,
        server_name: Option<String>,
    },
    NickChanged {
        old_nick: String,
        new_nick: String,
        is_self: bool,
    },
    CapUpdated {
        added: Vec<String>,
        removed: Vec<String>,
    },
    ISupportUpdated,
    ChannelJoined {
        channel: String,
        nick: String,
        sender_mask: Option<String>,
        account: Option<String>,
        is_self: bool,
    },
    ChannelParted {
        channel: String,
        nick: String,
        sender_mask: Option<String>,
        account: Option<String>,
        reason: Option<String>,
        is_self: bool,
    },
    ChannelKicked {
        channel: String,
        nick: String,
        by: Option<String>,
        sender_mask: Option<String>,
        account: Option<String>,
        reason: Option<String>,
        is_self: bool,
    },
    UserQuit {
        nick: String,
        reason: Option<String>,
    },
    TopicChanged {
        channel: String,
        topic: Option<String>,
        set_by: Option<String>,
        set_at: Option<u64>,
    },
    ModeChanged {
        target: String,
        modes: Vec<String>,
    },
    MemberUpdated {
        channel: String,
        nick: String,
    },
    ChannelNamesUpdated {
        channel: String,
        members: Vec<MemberState>,
    },
    Privmsg {
        tags: Tags,
        prefix: Option<Prefix>,
        target: String,
        text: String,
        is_notice: bool,
    },
    CtcpReceived {
        tags: Tags,
        prefix: Option<Prefix>,
        target: String,
        ctcp: CtcpMessage,
        is_reply: bool,
    },
    Tagmsg {
        tags: Tags,
        prefix: Option<Prefix>,
        target: String,
    },
    BatchCompleted(PendingBatch),
    ReadMarkerUpdated {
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
    PongReceived(String),
    RawMessage(Message),
}

/// Pure output of feeding a single inbound [`Message`] to [`NetworkState`].
#[derive(Debug, Default)]
pub struct StateTransition {
    pub events: Vec<CoreEvent>,
    pub outbound: Vec<Message>,
}

/// Pure, I/O-free per-network IRC/IRCv3 state machine.
#[derive(Debug, Clone)]
pub struct NetworkState {
    config: IdentityConfig,
    phase: ConnectionPhase,
    current_nick: String,
    alt_nick_index: usize,
    user_modes: BTreeSet<char>,
    isupport: ServerCapabilities,
    cap: CapNegotiator,
    sasl: Option<SaslStateMachine>,
    ctcp: CtcpResponder,
    /// Keyed by case-folded channel name.
    channels: BTreeMap<String, ChannelState>,
    /// Keyed by `BATCH` reference tag.
    batches: BTreeMap<String, PendingBatch>,
    names_syncing: BTreeSet<String>,
}

impl NetworkState {
    #[must_use]
    pub fn new(config: IdentityConfig) -> Self {
        let wants_sasl = config.sasl.is_some();
        let cap = match &config.requested_caps {
            Some(list) => CapNegotiator::new(list.clone(), wants_sasl),
            None => CapNegotiator::default_caps(wants_sasl),
        };
        let sasl = config.sasl.clone().map(SaslStateMachine::new);
        let ctcp = CtcpResponder::new(config.ctcp.clone());
        let current_nick = config.nick.clone();

        Self {
            config,
            phase: ConnectionPhase::Disconnected,
            current_nick,
            alt_nick_index: 0,
            user_modes: BTreeSet::new(),
            isupport: ServerCapabilities::default(),
            cap,
            sasl,
            ctcp,
            channels: BTreeMap::new(),
            batches: BTreeMap::new(),
            names_syncing: BTreeSet::new(),
        }
    }

    #[must_use]
    pub fn phase(&self) -> ConnectionPhase {
        self.phase
    }

    #[must_use]
    pub fn current_nick(&self) -> &str {
        &self.current_nick
    }

    #[must_use]
    pub fn user_modes(&self) -> &BTreeSet<char> {
        &self.user_modes
    }

    #[must_use]
    pub fn isupport(&self) -> &ServerCapabilities {
        &self.isupport
    }

    #[must_use]
    pub fn active_caps(&self) -> &BTreeMap<String, Option<String>> {
        self.cap.active()
    }

    #[must_use]
    pub fn channels(&self) -> &BTreeMap<String, ChannelState> {
        &self.channels
    }

    #[must_use]
    pub fn channel(&self, name: &str) -> Option<&ChannelState> {
        let key = self.isupport.casemapping.fold(name);
        self.channels.get(&key)
    }

    /// Resets transient session state and produces the initial registration handshake frames.
    pub fn on_connected(&mut self) -> StateTransition {
        let mut tr = StateTransition::default();
        self.channels.clear();
        self.batches.clear();
        self.names_syncing.clear();
        self.user_modes.clear();
        self.alt_nick_index = 0;
        self.current_nick = self.config.nick.clone();

        let wants_sasl = self.config.sasl.is_some();
        self.cap = match &self.config.requested_caps {
            Some(list) => CapNegotiator::new(list.clone(), wants_sasl),
            None => CapNegotiator::default_caps(wants_sasl),
        };
        self.sasl = self.config.sasl.clone().map(SaslStateMachine::new);

        self.set_phase(ConnectionPhase::NegotiatingCaps, &mut tr);

        tr.outbound.push(self.cap.start_message());
        if let Some(ref pass) = self.config.server_password {
            tr.outbound.push(Message::new("PASS", vec![pass.clone()]));
        }
        tr.outbound
            .push(Message::new("NICK", vec![self.current_nick.clone()]));
        tr.outbound.push(Message::new(
            "USER",
            vec![
                self.config.username.clone(),
                "0".into(),
                "*".into(),
                self.config.realname.clone(),
            ],
        ));

        tr
    }

    /// Marks the state machine as disconnected or reconnecting.
    pub fn set_disconnected(&mut self, reconnecting: bool) -> CoreEvent {
        let next = if reconnecting {
            ConnectionPhase::Reconnecting
        } else {
            ConnectionPhase::Disconnected
        };
        self.phase = next;
        CoreEvent::PhaseChanged(next)
    }

    /// Processes an inbound IRC wire message using the provided timestamp for CTCP rate limiting.
    pub fn handle_message(
        &mut self,
        msg: Message,
        now: Instant,
        utc_time_str: &str,
    ) -> Result<StateTransition, CoreError> {
        let mut tr = StateTransition::default();

        // If this message belongs to an active IRCv3 BATCH, accumulate it first.
        if let Some(batch_ref) = msg.tags.get("batch") {
            if let Some(batch) = self.batches.get_mut(batch_ref) {
                batch.messages.push(msg);
                return Ok(tr);
            }
        }

        let cmd = Command::from_message(&msg);
        match cmd {
            Command::Ping(token) => {
                tr.outbound.push(Message::new("PONG", vec![token]));
            }
            Command::Pong(token) => {
                tr.events.push(CoreEvent::PongReceived(token));
            }
            Command::Cap {
                subcommand, params, ..
            } => {
                self.handle_cap(&subcommand, &params, &mut tr)?;
            }
            Command::Authenticate(chunk) => {
                if let Some(ref mut sasl) = self.sasl {
                    match sasl.handle_authenticate(&chunk)? {
                        SaslStep::Send(msgs) => tr.outbound.extend(msgs),
                        SaslStep::Succeeded { .. } => {
                            self.finish_sasl(&mut tr);
                        }
                        SaslStep::Wait => {}
                    }
                }
            }
            Command::Numeric(code, ref params) => {
                self.handle_numeric(code, params, &msg, &mut tr)?;
            }
            Command::Join { channels, .. } => {
                self.handle_join(&msg, &channels, &mut tr);
            }
            Command::Part { channel, reason } => {
                self.handle_part(&msg, &channel, reason, &mut tr);
            }
            Command::Kick {
                channel,
                nick,
                reason,
            } => {
                self.handle_kick(&msg, &channel, &nick, reason, &mut tr);
            }
            Command::Quit(reason) => {
                self.handle_quit(&msg, reason, &mut tr);
            }
            Command::Nick(new_nick) => {
                self.handle_nick(&msg, &new_nick, &mut tr);
            }
            Command::Topic { channel, topic } => {
                let key = self.isupport.casemapping.fold(&channel);
                let set_by = msg.prefix.as_ref().map(ToString::to_string);
                if let Some(ch) = self.channels.get_mut(&key) {
                    ch.topic = topic.clone().filter(|t| !t.is_empty());
                    ch.topic_set_by = set_by.clone();
                }
                tr.events.push(CoreEvent::TopicChanged {
                    channel,
                    topic: topic.filter(|t| !t.is_empty()),
                    set_by,
                    set_at: None,
                });
            }
            Command::Mode { target, modes } => {
                self.handle_mode(&target, &modes, &mut tr);
            }
            Command::Account(account) => {
                if let Some(nick) = msg.prefix.as_ref().and_then(Prefix::nick) {
                    let acct = if account == "*" { None } else { Some(account) };
                    self.update_member_across_channels(nick, &mut tr, |m| {
                        m.account = acct.clone();
                    });
                }
            }
            Command::Away(away_msg) => {
                if let Some(nick) = msg.prefix.as_ref().and_then(Prefix::nick) {
                    self.update_member_across_channels(nick, &mut tr, |m| {
                        m.away = away_msg.clone();
                    });
                }
            }
            Command::Chghost { user, host } => {
                if let Some(nick) = msg.prefix.as_ref().and_then(Prefix::nick) {
                    self.update_member_across_channels(nick, &mut tr, |m| {
                        m.user = Some(user.clone());
                        m.host = Some(host.clone());
                    });
                }
            }
            Command::Setname(realname) => {
                if let Some(nick) = msg.prefix.as_ref().and_then(Prefix::nick) {
                    self.update_member_across_channels(nick, &mut tr, |m| {
                        m.realname = Some(realname.clone());
                    });
                }
            }
            Command::Batch {
                reference,
                batch_type,
                params,
            } => {
                if let Some(ref_id) = reference.strip_prefix('+') {
                    self.batches.insert(
                        ref_id.to_string(),
                        PendingBatch {
                            reference: ref_id.to_string(),
                            batch_type: batch_type.unwrap_or_default(),
                            params,
                            messages: Vec::new(),
                        },
                    );
                } else if let Some(ref_id) = reference.strip_prefix('-') {
                    if let Some(completed) = self.batches.remove(ref_id) {
                        tr.events.push(CoreEvent::BatchCompleted(completed));
                    }
                }
            }
            Command::Privmsg { target, text } => {
                self.handle_privmsg_or_notice(msg, target, text, false, now, utc_time_str, &mut tr);
            }
            Command::Notice { target, text } => {
                self.handle_privmsg_or_notice(msg, target, text, true, now, utc_time_str, &mut tr);
            }
            Command::Tagmsg { target } => {
                tr.events.push(CoreEvent::Tagmsg {
                    tags: msg.tags,
                    prefix: msg.prefix,
                    target,
                });
            }
            Command::Markread { target, timestamp } => {
                tr.events
                    .push(CoreEvent::ReadMarkerUpdated { target, timestamp });
            }
            Command::StandardReply {
                kind,
                command,
                code,
                context,
                description,
            } => {
                tr.events.push(CoreEvent::StandardReply {
                    kind,
                    command,
                    code,
                    context,
                    description,
                });
            }
            _ => {
                tr.events.push(CoreEvent::RawMessage(msg));
            }
        }

        Ok(tr)
    }

    fn set_phase(&mut self, next: ConnectionPhase, tr: &mut StateTransition) {
        if self.phase != next {
            self.phase = next;
            tr.events.push(CoreEvent::PhaseChanged(next));
        }
    }

    fn handle_cap(
        &mut self,
        subcommand: &str,
        params: &[String],
        tr: &mut StateTransition,
    ) -> Result<(), CoreError> {
        match self.cap.handle_cap(subcommand, params) {
            CapAction::Wait => {}
            CapAction::Send(msgs) => tr.outbound.extend(msgs),
            CapAction::NegotiationReady { sasl_available } => {
                let active: Vec<String> = self.cap.active().keys().cloned().collect();
                if !active.is_empty() {
                    tr.events.push(CoreEvent::CapUpdated {
                        added: active,
                        removed: Vec::new(),
                    });
                }
                if sasl_available {
                    if let Some(ref mut sasl) = self.sasl {
                        // Validate advertised mechanisms if the server provided a list.
                        if let Some(mechs) = self.cap.sasl_mechanisms() {
                            let wanted = self.config.sasl.as_ref().unwrap().mechanism_name();
                            if !mechs.iter().any(|m| m == wanted) {
                                return Err(AuthError::UnsupportedMechanism(wanted.into()).into());
                            }
                        }
                        let start_msg = sasl.start();
                        self.set_phase(ConnectionPhase::Authenticating, tr);
                        tr.outbound.push(start_msg);
                        return Ok(());
                    }
                } else if self.sasl.is_some() {
                    return Err(AuthError::SaslFailed {
                        numeric: 0,
                        message: "SASL configured but server does not support or rejected the sasl capability".into(),
                    }
                    .into());
                }
                self.set_phase(ConnectionPhase::Registering, tr);
                tr.outbound.push(self.cap.end_message());
            }
            CapAction::Updated {
                added,
                removed,
                outbound,
            } => {
                tr.outbound.extend(outbound);
                if !added.is_empty() || !removed.is_empty() {
                    tr.events.push(CoreEvent::CapUpdated { added, removed });
                }
            }
        }
        Ok(())
    }

    fn finish_sasl(&mut self, tr: &mut StateTransition) {
        self.set_phase(ConnectionPhase::Registering, tr);
        tr.outbound.push(self.cap.end_message());
    }

    fn handle_numeric(
        &mut self,
        code: u16,
        params: &[String],
        msg: &Message,
        tr: &mut StateTransition,
    ) -> Result<(), CoreError> {
        match code {
            // 001 RPL_WELCOME
            1 => {
                if let Some(nick) = params.first() {
                    self.current_nick = nick.clone();
                }
                self.set_phase(ConnectionPhase::Registered, tr);
                tr.events.push(CoreEvent::Registered {
                    nick: self.current_nick.clone(),
                    server_name: msg
                        .prefix
                        .as_ref()
                        .and_then(Prefix::server)
                        .map(ToString::to_string),
                });
            }
            // 005 RPL_ISUPPORT
            5 => {
                if params.len() >= 3 {
                    let tokens = &params[1..params.len() - 1];
                    self.isupport.apply_tokens(tokens);
                    tr.events.push(CoreEvent::ISupportUpdated);
                }
            }
            // 332 RPL_TOPIC
            332 if params.len() >= 3 => {
                let channel = params[1].clone();
                let topic = Some(params[2].clone());
                let key = self.isupport.casemapping.fold(&channel);
                if let Some(ch) = self.channels.get_mut(&key) {
                    ch.topic = topic.clone();
                }
                tr.events.push(CoreEvent::TopicChanged {
                    channel,
                    topic,
                    set_by: None,
                    set_at: None,
                });
            }
            // 333 RPL_TOPICWHOTIME (metadata only; 332 already emitted TopicChanged)
            333 if params.len() >= 4 => {
                let channel = params[1].clone();
                let set_by = Some(params[2].clone());
                let set_at = params[3].parse::<u64>().ok();
                let key = self.isupport.casemapping.fold(&channel);
                if let Some(ch) = self.channels.get_mut(&key) {
                    ch.topic_set_by = set_by;
                    ch.topic_set_at = set_at;
                }
            }
            // 353 RPL_NAMREPLY: <client> <symbol> <channel> :<names>
            353 if params.len() >= 4 => {
                let channel = &params[2];
                let key = self.isupport.casemapping.fold(channel);
                let ch = self
                    .channels
                    .entry(key.clone())
                    .or_insert_with(|| ChannelState::new(channel.clone()));
                if self.names_syncing.insert(key) {
                    ch.members.clear();
                }
                for raw_entry in params[3].split_whitespace() {
                    let (prefixes, ident) = self.isupport.strip_nick_prefixes(raw_entry);
                    // Support `userhost-in-names` (`nick!user@host`) as well as plain `nick`.
                    let (nick, user, host) = match ident.parse::<Prefix>() {
                        Ok(Prefix::User { nick, user, host }) => (nick, user, host),
                        _ => (ident.to_string(), None, None),
                    };
                    let nick_key = self.isupport.casemapping.fold(&nick);
                    let entry = ch.members.entry(nick_key).or_insert_with(|| MemberState {
                        nick: nick.clone(),
                        prefixes: Vec::new(),
                        account: None,
                        away: None,
                        realname: None,
                        user: None,
                        host: None,
                    });
                    entry.nick = nick;
                    entry.prefixes = prefixes;
                    if user.is_some() {
                        entry.user = user;
                    }
                    if host.is_some() {
                        entry.host = host;
                    }
                }
            }
            // 366 RPL_ENDOFNAMES
            366 if params.len() >= 2 => {
                let key = self.isupport.casemapping.fold(&params[1]);
                self.names_syncing.remove(&key);
                if let Some(ch) = self.channels.get(&key) {
                    tr.events.push(CoreEvent::ChannelNamesUpdated {
                        channel: ch.name.clone(),
                        members: ch.members.values().cloned().collect(),
                    });
                }
            }
            // 433 ERR_NICKNAMEINUSE (auto-fallback during registration)
            433 if self.phase != ConnectionPhase::Registered => {
                let next_nick = if self.alt_nick_index < self.config.alt_nicks.len() {
                    let n = self.config.alt_nicks[self.alt_nick_index].clone();
                    self.alt_nick_index += 1;
                    n
                } else {
                    format!("{}_", self.current_nick)
                };
                self.current_nick = next_nick.clone();
                tr.outbound.push(Message::new("NICK", vec![next_nick]));
            }
            // 464 ERR_PASSWDMISMATCH
            464 => {
                let reason = params
                    .last()
                    .cloned()
                    .unwrap_or_else(|| "Password incorrect".into());
                return Err(AuthError::PasswordMismatch(reason).into());
            }
            // 900..=907 SASL numerics
            900..=907 => {
                if let Some(ref mut sasl) = self.sasl {
                    match sasl.handle_numeric(code, params)? {
                        SaslStep::Send(msgs) => tr.outbound.extend(msgs),
                        SaslStep::Succeeded { .. } => self.finish_sasl(tr),
                        SaslStep::Wait => {}
                    }
                }
            }
            _ => {
                tr.events.push(CoreEvent::RawMessage(msg.clone()));
            }
        }
        Ok(())
    }

    fn handle_join(&mut self, msg: &Message, channel: &str, tr: &mut StateTransition) {
        let Some(prefix) = msg.prefix.as_ref() else {
            return;
        };
        let Some(nick) = prefix.nick() else {
            return;
        };
        let (user, host) = match prefix {
            Prefix::User { user, host, .. } => (user.clone(), host.clone()),
            Prefix::Server(_) => (None, None),
        };
        let is_self = self.isupport.casemapping.eq(nick, &self.current_nick);
        let chan_key = self.isupport.casemapping.fold(channel);
        let nick_key = self.isupport.casemapping.fold(nick);

        // `extended-join`: `JOIN #chan account :realname`
        let account = msg
            .params
            .get(1)
            .filter(|a| *a != "*")
            .cloned()
            .or_else(|| msg.tags.get("account").map(ToString::to_string));
        let realname = msg.params.get(2).cloned();

        let sender_mask = msg.prefix.as_ref().map(ToString::to_string);
        let ch = self
            .channels
            .entry(chan_key)
            .or_insert_with(|| ChannelState::new(channel.to_string()));
        ch.members.insert(
            nick_key,
            MemberState {
                nick: nick.to_string(),
                prefixes: Vec::new(),
                account: account.clone(),
                away: None,
                realname,
                user,
                host,
            },
        );

        tr.events.push(CoreEvent::ChannelJoined {
            channel: channel.to_string(),
            nick: nick.to_string(),
            sender_mask,
            account,
            is_self,
        });
    }

    fn handle_part(
        &mut self,
        msg: &Message,
        channel: &str,
        reason: Option<String>,
        tr: &mut StateTransition,
    ) {
        let Some(nick) = msg.prefix.as_ref().and_then(Prefix::nick) else {
            return;
        };
        let sender_mask = msg.prefix.as_ref().map(ToString::to_string);
        let is_self = self.isupport.casemapping.eq(nick, &self.current_nick);
        let chan_key = self.isupport.casemapping.fold(channel);
        let nick_key = self.isupport.casemapping.fold(nick);
        let known_account = self
            .channels
            .get(&chan_key)
            .and_then(|ch| ch.members.get(&nick_key))
            .and_then(|m| m.account.clone());
        let account = msg
            .tags
            .get("account")
            .map(ToString::to_string)
            .or(known_account);

        if is_self {
            self.channels.remove(&chan_key);
        } else if let Some(ch) = self.channels.get_mut(&chan_key) {
            ch.members.remove(&nick_key);
        }

        tr.events.push(CoreEvent::ChannelParted {
            channel: channel.to_string(),
            nick: nick.to_string(),
            sender_mask,
            account,
            reason,
            is_self,
        });
    }

    fn handle_kick(
        &mut self,
        msg: &Message,
        channel: &str,
        kicked_nick: &str,
        reason: Option<String>,
        tr: &mut StateTransition,
    ) {
        let sender_mask = msg.prefix.as_ref().map(ToString::to_string);
        let account = msg.tags.get("account").map(ToString::to_string);
        let is_self = self
            .isupport
            .casemapping
            .eq(kicked_nick, &self.current_nick);
        let chan_key = self.isupport.casemapping.fold(channel);
        let nick_key = self.isupport.casemapping.fold(kicked_nick);

        if is_self {
            self.channels.remove(&chan_key);
        } else if let Some(ch) = self.channels.get_mut(&chan_key) {
            ch.members.remove(&nick_key);
        }

        tr.events.push(CoreEvent::ChannelKicked {
            channel: channel.to_string(),
            nick: kicked_nick.to_string(),
            by: msg
                .prefix
                .as_ref()
                .and_then(Prefix::nick)
                .map(ToString::to_string),
            sender_mask,
            account,
            reason,
            is_self,
        });
    }

    fn handle_quit(&mut self, msg: &Message, reason: Option<String>, tr: &mut StateTransition) {
        let Some(nick) = msg.prefix.as_ref().and_then(Prefix::nick) else {
            return;
        };
        let nick_key = self.isupport.casemapping.fold(nick);
        for ch in self.channels.values_mut() {
            ch.members.remove(&nick_key);
        }
        tr.events.push(CoreEvent::UserQuit {
            nick: nick.to_string(),
            reason,
        });
    }

    fn handle_nick(&mut self, msg: &Message, new_nick: &str, tr: &mut StateTransition) {
        let Some(old_nick) = msg.prefix.as_ref().and_then(Prefix::nick) else {
            return;
        };
        let is_self = self.isupport.casemapping.eq(old_nick, &self.current_nick);
        if is_self {
            self.current_nick = new_nick.to_string();
        }
        let old_key = self.isupport.casemapping.fold(old_nick);
        let new_key = self.isupport.casemapping.fold(new_nick);
        for ch in self.channels.values_mut() {
            if let Some(mut member) = ch.members.remove(&old_key) {
                member.nick = new_nick.to_string();
                ch.members.insert(new_key.clone(), member);
            }
        }
        tr.events.push(CoreEvent::NickChanged {
            old_nick: old_nick.to_string(),
            new_nick: new_nick.to_string(),
            is_self,
        });
    }

    fn handle_mode(&mut self, target: &str, modes: &[String], tr: &mut StateTransition) {
        if modes.is_empty() {
            return;
        }
        if self.isupport.casemapping.eq(target, &self.current_nick) {
            let mut adding = true;
            for ch in modes[0].chars() {
                match ch {
                    '+' => adding = true,
                    '-' => adding = false,
                    m => {
                        if adding {
                            self.user_modes.insert(m);
                        } else {
                            self.user_modes.remove(&m);
                        }
                    }
                }
            }
        } else if self.isupport.is_channel(target) {
            let chan_key = self.isupport.casemapping.fold(target);
            let mut members_snapshot: Option<(String, Vec<MemberState>)> = None;
            if let Some(ch) = self.channels.get_mut(&chan_key) {
                let mut adding = true;
                let mut arg_idx = 1usize;
                let mut members_changed = false;
                for m in modes[0].chars() {
                    match m {
                        '+' => adding = true,
                        '-' => adding = false,
                        mode_ch => {
                            if let Some(sym) = self.isupport.prefix_symbol_for_mode(mode_ch) {
                                if let Some(nick) = modes.get(arg_idx) {
                                    arg_idx += 1;
                                    let nick_key = self.isupport.casemapping.fold(nick);
                                    if let Some(member) = ch.members.get_mut(&nick_key) {
                                        if adding {
                                            if !member.prefixes.contains(&sym) {
                                                member.prefixes.push(sym);
                                                member
                                                    .prefixes
                                                    .sort_by_key(|p| self.isupport.prefix_rank(*p));
                                                members_changed = true;
                                            }
                                        } else {
                                            let before = member.prefixes.len();
                                            member.prefixes.retain(|p| *p != sym);
                                            if member.prefixes.len() != before {
                                                members_changed = true;
                                            }
                                        }
                                    }
                                }
                            } else if self.isupport.chanmodes.list.contains(mode_ch)
                                || self.isupport.chanmodes.always_param.contains(mode_ch)
                                || (adding && self.isupport.chanmodes.set_param.contains(mode_ch))
                            {
                                arg_idx += 1;
                            } else if adding {
                                ch.modes.insert(mode_ch);
                            } else {
                                ch.modes.remove(&mode_ch);
                            }
                        }
                    }
                }
                if members_changed {
                    members_snapshot =
                        Some((ch.name.clone(), ch.members.values().cloned().collect()));
                }
            }
            if let Some((channel, members)) = members_snapshot {
                tr.events
                    .push(CoreEvent::ChannelNamesUpdated { channel, members });
            }
        }
        tr.events.push(CoreEvent::ModeChanged {
            target: target.to_string(),
            modes: modes.to_vec(),
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_privmsg_or_notice(
        &mut self,
        msg: Message,
        target: String,
        text: String,
        is_notice: bool,
        now: Instant,
        utc_time_str: &str,
        tr: &mut StateTransition,
    ) {
        if let Some(ctcp) = CtcpMessage::parse(&text) {
            if !is_notice {
                if let Some(sender) = msg.prefix.as_ref().and_then(Prefix::nick) {
                    if !self.isupport.casemapping.eq(sender, &self.current_nick) {
                        if let Some(reply) = self.ctcp.build_reply(sender, &ctcp, now, utc_time_str)
                        {
                            tr.outbound.push(reply);
                        }
                    }
                }
            }
            tr.events.push(CoreEvent::CtcpReceived {
                tags: msg.tags,
                prefix: msg.prefix,
                target,
                ctcp,
                is_reply: is_notice,
            });
            return;
        }

        tr.events.push(CoreEvent::Privmsg {
            tags: msg.tags,
            prefix: msg.prefix,
            target,
            text,
            is_notice,
        });
    }

    fn update_member_across_channels(
        &mut self,
        nick: &str,
        tr: &mut StateTransition,
        mut f: impl FnMut(&mut MemberState),
    ) {
        let nick_key = self.isupport.casemapping.fold(nick);
        for ch in self.channels.values_mut() {
            if let Some(member) = ch.members.get_mut(&nick_key) {
                f(member);
                tr.events.push(CoreEvent::MemberUpdated {
                    channel: ch.name.clone(),
                    nick: member.nick.clone(),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_registration_names_batch_and_member_tracking() {
        let mut cfg = IdentityConfig::new("crusty");
        cfg.alt_nicks = vec!["crusty2".into()];
        let mut state = NetworkState::new(cfg);
        let now = Instant::now();

        let init = state.on_connected();
        assert_eq!(state.phase(), ConnectionPhase::NegotiatingCaps);
        assert_eq!(init.outbound[0].to_wire(), "CAP LS 302\r\n");

        // CAP LS -> CAP REQ -> CAP ACK -> CAP END
        let tr = state
            .handle_message(
                Message::parse_str(":srv CAP * LS :multi-prefix extended-join batch\r\n").unwrap(),
                now,
                "2026Z",
            )
            .unwrap();
        assert_eq!(tr.outbound.len(), 1);
        assert_eq!(tr.outbound[0].command, "CAP");

        let tr = state
            .handle_message(
                Message::parse_str(":srv CAP * ACK :multi-prefix extended-join batch\r\n").unwrap(),
                now,
                "2026Z",
            )
            .unwrap();
        assert_eq!(state.phase(), ConnectionPhase::Registering);
        assert_eq!(tr.outbound[0].to_wire(), "CAP END\r\n");

        // 433 alt-nick fallback
        let tr = state
            .handle_message(
                Message::parse_str(":srv 433 * crusty :Nickname is already in use\r\n").unwrap(),
                now,
                "2026Z",
            )
            .unwrap();
        assert_eq!(state.current_nick(), "crusty2");
        assert_eq!(tr.outbound[0].to_wire(), "NICK crusty2\r\n");

        // 001 + 005
        state
            .handle_message(
                Message::parse_str(":srv 001 crusty2 :Welcome\r\n").unwrap(),
                now,
                "2026Z",
            )
            .unwrap();
        assert_eq!(state.phase(), ConnectionPhase::Registered);

        state
            .handle_message(
                Message::parse_str(":srv 005 crusty2 PREFIX=(ov)@+ CHANTYPES=# :are supported\r\n")
                    .unwrap(),
                now,
                "2026Z",
            )
            .unwrap();

        // Extended JOIN + 353 multi-prefix + MODE +o
        state
            .handle_message(
                Message::parse_str(":crusty2!u@h JOIN #rust acct1 :Real Name\r\n").unwrap(),
                now,
                "2026Z",
            )
            .unwrap();
        state
            .handle_message(
                Message::parse_str(":srv 353 crusty2 = #rust :@+alice crusty2\r\n").unwrap(),
                now,
                "2026Z",
            )
            .unwrap();
        let ch = state.channel("#RUST").expect("case-insensitive lookup");
        assert_eq!(ch.members["alice"].prefixes, vec!['@', '+']);

        let tr = state
            .handle_message(
                Message::parse_str(":srv 366 crusty2 #rust :End of /NAMES list.\r\n").unwrap(),
                now,
                "2026Z",
            )
            .unwrap();
        assert!(matches!(
            tr.events.as_slice(),
            [CoreEvent::ChannelNamesUpdated { channel, members }]
                if channel == "#rust" && members.len() == 2
        ));

        // 332 emits TopicChanged once; 333 updates metadata without emitting a duplicate event
        let tr332 = state
            .handle_message(
                Message::parse_str(":srv 332 crusty2 #rust :Rust discussion\r\n").unwrap(),
                now,
                "2026Z",
            )
            .unwrap();
        assert!(matches!(
            tr332.events.as_slice(),
            [CoreEvent::TopicChanged { channel, topic: Some(t), .. }]
                if channel == "#rust" && t == "Rust discussion"
        ));
        let tr333 = state
            .handle_message(
                Message::parse_str(":srv 333 crusty2 #rust alice!u@h 1700000000\r\n").unwrap(),
                now,
                "2026Z",
            )
            .unwrap();
        assert!(tr333.events.is_empty());
        assert_eq!(
            state.channel("#rust").unwrap().topic_set_by.as_deref(),
            Some("alice!u@h")
        );

        // BATCH accumulation
        state
            .handle_message(
                Message::parse_str(":srv BATCH +b1 chathistory #rust\r\n").unwrap(),
                now,
                "2026Z",
            )
            .unwrap();
        state
            .handle_message(
                Message::parse_str("@batch=b1 :alice!a@b PRIVMSG #rust :hi\r\n").unwrap(),
                now,
                "2026Z",
            )
            .unwrap();
        let tr = state
            .handle_message(
                Message::parse_str(":srv BATCH -b1\r\n").unwrap(),
                now,
                "2026Z",
            )
            .unwrap();
        assert!(matches!(
            tr.events.as_slice(),
            [CoreEvent::BatchCompleted(b)] if b.batch_type == "chathistory" && b.messages.len() == 1
        ));
    }
}
