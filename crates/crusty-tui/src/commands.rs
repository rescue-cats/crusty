use std::collections::BTreeMap;

use crusty_ipc::{
    methods, ChannelJoinParams, ChannelModeParams, ChannelPartParams, ChannelTopicParams,
    HistorySearchParams, IgnoreAddParams, IgnoreRemoveParams, MessageActionParams,
    MessageNoticeParams, MessageRawParams, MessageSendParams, NetworkConnectParams,
    NetworkDisconnectParams, NetworkMotdParams, NickAwayParams, NickChangeParams, NickWhoisParams,
};
use serde_json::Value;

use crate::error::TuiError;
use crate::state::{AppState, TabCompletionState};

/// Result of parsing a user input line (either a chat message or a `/command`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOutcome {
    /// Send a JSON-RPC request (`method`, `params`) to `crustyd`.
    Rpc { method: String, params: Value },
    /// Open/switch to a local query buffer (e.g. `/query alice [message]`).
    OpenQuery {
        network: String,
        target: String,
        initial_message: Option<String>,
    },
    /// Clear the active buffer's in-memory scrollback (`/clear`).
    ClearBuffer,
    /// Toggle or explicitly set terminal mouse capture (`/mouse [on|off]`).
    ToggleMouse(Option<bool>),
    /// Detach TUI from `crustyd` (`/detach`).
    Detach,
    /// Quit TUI (`/quit`; shuts down ephemeral `crustyd`).
    Quit,
    /// Execute a history search and open the interactive search modal.
    Search(HistorySearchParams),
    /// List active ignore rules for a network (`/ignore`).
    IgnoreList { network: String },
    /// Load older history messages for the active buffer (`/history [count]`).
    LoadHistory(Option<usize>),
    /// Show help for all commands or a single command (`/help [command]`).
    Help(Option<String>),
}

/// Metadata entry for a registered slash command (ADR-0001 extension point).
#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub name: String,
    pub usage: String,
    pub description: String,
}

/// Dynamic slash command registry per `docs/tui.md` & ADR-0001.
#[derive(Debug, Clone)]
pub struct CommandRegistry {
    specs: BTreeMap<String, CommandSpec>,
}

impl CommandRegistry {
    /// Creates the default registry containing all 20 core slash commands from `docs/tui.md`.
    #[must_use]
    pub fn with_defaults() -> Self {
        let mut reg = Self {
            specs: BTreeMap::new(),
        };
        let builtins = [
            ("join", "/join <#channel> [key]", "Join a channel"),
            ("part", "/part [#channel] [reason]", "Leave a channel"),
            (
                "msg",
                "/msg <target> <text>",
                "Send a private or channel message",
            ),
            (
                "query",
                "/query <nick> [message]",
                "Open a direct message buffer",
            ),
            ("me", "/me <action>", "Send a CTCP ACTION message"),
            ("notice", "/notice <target> <text>", "Send a NOTICE message"),
            (
                "nickserv",
                "/nickserv <args>",
                "Send a command to NickServ (alias: /ns)",
            ),
            ("ns", "/ns <args>", "Alias for /nickserv"),
            (
                "chanserv",
                "/chanserv <args>",
                "Send a command to ChanServ (alias: /cs)",
            ),
            ("cs", "/cs <args>", "Alias for /chanserv"),
            (
                "memoserv",
                "/memoserv <args>",
                "Send a command to MemoServ (alias: /ms)",
            ),
            ("ms", "/ms <args>", "Alias for /memoserv"),
            ("nick", "/nick <new_nick>", "Change your nickname"),
            (
                "names",
                "/names [#channel]",
                "Fetch user list for a channel",
            ),
            ("topic", "/topic [new_topic]", "View or set channel topic"),
            ("whois", "/whois <nick>", "Query WHOIS for a nickname"),
            ("away", "/away [message]", "Set or clear away status"),
            (
                "motd",
                "/motd [server]",
                "Request the server Message of the Day",
            ),
            ("mode", "/mode [modes...]", "View or set channel/user modes"),
            (
                "help",
                "/help [command]",
                "List available commands or show usage",
            ),
            (
                "kick",
                "/kick <nick> [reason]",
                "Kick a user from the active channel",
            ),
            ("ban", "/ban <mask>", "Ban a hostmask in the active channel"),
            ("raw", "/raw <irc_line>", "Send a raw IRC line"),
            (
                "connect",
                "/connect [network]",
                "Connect a configured network",
            ),
            (
                "disconnect",
                "/disconnect [network] [reason]",
                "Disconnect a network",
            ),
            (
                "history",
                "/history [count]",
                "Load older message history for the active buffer",
            ),
            (
                "search",
                "/search <query>",
                "Full-text search message history (interactive modal)",
            ),
            (
                "ignore",
                "/ignore [nick|mask]",
                "List ignore rules or ignore a nick/hostmask on the active network",
            ),
            (
                "unignore",
                "/unignore <nick|mask>",
                "Remove an ignore pattern on the active network",
            ),
            ("clear", "/clear", "Clear active buffer scrollback"),
            (
                "mouse",
                "/mouse [on|off]",
                "Toggle terminal mouse capture (disable for native text selection)",
            ),
            (
                "detach",
                "/detach",
                "Detach from crustyd without stopping it",
            ),
            ("quit", "/quit", "Quit crusty"),
        ];
        for (name, usage, description) in builtins {
            reg.register(CommandSpec {
                name: name.into(),
                usage: usage.into(),
                description: description.into(),
            });
        }
        reg
    }

