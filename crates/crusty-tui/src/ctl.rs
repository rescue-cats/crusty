use clap::Subcommand;
use crusty_ipc::{
    methods, ChannelJoinParams, ChannelPartParams, DaemonReloadResult, DaemonStatusResult,
    HistoryFetchParams, HistoryFetchResult, HistorySearchParams, HistorySearchResult,
    MessageRawParams, MessageSendParams, NetworkConnectParams, NetworkDisconnectParams,
    NetworkListResult,
};
use serde_json::{json, Value};

use crate::client::IpcClient;
use crate::error::TuiError;

/// Non-interactive CLI subcommands (`crusty ctl <subcommand>`).
#[derive(Debug, Clone, Subcommand)]
pub enum CtlCommand {
    /// Show daemon status, uptime, and connected network count
    Status,
    /// Hot-reload daemon.toml without dropping unchanged connections
    Reload,
    /// Gracefully shut down crustyd
    Shutdown,
    /// List configured networks and their connection phase
    Networks,
    /// Connect a configured network
    Connect { network: String },
    /// Disconnect a network with an optional QUIT reason
    Disconnect {
        network: String,
        reason: Option<String>,
    },
    /// Join a channel
    Join {
        network: String,
        channel: String,
        key: Option<String>,
    },
    /// Leave a channel
    Part {
        network: String,
        channel: String,
        reason: Option<String>,
    },
    /// Send a PRIVMSG to a channel or nick
    Send {
        network: String,
        target: String,
        text: String,
    },
    /// Fetch recent message history for a buffer
    History {
        network: String,
        target: String,
        #[arg(long, default_value_t = 25)]
        limit: usize,
    },
    /// Full-text search across stored message history
    Search {
        query: String,
        #[arg(long)]
        network: Option<String>,
        #[arg(long)]
        target: Option<String>,
        #[arg(long, default_value_t = 25)]
        limit: usize,
    },
    /// Send a raw IRC protocol line
    Raw { network: String, line: String },
}

/// Executes a `crusty ctl` command against `client` and formats the output as
/// JSON (`as_json = true`) or concise human-readable text.
pub async fn run_ctl(
    client: &IpcClient,
    cmd: CtlCommand,
    as_json: bool,
) -> Result<String, TuiError> {
    let (raw_val, human) = match cmd {
        CtlCommand::Status => {
            let res: DaemonStatusResult = client.call(methods::DAEMON_STATUS, &json!({})).await?;
            let text = format!(
                "crustyd v{} (ipc={}) uptime={}s networks={} sessions={} bouncer={}",
                res.version,
                res.protocol_version,
                res.uptime_secs,
                res.connected_networks,
                res.active_ipc_sessions,
                res.bouncer_enabled,
            );
            (serde_json::to_value(res).unwrap_or(Value::Null), text)
        }
        CtlCommand::Reload => {
            let res: DaemonReloadResult = client.call(methods::DAEMON_RELOAD, &json!({})).await?;
            let text = format!("reloaded={}: {}", res.reloaded, res.message);
            (serde_json::to_value(res).unwrap_or(Value::Null), text)
        }
        CtlCommand::Shutdown => {
            let val = client.call_raw(methods::DAEMON_SHUTDOWN, json!({})).await?;
            (val, "crustyd shutdown initiated".into())
        }
        CtlCommand::Networks => {
            let res: NetworkListResult = client.call(methods::NETWORK_LIST, &json!({})).await?;
            let mut lines = Vec::new();
            for n in &res.networks {
                lines.push(format!(
                    "{}\t{:?}\tnick={}\t{}:{}\tchannels={}",
                    n.name,
                    n.phase,
                    n.nick,
                    n.server,
                    n.port,
                    n.channels.join(","),
                ));
            }
            let text = if lines.is_empty() {
                "(no networks configured)".into()
            } else {
                lines.join("\n")
            };
            (serde_json::to_value(res).unwrap_or(Value::Null), text)
        }
        CtlCommand::Connect { network } => {
            let val = client
                .call_raw(
                    methods::NETWORK_CONNECT,
                    serde_json::to_value(NetworkConnectParams {
                        network: network.clone(),
                    })
                    .unwrap(),
                )
                .await?;
            (val, format!("connecting {network}"))
        }
        CtlCommand::Disconnect { network, reason } => {
            let val = client
                .call_raw(
                    methods::NETWORK_DISCONNECT,
                    serde_json::to_value(NetworkDisconnectParams {
                        network: network.clone(),
                        reason,
                    })
                    .unwrap(),
                )
                .await?;
            (val, format!("disconnected {network}"))
        }
        CtlCommand::Join {
            network,
            channel,
            key,
        } => {
            let val = client
                .call_raw(
                    methods::CHANNEL_JOIN,
                    serde_json::to_value(ChannelJoinParams {
                        network: network.clone(),
                        channel: channel.clone(),
                        key,
                    })
                    .unwrap(),
                )
                .await?;
            (val, format!("joined {channel} on {network}"))
        }
        CtlCommand::Part {
            network,
            channel,
            reason,
        } => {
            let val = client
                .call_raw(
                    methods::CHANNEL_PART,
                    serde_json::to_value(ChannelPartParams {
                        network: network.clone(),
                        channel: channel.clone(),
                        reason,
                    })
                    .unwrap(),
                )
                .await?;
            (val, format!("parted {channel} on {network}"))
        }
        CtlCommand::Send {
            network,
            target,
            text,
        } => {
            let val = client
                .call_raw(
                    methods::MESSAGE_SEND,
                    serde_json::to_value(MessageSendParams {
                        network: network.clone(),
                        target: target.clone(),
                        text,
                    })
                    .unwrap(),
                )
                .await?;
            (val, format!("sent to {network}/{target}"))
        }
        CtlCommand::History {
            network,
            target,
            limit,
        } => {
            let res: HistoryFetchResult = client
                .call(
                    methods::HISTORY_FETCH,
                    &HistoryFetchParams {
                        network,
                        target,
                        before_id: None,
                        after_id: None,
                        before_ts_ms: None,
                        after_ts_ms: None,
                        limit,
                    },
                )
                .await?;
            let text = res
                .messages
                .iter()
                .map(|m| {
                    format!(
                        "[{}] <{}> {}",
                        m.id,
                        m.sender_nick.as_deref().unwrap_or("*"),
                        m.body
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            (serde_json::to_value(res).unwrap_or(Value::Null), text)
        }
        CtlCommand::Search {
            query,
            network,
            target,
            limit,
        } => {
            let res: HistorySearchResult = client
                .call(
                    methods::HISTORY_SEARCH,
                    &HistorySearchParams {
                        query,
                        network,
                        target,
                        sender_nick: None,
                        limit,
                    },
                )
                .await?;
            let text = res
                .messages
                .iter()
                .map(|m| {
                    format!(
                        "{}/{} <{}> {}",
                        m.network,
                        m.target,
                        m.sender_nick.as_deref().unwrap_or("*"),
                        m.body
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            (serde_json::to_value(res).unwrap_or(Value::Null), text)
        }
        CtlCommand::Raw { network, line } => {
            let val = client
                .call_raw(
                    methods::MESSAGE_RAW,
                    serde_json::to_value(MessageRawParams {
                        network: network.clone(),
                        line,
                    })
                    .unwrap(),
                )
                .await?;
            (val, format!("sent raw line to {network}"))
        }
    };

    if as_json {
        serde_json::to_string_pretty(&raw_val)
            .map_err(|e| TuiError::Ipc(crusty_ipc::IpcError::Json(e)))
    } else {
        Ok(human)
    }
}