    pub fn register(&mut self, spec: CommandSpec) {
        self.specs.insert(spec.name.to_ascii_lowercase(), spec);
    }

    #[must_use]
    pub fn names(&self) -> Vec<&str> {
        self.specs.keys().map(String::as_str).collect()
    }

    pub fn specs(&self) -> impl Iterator<Item = &CommandSpec> {
        self.specs.values()
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&CommandSpec> {
        self.specs.get(&name.to_ascii_lowercase())
    }

    /// Parses a submitted input line in the context of the current `AppState`.
    pub fn parse_input(&self, line: &str, state: &AppState) -> Result<CommandOutcome, TuiError> {
        if !line.starts_with('/') {
            let (network, target) = require_chat_target(state)?;
            return Ok(CommandOutcome::Rpc {
                method: methods::MESSAGE_SEND.into(),
                params: serde_json::to_value(MessageSendParams {
                    network,
                    target,
                    text: line.to_string(),
                })
                .map_err(|e| TuiError::Command(e.to_string()))?,
            });
        }

        // Allow escaping a literal leading `/` via `//text`
        if let Some(escaped) = line.strip_prefix("//") {
            let (network, target) = require_chat_target(state)?;
            return Ok(CommandOutcome::Rpc {
                method: methods::MESSAGE_SEND.into(),
                params: serde_json::to_value(MessageSendParams {
                    network,
                    target,
                    text: format!("/{escaped}"),
                })
                .map_err(|e| TuiError::Command(e.to_string()))?,
            });
        }

        let without_slash = &line[1..];
        let (cmd_raw, rest) = match without_slash.split_once(char::is_whitespace) {
            Some((c, r)) => (c, r.trim()),
            None => (without_slash, ""),
        };
        let cmd = cmd_raw.to_ascii_lowercase();

        if !self.specs.contains_key(&cmd) {
            return Err(TuiError::Command(format!("unknown command: /{cmd}")));
        }

        match cmd.as_str() {
            "join" => {
                let network = require_network(state)?;
                let mut parts = rest.split_whitespace();
                let channel = parts
                    .next()
                    .ok_or_else(|| TuiError::Command("usage: /join <#channel> [key]".into()))?
                    .to_string();
                let key = parts.next().map(ToString::to_string);
                rpc(
                    methods::CHANNEL_JOIN,
                    ChannelJoinParams {
                        network,
                        channel,
                        key,
                    },
                )
            }
            "part" => {
                let network = require_network(state)?;
                let (channel, reason) = if rest.starts_with('#') || rest.starts_with('&') {
                    match rest.split_once(char::is_whitespace) {
                        Some((ch, r)) => (ch.to_string(), Some(r.trim().to_string())),
                        None => (rest.to_string(), None),
                    }
                } else {
                    let (_, cur_target) = require_chat_target(state)?;
                    let r = if rest.is_empty() {
                        None
                    } else {
                        Some(rest.to_string())
                    };
                    (cur_target, r)
                };
                rpc(
                    methods::CHANNEL_PART,
                    ChannelPartParams {
                        network,
                        channel,
                        reason,
                    },
                )
            }
            "msg" => {
                let network = require_network(state)?;
                let (target, text) = rest
                    .split_once(char::is_whitespace)
                    .ok_or_else(|| TuiError::Command("usage: /msg <target> <text>".into()))?;
                let text = text.trim();
                if text.is_empty() {
                    return Err(TuiError::Command("usage: /msg <target> <text>".into()));
                }
                rpc(
                    methods::MESSAGE_SEND,
                    MessageSendParams {
                        network,
                        target: target.to_string(),
                        text: text.to_string(),
                    },
                )
            }
            "query" => {
                let network = require_network(state)?;
                let (target, initial_message) = match rest.split_once(char::is_whitespace) {
                    Some((t, msg)) => {
                        let trimmed = msg.trim();
                        (
                            t.to_string(),
                            (!trimmed.is_empty()).then(|| trimmed.to_string()),
                        )
                    }
                    None if !rest.is_empty() => (rest.to_string(), None),
                    _ => return Err(TuiError::Command("usage: /query <nick> [message]".into())),
                };
                Ok(CommandOutcome::OpenQuery {
                    network,
                    target,
                    initial_message,
                })
            }
            "me" => {
                let (network, target) = require_chat_target(state)?;
                if rest.is_empty() {
                    return Err(TuiError::Command("usage: /me <action>".into()));
                }
                rpc(
                    methods::MESSAGE_ACTION,
                    MessageActionParams {
                        network,
                        target,
                        text: rest.to_string(),
                    },
                )
            }
            "notice" => {
                let network = require_network(state)?;
                let (target, text) = rest
                    .split_once(char::is_whitespace)
                    .ok_or_else(|| TuiError::Command("usage: /notice <target> <text>".into()))?;
                let text = text.trim();
                if text.is_empty() {
                    return Err(TuiError::Command("usage: /notice <target> <text>".into()));
                }
                rpc(
                    methods::MESSAGE_NOTICE,
                    MessageNoticeParams {
                        network,
                        target: target.to_string(),
                        text: text.to_string(),
                    },
                )
            }
            "nickserv" | "ns" => {
                let network = require_network(state)?;
                if rest.is_empty() {
                    return Err(TuiError::Command("usage: /nickserv <command>".into()));
                }
                rpc(
                    methods::MESSAGE_SEND,
                    MessageSendParams {
                        network,
                        target: "NickServ".into(),
                        text: rest.to_string(),
                    },
                )
            }
            "chanserv" | "cs" => {
                let network = require_network(state)?;
                if rest.is_empty() {
                    return Err(TuiError::Command("usage: /chanserv <command>".into()));
                }
                rpc(
                    methods::MESSAGE_SEND,
                    MessageSendParams {
                        network,
                        target: "ChanServ".into(),
                        text: rest.to_string(),
                    },
                )
            }
            "memoserv" | "ms" => {
                let network = require_network(state)?;
                if rest.is_empty() {
                    return Err(TuiError::Command("usage: /memoserv <command>".into()));
                }
                rpc(
                    methods::MESSAGE_SEND,
                    MessageSendParams {
                        network,
                        target: "MemoServ".into(),
                        text: rest.to_string(),
                    },
                )
            }
            "nick" => {
                let network = require_network(state)?;
                let nick = rest
                    .split_whitespace()
                    .next()
                    .ok_or_else(|| TuiError::Command("usage: /nick <new_nick>".into()))?
                    .to_string();
                rpc(methods::NICK_CHANGE, NickChangeParams { network, nick })
            }
            "names" => {
                let network = require_network(state)?;
                let channel = if let Some(ch) = rest.split_whitespace().next() {
                    ch.to_string()
                } else {
                    require_channel_target(state)?.1
                };
                rpc(
                    methods::MESSAGE_RAW,
                    MessageRawParams {
                        network,
                        line: format!("NAMES {channel}"),
                    },
                )
            }
            "topic" => {
                let (network, channel) = require_channel_target(state)?;
                let topic = if rest.is_empty() {
                    None
                } else {
                    Some(rest.to_string())
                };
                rpc(
                    methods::CHANNEL_TOPIC,
                    ChannelTopicParams {
                        network,
                        channel,
                        topic,
                    },
                )
            }
            "whois" => {
                let network = require_network(state)?;
                let nick = rest
                    .split_whitespace()
                    .next()
                    .ok_or_else(|| TuiError::Command("usage: /whois <nick>".into()))?
                    .to_string();
                rpc(methods::NICK_WHOIS, NickWhoisParams { network, nick })
            }
            "away" => {
                let network = require_network(state)?;
                let message = if rest.is_empty() {
                    None
                } else {
                    Some(rest.to_string())
                };
                rpc(methods::NICK_AWAY, NickAwayParams { network, message })
            }
            "motd" => {
                let network = require_network(state)?;
                let target = rest.split_whitespace().next().map(ToString::to_string);
                rpc(methods::NETWORK_MOTD, NetworkMotdParams { network, target })
            }
            "mode" => {
                let modes: Vec<String> = rest.split_whitespace().map(ToString::to_string).collect();
                let id = state
                    .active_buffer
                    .as_ref()
                    .ok_or_else(|| TuiError::Command("no active buffer".into()))?;
                if id.is_server() {
                    if modes.is_empty() {
                        return Err(TuiError::Command("usage: /mode <modes...>".into()));
                    }
                    let nick = state
                        .networks
                        .get(&id.network)
                        .map(|n| n.nick.clone())
                        .filter(|n| !n.is_empty())
                        .ok_or_else(|| TuiError::Command("not connected to a network".into()))?;
                    rpc(
                        methods::CHANNEL_MODE,
                        ChannelModeParams {
                            network: id.network.clone(),
                            channel: nick,
                            modes,
                        },
                    )
                } else {
                    let (network, channel) = require_chat_target(state)?;
                    rpc(
                        methods::CHANNEL_MODE,
                        ChannelModeParams {
                            network,
                            channel,
                            modes,
                        },
                    )
                }
            }
            "kick" => {
                let (network, channel) = require_channel_target(state)?;
                let (nick, reason) = match rest.split_once(char::is_whitespace) {
                    Some((n, r)) => (n, Some(r.trim())),
                    None if !rest.is_empty() => (rest, None),
                    _ => return Err(TuiError::Command("usage: /kick <nick> [reason]".into())),
                };
                let line = match reason {
                    Some(r) if !r.is_empty() => format!("KICK {channel} {nick} :{r}"),
                    _ => format!("KICK {channel} {nick}"),
                };
                rpc(methods::MESSAGE_RAW, MessageRawParams { network, line })
            }
            "ban" => {
                let (network, channel) = require_channel_target(state)?;
                let mask = rest
                    .split_whitespace()
                    .next()
                    .ok_or_else(|| TuiError::Command("usage: /ban <mask>".into()))?;
                rpc(
                    methods::CHANNEL_MODE,
                    ChannelModeParams {
                        network,
                        channel,
                        modes: vec!["+b".into(), mask.to_string()],
                    },
                )
            }
            "raw" => {
                let network = require_network(state)?;
                if rest.is_empty() {
                    return Err(TuiError::Command("usage: /raw <irc_line>".into()));
                }
                rpc(
                    methods::MESSAGE_RAW,
                    MessageRawParams {
                        network,
                        line: rest.to_string(),
                    },
                )
            }
            "connect" => {
                let network = if rest.is_empty() {
                    require_network(state)?
                } else {
                    rest.split_whitespace().next().unwrap_or("").to_string()
                };
                rpc(methods::NETWORK_CONNECT, NetworkConnectParams { network })
            }
            "disconnect" => {
                let (network, reason) = if rest.is_empty() {
                    (require_network(state)?, None)
                } else {
                    let (first, tail) = match rest.split_once(char::is_whitespace) {
                        Some((n, r)) => (n, Some(r.trim().to_string())),
                        None => (rest, None),
                    };
                    if state.networks.contains_key(first) {
                        (first.to_string(), tail.filter(|r| !r.is_empty()))
                    } else {
                        (require_network(state)?, Some(rest.to_string()))
                    }
                };
                rpc(
                    methods::NETWORK_DISCONNECT,
                    NetworkDisconnectParams { network, reason },
                )
            }
            "history" => {
                let count = if rest.is_empty() {
                    None
                } else {
                    let token = rest.split_whitespace().next().unwrap_or("");
                    let n: usize = token.parse().map_err(|_| {
                        TuiError::Command("usage: /history [count] (1..=1000)".into())
                    })?;
                    if n == 0 || n > 1000 {
                        return Err(TuiError::Command(
                            "usage: /history [count] (1..=1000)".into(),
                        ));
                    }
                    Some(n)
                };
                Ok(CommandOutcome::LoadHistory(count))
            }
            "search" => {
                if rest.is_empty() {
                    return Err(TuiError::Command("usage: /search <query>".into()));
                }
                let active = state.active_buffer.as_ref();
                Ok(CommandOutcome::Search(HistorySearchParams {
                    query: rest.to_string(),
                    network: active.map(|id| id.network.clone()),
                    target: active
                        .filter(|id| !id.is_server())
                        .map(|id| id.target.clone()),
                    sender_nick: None,
                    limit: 20,
                }))
            }
            "help" => {
                let topic = rest
                    .split_whitespace()
                    .next()
                    .map(|s| s.trim_start_matches('/').to_string())
                    .filter(|s| !s.is_empty());
                Ok(CommandOutcome::Help(topic))
            }
            "clear" => Ok(CommandOutcome::ClearBuffer),
            "ignore" => {
                let network = require_network(state)?;
                let pattern = rest.split_whitespace().next().unwrap_or("").trim();
                if pattern.is_empty() {
                    Ok(CommandOutcome::IgnoreList { network })
                } else {
                    rpc(
                        methods::IGNORE_ADD,
                        IgnoreAddParams {
                            network,
                            pattern: pattern.to_string(),
                        },
                    )
                }
            }
            "unignore" => {
                let network = require_network(state)?;
                let pattern = rest.split_whitespace().next().unwrap_or("").trim();
                if pattern.is_empty() {
                    return Err(TuiError::Command("usage: /unignore <nick|mask>".into()));
                }
                rpc(
                    methods::IGNORE_REMOVE,
                    IgnoreRemoveParams {
                        network,
                        pattern: pattern.to_string(),
                    },
                )
            }
            "mouse" => {
                let arg = rest.split_whitespace().next().map(str::to_ascii_lowercase);
                match arg.as_deref() {
                    None => Ok(CommandOutcome::ToggleMouse(None)),
                    Some("on" | "true" | "1") => Ok(CommandOutcome::ToggleMouse(Some(true))),
                    Some("off" | "false" | "0") => Ok(CommandOutcome::ToggleMouse(Some(false))),
                    _ => Err(TuiError::Command("usage: /mouse [on|off]".into())),
                }
            }
            "detach" => Ok(CommandOutcome::Detach),
            "quit" => Ok(CommandOutcome::Quit),
            other => Err(TuiError::Command(format!("unhandled command: /{other}"))),
        }
    }
}

/// Computes all Tab-completion replacement candidates at `cursor` in `text`.
///
/// Returns `(word_start, candidates, suffix_after)`.
#[must_use]
fn completion_candidates(
    text: &str,
    cursor: usize,
    state: &AppState,
    registry: &CommandRegistry,
) -> Option<(usize, Vec<String>, String)> {
    let cursor = cursor.min(text.len());
    let before = &text[..cursor];
    let after = &text[cursor..];
    let word_start = before
        .rfind(char::is_whitespace)
        .and_then(|i| before[i..].chars().next().map(|c| i + c.len_utf8()))
        .unwrap_or(0);
    let prefix = &before[word_start..];
    if prefix.is_empty() {
        return None;
    }

    let candidates: Vec<String> = if word_start == 0 && prefix.starts_with('/') {
        let cmd_prefix = prefix[1..].to_ascii_lowercase();
        registry
            .names()
            .into_iter()
            .filter(|name| name.starts_with(&cmd_prefix))
            .map(|name| format!("/{name} "))
            .collect()
    } else if prefix.starts_with('#') || prefix.starts_with('&') {
        let low = prefix.to_ascii_lowercase();
        let active_net = state.active_buffer.as_ref().map(|b| b.network.as_str());
        state
            .buffers
            .values()
            .filter(|b| active_net.is_none_or(|n| b.id.network == n))
            .filter(|b| b.display_name.to_ascii_lowercase().starts_with(&low))
            .map(|b| format!("{} ", b.display_name))
            .collect()
    } else {
        let low = prefix.to_ascii_lowercase();
        let buf = state.current_buffer()?;
        // Prefer recency-weighted nicks first, then remaining sorted members (deduplicated).
        let mut nicks: Vec<String> = buf
            .recent_nicks
            .iter()
            .filter(|n| n.to_ascii_lowercase().starts_with(&low))
            .cloned()
            .collect();
        for m in &buf.members {
            if m.nick.to_ascii_lowercase().starts_with(&low)
                && !nicks.iter().any(|n| n.eq_ignore_ascii_case(&m.nick))
            {
                nicks.push(m.nick.clone());
            }
        }
        nicks
            .into_iter()
            .map(|nick| {
                if word_start == 0 {
                    format!("{nick}: ")
                } else {
                    format!("{nick} ")
                }
            })
            .collect()
    };

    if candidates.is_empty() {
        return None;
    }
    Some((word_start, candidates, after.to_string()))
}

/// Tab-completes slash commands, joined `#channel` names, or recency-weighted nicks
/// at the current cursor position in `text` (returns the first match).
#[must_use]
pub fn complete_input(
    text: &str,
    cursor: usize,
    state: &AppState,
    registry: &CommandRegistry,
) -> Option<(String, usize)> {
    let (word_start, candidates, after) = completion_candidates(text, cursor, state, registry)?;
    let replacement = &candidates[0];
    let mut new_text = String::with_capacity(word_start + replacement.len() + after.len());
    new_text.push_str(&text[..word_start]);
    new_text.push_str(replacement);
    let new_cursor = new_text.len();
    new_text.push_str(&after);
    Some((new_text, new_cursor))
}

/// Applies Tab completion to `state.input`, cycling forward through all matching candidates on
/// repeated presses (`/` + Tab cycles all commands, `/t` + Tab cycles all `/t*` commands, etc.).
pub fn complete_next(state: &mut AppState, registry: &CommandRegistry) -> bool {
    complete_step(state, registry, true)
}

/// Cycles backward through an active Tab-completion list (`Shift+Tab`), or starts one.
pub fn complete_prev(state: &mut AppState, registry: &CommandRegistry) -> bool {
    complete_step(state, registry, false)
}

fn complete_step(state: &mut AppState, registry: &CommandRegistry, forward: bool) -> bool {
    // Continue an active completion cycle if the user pressed Tab again without editing.
    if let Some(mut comp) = state.input.tab_completion.take() {
        if state.input.text == comp.last_completed_text
            && state.input.cursor == comp.last_completed_cursor
            && !comp.candidates.is_empty()
        {
            let len = comp.candidates.len();
            comp.index = if forward {
                (comp.index + 1) % len
            } else {
                (comp.index + len - 1) % len
            };
            let replacement = &comp.candidates[comp.index];
            let mut new_text = String::with_capacity(
                comp.prefix_start + replacement.len() + comp.suffix_after.len(),
            );
            new_text.push_str(&state.input.text[..comp.prefix_start]);
            new_text.push_str(replacement);
            let new_cursor = new_text.len();
            new_text.push_str(&comp.suffix_after);

            comp.last_completed_text = new_text.clone();
            comp.last_completed_cursor = new_cursor;
            state.input.text = new_text;
            state.input.cursor = new_cursor;
            state.input.tab_completion = Some(comp);
            return true;
        }
    }

    let Some((word_start, candidates, after)) =
        completion_candidates(&state.input.text, state.input.cursor, state, registry)
    else {
        return false;
    };

    let idx = if forward { 0 } else { candidates.len() - 1 };
    let replacement = &candidates[idx];
    let mut new_text = String::with_capacity(word_start + replacement.len() + after.len());
    new_text.push_str(&state.input.text[..word_start]);
    new_text.push_str(replacement);
    let new_cursor = new_text.len();
    new_text.push_str(&after);

    state.input.text = new_text.clone();
    state.input.cursor = new_cursor;
    state.input.tab_completion = Some(TabCompletionState {
        prefix_start: word_start,
        candidates,
        index: idx,
        suffix_after: after,
        last_completed_text: new_text,
        last_completed_cursor: new_cursor,
    });
    true
}

fn rpc<P: serde::Serialize>(method: &str, params: P) -> Result<CommandOutcome, TuiError> {
    Ok(CommandOutcome::Rpc {
        method: method.to_string(),
        params: serde_json::to_value(params).map_err(|e| TuiError::Command(e.to_string()))?,
    })
}

fn require_network(state: &AppState) -> Result<String, TuiError> {
    state
        .active_buffer
        .as_ref()
        .map(|b| b.network.clone())
        .ok_or_else(|| TuiError::Command("no active network".into()))
}

fn require_chat_target(state: &AppState) -> Result<(String, String), TuiError> {
    let id = state
        .active_buffer
        .as_ref()
        .ok_or_else(|| TuiError::Command("no active buffer".into()))?;
    if id.is_server() {
        return Err(TuiError::Command(
            "cannot send messages in the server buffer; join a channel or use /msg".into(),
        ));
    }
    let display = state
        .buffers
        .get(id)
        .map(|b| b.display_name.clone())
        .unwrap_or_else(|| id.target.clone());
    Ok((id.network.clone(), display))
}

fn require_channel_target(state: &AppState) -> Result<(String, String), TuiError> {
    let id = state
        .active_buffer
        .as_ref()
        .ok_or_else(|| TuiError::Command("no active buffer".into()))?;
    let buf = state
        .buffers
        .get(id)
        .ok_or_else(|| TuiError::Command("no active buffer".into()))?;
    if buf.kind != crate::state::BufferKind::Channel {
        return Err(TuiError::Command(
            "this command requires an active channel buffer".into(),
        ));
    }
    Ok((id.network.clone(), buf.display_name.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LayoutConfig;
    use crate::state::BufferId;
    use crusty_ipc::ChannelMemberDto;

    #[test]
    fn parses_core_commands_and_completes_commands_channels_and_nicks() {
        let reg = CommandRegistry::with_defaults();
        let mut state = AppState::new(LayoutConfig::default());
        {
            let buf = state.ensure_buffer("libera", "#rust");
            buf.members.push(ChannelMemberDto {
                nick: "alice".into(),
                prefixes: vec!['@'],
                account: None,
                away: None,
            });
            buf.members.push(ChannelMemberDto {
                nick: "alex".into(),
                prefixes: vec![],
                account: None,
                away: None,
            });
            buf.recent_nicks.push_front("alice".into());
        }
        state.select_buffer(BufferId::new("libera", "#rust"));

        // Plain message -> message.send
        let out = reg.parse_input("hello world", &state).unwrap();
        assert!(
            matches!(out, CommandOutcome::Rpc { ref method, .. } if method == methods::MESSAGE_SEND)
        );

        // /me -> message.action
        let act = reg.parse_input("/me waves", &state).unwrap();
        assert!(
            matches!(act, CommandOutcome::Rpc { ref method, .. } if method == methods::MESSAGE_ACTION)
        );

        // /join -> channel.join
        let join = reg.parse_input("/join #linux secret", &state).unwrap();
        assert!(
            matches!(join, CommandOutcome::Rpc { ref method, .. } if method == methods::CHANNEL_JOIN)
        );

        // /names -> message.raw NAMES <#channel> (explicit or active channel)
        let names_explicit = reg.parse_input("/names #linux", &state).unwrap();
        assert!(matches!(
            names_explicit,
            CommandOutcome::Rpc { ref method, ref params }
                if method == methods::MESSAGE_RAW && params["line"] == "NAMES #linux"
        ));
        let names_current = reg.parse_input("/names", &state).unwrap();
        assert!(matches!(
            names_current,
            CommandOutcome::Rpc { ref method, ref params }
                if method == methods::MESSAGE_RAW && params["line"] == "NAMES #rust"
        ));

        // /quit -> Quit
        assert_eq!(
            reg.parse_input("/quit", &state).unwrap(),
            CommandOutcome::Quit
        );

        // /history [count]
        assert_eq!(
            reg.parse_input("/history", &state).unwrap(),
            CommandOutcome::LoadHistory(None)
        );
        assert_eq!(
            reg.parse_input("/history 100", &state).unwrap(),
            CommandOutcome::LoadHistory(Some(100))
        );
        assert!(reg.parse_input("/history 0", &state).is_err());
        assert!(reg.parse_input("/history nope", &state).is_err());

        // Service aliases: /nickserv (/ns), /chanserv (/cs), /memoserv (/ms)
        for (cmd, expected_target, expected_text) in [
            ("/nickserv INFO catz", "NickServ", "INFO catz"),
            ("/ns IDENTIFY secret", "NickServ", "IDENTIFY secret"),
            ("/chanserv OP #rust", "ChanServ", "OP #rust"),
            ("/cs INFO #rust", "ChanServ", "INFO #rust"),
            ("/memoserv LIST", "MemoServ", "LIST"),
            ("/ms READ 1", "MemoServ", "READ 1"),
        ] {
            let out = reg.parse_input(cmd, &state).unwrap();
            assert!(
                matches!(
                    out,
                    CommandOutcome::Rpc { ref method, ref params }
                        if method == methods::MESSAGE_SEND
                            && params["target"] == expected_target
                            && params["text"] == expected_text
                ),
                "unexpected outcome for {cmd}: {out:?}"
            );
        }
        assert!(reg.parse_input("/nickserv", &state).is_err());
        assert!(reg.parse_input("/cs", &state).is_err());
        assert!(reg.parse_input("/ms", &state).is_err());

        // /motd [server]
        let motd_default = reg.parse_input("/motd", &state).unwrap();
        assert!(matches!(
            motd_default,
            CommandOutcome::Rpc { ref method, ref params }
                if method == methods::NETWORK_MOTD
                    && params["network"] == "libera"
                    && params.get("target").is_none()
        ));
        let motd_server = reg.parse_input("/motd irc.libera.chat", &state).unwrap();
        assert!(matches!(
            motd_server,
            CommandOutcome::Rpc { ref method, ref params }
                if method == methods::NETWORK_MOTD
                    && params["network"] == "libera"
                    && params["target"] == "irc.libera.chat"
        ));

        // Tab complete slash command
        let (txt, _) = complete_input("/jo", 3, &state, &reg).unwrap();
        assert_eq!(txt, "/join ");

        // Tab complete channel
        let (txt, _) = complete_input("/part #ru", 9, &state, &reg).unwrap();
        assert_eq!(txt, "/part #rust ");

        // Tab complete recency-weighted nick at start of line
        let (txt, _) = complete_input("al", 2, &state, &reg).unwrap();
        assert_eq!(txt, "alice: ");

        // Cycling Tab completion: `/` + Tab cycles through all commands
        state.input.text = "/".into();
        state.input.cursor = 1;
        assert!(complete_next(&mut state, &reg));
        let first_cmd = state.input.text.clone();
        assert!(complete_next(&mut state, &reg));
        let second_cmd = state.input.text.clone();
        assert_ne!(first_cmd, second_cmd);

        // Cycling Tab completion: `/n` + Tab cycles all `/n*` commands
        state.input.text = "/n".into();
        state.input.cursor = 2;
        state.input.tab_completion = None;
        assert!(complete_next(&mut state, &reg));
        assert_eq!(state.input.text, "/names ");
        assert!(complete_next(&mut state, &reg));
        assert_eq!(state.input.text, "/nick ");
        assert!(complete_next(&mut state, &reg));
        assert_eq!(state.input.text, "/nickserv ");
        assert!(complete_next(&mut state, &reg));
        assert_eq!(state.input.text, "/notice ");
        assert!(complete_next(&mut state, &reg));
        assert_eq!(state.input.text, "/ns ");
        assert!(complete_next(&mut state, &reg));
        assert_eq!(state.input.text, "/names ");

        // Multi-byte Unicode whitespace (NBSP) must not panic in Tab completion or Ctrl+W
        state.input.text = "hi\u{00A0}al".into();
        state.input.cursor = state.input.text.len();
        state.input.tab_completion = None;
        assert!(complete_next(&mut state, &reg));
        assert_eq!(state.input.text, "hi\u{00A0}alice ");

        state.input.delete_word_back();
        assert_eq!(state.input.text, "hi\u{00A0}");
    }
}
