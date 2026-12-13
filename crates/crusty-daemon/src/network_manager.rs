use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use crusty_core::{
    BoxedStream, ConnectionConfig, ConnectionPhase, CoreError, CoreEvent, CtcpMessage, IrcSession,
    Message, Priority, ReconnectBackoff, SessionCommand, StandardReplyKind, TransportConfig,
};
use crusty_ipc::{
    ChannelMemberDto, ChannelSummary, ConnectionPhaseDto, IpcEvent, NetworkAddParams,
    NetworkSummary,
};
use crusty_storage::{MessageKind, NewMessage, TargetKind};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::sync::{mpsc, oneshot, RwLock};
use tokio::task::JoinHandle;

use crate::config::{NetworkConfig, XdgPaths};
use crate::error::DaemonError;
use crate::event_bus::{now_unix_ms, EventBus};
use crate::highlight::HighlightMatcher;
use crate::storage_worker::StorageWorkerHandle;

const SESSION_CMD_CAPACITY: usize = 512;
const CORE_EVENT_CAPACITY: usize = 1024;

/// Pluggable upstream IRC stream connector (real TCP/TLS/SOCKS5 in production,
/// deterministic `tokio::io::duplex` mock IRCd in tests).
#[async_trait]
pub trait StreamConnector: Send + Sync {
    async fn connect(
        &self,
        network: &str,
        config: &TransportConfig,
    ) -> Result<BoxedStream, CoreError>;
}

/// Default production connector delegating to `crusty_core::transport::connect`.
#[derive(Debug, Default)]
pub struct DefaultStreamConnector;

#[async_trait]
impl StreamConnector for DefaultStreamConnector {
    async fn connect(
        &self,
        _network: &str,
        config: &TransportConfig,
    ) -> Result<BoxedStream, CoreError> {
        crusty_core::connect(config)
            .await
            .map_err(CoreError::Transport)
    }
}

#[derive(Debug, Clone)]
struct ChannelSnapshot {
    name: String,
    topic: Option<String>,
    modes: BTreeSet<char>,
    members: BTreeMap<String, ChannelMemberDto>,
}

#[derive(Debug, Clone)]
struct NetworkSnapshot {
    name: String,
    server: String,
    port: u16,
    tls: bool,
    phase: ConnectionPhase,
    nick: String,
    active_caps: BTreeSet<String>,
    channels: BTreeMap<String, ChannelSnapshot>,
}

impl NetworkSnapshot {
    fn new(name: &str, cfg: &NetworkConfig) -> Self {
        Self {
            name: name.to_string(),
            server: cfg.server.clone(),
            port: cfg.port,
            tls: cfg.tls,
            phase: ConnectionPhase::Disconnected,
            nick: cfg.nick.clone(),
            active_caps: BTreeSet::new(),
            channels: BTreeMap::new(),
        }
    }

    fn to_summary(&self) -> NetworkSummary {
        NetworkSummary {
            name: self.name.clone(),
            phase: map_phase(self.phase),
            nick: self.nick.clone(),
            server: self.server.clone(),
            port: self.port,
            tls: self.tls,
            active_caps: self.active_caps.iter().cloned().collect(),
            channels: self.channels.values().map(|c| c.name.clone()).collect(),
        }
    }
}

enum SupervisorControl {
    Send(SessionCommand),
    Disconnect {
        reason: Option<String>,
        done: Option<oneshot::Sender<()>>,
    },
    UpdateHighlights(Vec<String>),
}

struct ManagedNetwork {
    config: NetworkConfig,
    snapshot: Arc<RwLock<NetworkSnapshot>>,
    ctrl_tx: Option<mpsc::Sender<SupervisorControl>>,
    task: Option<JoinHandle<()>>,
}

/// Owns all IRC network supervisor tasks and exposes state/command operations to `IpcServer`.
pub struct NetworkManager {
    networks: RwLock<BTreeMap<String, ManagedNetwork>>,
    event_bus: EventBus,
    storage: StorageWorkerHandle,
    connector: Arc<dyn StreamConnector>,
    xdg: XdgPaths,
    allow_plaintext_secrets: RwLock<bool>,
}

impl NetworkManager {
    #[must_use]
    pub fn new(
        event_bus: EventBus,
        storage: StorageWorkerHandle,
        connector: Arc<dyn StreamConnector>,
        xdg: XdgPaths,
        allow_plaintext_secrets: bool,
    ) -> Self {
        Self {
            networks: RwLock::new(BTreeMap::new()),
            event_bus,
            storage,
            connector,
            xdg,
            allow_plaintext_secrets: RwLock::new(allow_plaintext_secrets),
        }
    }

    /// Loads initial network configurations and starts those with `auto_connect = true`.
    pub async fn start_initial(
        &self,
        configs: BTreeMap<String, NetworkConfig>,
    ) -> Result<(), DaemonError> {
        let mut to_connect = Vec::new();
        {
            let mut guard = self.networks.write().await;
            for (name, cfg) in configs {
                let auto = cfg.auto_connect;
                let snap = Arc::new(RwLock::new(NetworkSnapshot::new(&name, &cfg)));
                guard.insert(
                    name.clone(),
                    ManagedNetwork {
                        config: cfg,
                        snapshot: snap,
                        ctrl_tx: None,
                        task: None,
                    },
                );
                if auto {
                    to_connect.push(name);
                }
            }
        }

        for name in to_connect {
            if let Err(e) = self.connect_network(&name).await {
                tracing::error!(network = %name, error = %e, "failed to start network");
            }
        }
        Ok(())
    }

    /// Reconciles running networks against a reloaded `daemon.toml` without dropping
    /// unchanged IRC connections.
    pub async fn reconcile(
        &self,
        new_configs: BTreeMap<String, NetworkConfig>,
        allow_plaintext_secrets: bool,
    ) -> Result<(), DaemonError> {
        *self.allow_plaintext_secrets.write().await = allow_plaintext_secrets;

        let mut to_disconnect = Vec::new();
        let mut to_connect = Vec::new();
        let mut highlight_updates = Vec::new();

        {
            let mut guard = self.networks.write().await;
            let existing_names: Vec<String> = guard.keys().cloned().collect();
            for name in existing_names {
                if !new_configs.contains_key(&name) {
                    to_disconnect.push(name);
                }
            }

            for (name, new_cfg) in new_configs {
                if let Some(existing) = guard.get_mut(&name) {
                    if existing.config.highlights != new_cfg.highlights {
                        if let Some(ref tx) = existing.ctrl_tx {
                            highlight_updates.push((tx.clone(), new_cfg.highlights.clone()));
                        }
                    }
                    existing.config = new_cfg;
                } else {
                    let auto = new_cfg.auto_connect;
                    let snap = Arc::new(RwLock::new(NetworkSnapshot::new(&name, &new_cfg)));
                    guard.insert(
                        name.clone(),
                        ManagedNetwork {
                            config: new_cfg,
                            snapshot: snap,
                            ctrl_tx: None,
                            task: None,
                        },
                    );
                    if auto {
                        to_connect.push(name);
                    }
                }
            }
        }

        for (tx, pats) in highlight_updates {
            let _ = tx.send(SupervisorControl::UpdateHighlights(pats)).await;
        }

        for name in to_disconnect {
            let _ = self.remove_network(&name).await;
        }

        for name in to_connect {
            if let Err(e) = self.connect_network(&name).await {
                tracing::error!(network = %name, error = %e, "failed to connect newly added network on reload");
            }
        }

        Ok(())
    }

    /// Connects (or reconnects) a configured network.
    pub async fn connect_network(&self, name: &str) -> Result<(), DaemonError> {
        let allow_plaintext = *self.allow_plaintext_secrets.read().await;
        let (cfg, snapshot) = {
            let guard = self.networks.read().await;
            let entry = guard
                .get(name)
                .ok_or_else(|| DaemonError::NetworkNotFound(name.to_string()))?;
            if entry.ctrl_tx.as_ref().is_some_and(|tx| !tx.is_closed()) {
                return Ok(());
            }
            (entry.config.clone(), Arc::clone(&entry.snapshot))
        };

        let conn_cfg = match cfg.to_connection_config(&self.xdg, allow_plaintext).await {
            Ok(c) => c,
            Err(e) => {
                publish_server_notice(
                    &self.event_bus,
                    name,
                    "CONFIG_ERR",
                    format!("Failed to prepare connection: {e}"),
                );
                return Err(e);
            }
        };

        let mut guard = self.networks.write().await;
        let Some(entry) = guard.get_mut(name) else {
            return Err(DaemonError::NetworkNotFound(name.to_string()));
        };
        if entry.ctrl_tx.as_ref().is_some_and(|tx| !tx.is_closed()) {
            return Ok(());
        }

        let (ctrl_tx, ctrl_rx) = mpsc::channel(SESSION_CMD_CAPACITY);
        let net_name = name.to_string();
        let event_bus = self.event_bus.clone();
        let storage = self.storage.clone();
        let connector = Arc::clone(&self.connector);
        let channels = cfg.channels.clone();
        let highlights = cfg.highlights.clone();
        let quit_msg = cfg.quit_message.clone();

        let task = tokio::spawn(run_network_supervisor(
            net_name, conn_cfg, channels, highlights, quit_msg, snapshot, ctrl_rx, event_bus,
            storage, connector,
        ));

        entry.ctrl_tx = Some(ctrl_tx);
        entry.task = Some(task);
        Ok(())
    }

    /// Cleanly disconnects a running network with an optional `QUIT` reason.
    pub async fn disconnect_network(
        &self,
        name: &str,
        reason: Option<String>,
    ) -> Result<(), DaemonError> {
        let (ctrl_tx, task, snapshot) = {
            let mut guard = self.networks.write().await;
            let entry = guard
                .get_mut(name)
                .ok_or_else(|| DaemonError::NetworkNotFound(name.to_string()))?;
            (
                entry.ctrl_tx.take(),
                entry.task.take(),
                Arc::clone(&entry.snapshot),
            )
        };

        if let Some(tx) = ctrl_tx {
            let (done_tx, done_rx) = oneshot::channel();
            let _ = tx
                .send(SupervisorControl::Disconnect {
                    reason,
                    done: Some(done_tx),
                })
                .await;
            let _ = tokio::time::timeout(Duration::from_secs(3), done_rx).await;
        }
        if let Some(mut handle) = task {
            if tokio::time::timeout(Duration::from_secs(1), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                update_phase(
                    name,
                    ConnectionPhase::Disconnected,
                    &snapshot,
                    &self.event_bus,
                )
                .await;
            }
        } else {
            update_phase(
                name,
                ConnectionPhase::Disconnected,
                &snapshot,
                &self.event_bus,
            )
            .await;
        }
        Ok(())
    }

    /// Dynamically adds a network at runtime via `network.add` RPC.
    pub async fn add_network(&self, params: NetworkAddParams) -> Result<(), DaemonError> {
        let cfg = NetworkConfig {
            server: params.host,
            port: params.port,
            tls: params.tls,
            tls_verify: Default::default(),
            tls_pinned_sha256: Vec::new(),
            tls_client_cert: None,
            tls_client_key: None,
            nick: params.nick,
            alt_nicks: Vec::new(),
            username: None,
            realname: None,
            server_password: None,
            sasl_mechanism: None,
            sasl_username: None,
            sasl_password: None,
            auto_connect: false,
            channels: params.auto_join,
            socks5_proxy: None,
            socks5_username: None,
            socks5_password: None,
            highlights: Vec::new(),
            quit_message: None,
        };

        let mut guard = self.networks.write().await;
        if guard.contains_key(&params.name) {
            return Err(DaemonError::Config(format!(
                "network '{}' already exists",
                params.name
            )));
        }
        let snap = Arc::new(RwLock::new(NetworkSnapshot::new(&params.name, &cfg)));
        guard.insert(
            params.name,
            ManagedNetwork {
                config: cfg,
                snapshot: snap,
                ctrl_tx: None,
                task: None,
            },
        );
        Ok(())
    }

    /// Disconnects and removes a network via `network.remove` RPC or reload.
    pub async fn remove_network(&self, name: &str) -> Result<(), DaemonError> {
        let _ = self
            .disconnect_network(name, Some("Network removed".into()))
            .await;
        let mut guard = self.networks.write().await;
        guard
            .remove(name)
            .ok_or_else(|| DaemonError::NetworkNotFound(name.to_string()))?;
        Ok(())
    }

    /// Sends an IRC wire message through a network's priority flood queue.
    pub async fn send_message(
        &self,
        network: &str,
        message: Message,
        priority: Priority,
    ) -> Result<(), DaemonError> {
        let (tx, snapshot) = {
            let guard = self.networks.read().await;
            let entry = guard
                .get(network)
                .ok_or_else(|| DaemonError::NetworkNotFound(network.to_string()))?;
            let tx = entry
                .ctrl_tx
                .clone()
                .ok_or_else(|| DaemonError::NetworkNotConnected(network.to_string()))?;
            (tx, Arc::clone(&entry.snapshot))
        };

        if snapshot.read().await.phase != ConnectionPhase::Registered {
            return Err(DaemonError::NetworkNotConnected(network.to_string()));
        }

        tx.try_send(SupervisorControl::Send(SessionCommand::Send {
            message,
            priority,
        }))
        .map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => DaemonError::RateLimited(network.to_string()),
            mpsc::error::TrySendError::Closed(_) => {
                DaemonError::NetworkNotConnected(network.to_string())
            }
        })
    }

    /// Sends a chat message (`PRIVMSG`, `NOTICE`, or CTCP `ACTION`) and synthesizes a local
    /// echo (stored in SQLite and published on the event bus) when the upstream server has
    /// not negotiated IRCv3 `echo-message`.
    pub async fn send_chat_message(
        &self,
        network: &str,
        target: String,
        kind: MessageKind,
        display_text: String,
    ) -> Result<(), DaemonError> {
        let wire_msg = match kind {
            MessageKind::Notice => {
                Message::new("NOTICE", vec![target.clone(), display_text.clone()])
            }
            MessageKind::Action => Message::new(
                "PRIVMSG",
                vec![
                    target.clone(),
                    CtcpMessage::Action(display_text.clone()).to_wire(),
                ],
            ),
            _ => Message::new("PRIVMSG", vec![target.clone(), display_text.clone()]),
        };

        self.send_message(network, wire_msg, Priority::Interactive)
            .await?;

        let snap_lock = {
            let guard = self.networks.read().await;
            guard.get(network).map(|entry| Arc::clone(&entry.snapshot))
        };
        let Some(snap_lock) = snap_lock else {
            return Ok(());
        };
        let (nick, has_echo) = {
            let snap = snap_lock.read().await;
            (snap.nick.clone(), snap.active_caps.contains("echo-message"))
        };

        // Do not synthesize a local echo when the server supports `echo-message` OR when
        // messaging our own nick (IRC servers always deliver self-PMs back to the sender).
        if !has_echo && !target.eq_ignore_ascii_case(&nick) {
            let target_kind = if target.starts_with('#') || target.starts_with('&') {
                TargetKind::Channel
            } else {
                TargetKind::Query
            };
            let ts_ms = now_unix_ms();
            self.storage.enqueue(NewMessage {
                network: network.to_string(),
                target: target.to_ascii_lowercase(),
                target_display: target.clone(),
                target_kind,
                ts_ms,
                msgid: None,
                kind,
                sender_nick: Some(nick.clone()),
                sender_mask: None,
                account: None,
                body: display_text.clone(),
                tags: BTreeMap::new(),
                is_highlight: false,
            });
            self.event_bus.publish(IpcEvent::MessageReceived {
                network: network.to_string(),
                target,
                sender: Some(nick),
                sender_mask: None,
                account: None,
                kind: kind.as_str().to_string(),
                text: display_text,
                msgid: None,
                server_time: None,
                tags: BTreeMap::new(),
                is_highlight: false,
                is_echo: true,
            });
        }

        Ok(())
    }

    /// Lists all configured networks and their live state snapshots.
    pub async fn list_networks(&self) -> Vec<NetworkSummary> {
        let snaps: Vec<Arc<RwLock<NetworkSnapshot>>> = {
            let guard = self.networks.read().await;
            guard.values().map(|n| Arc::clone(&n.snapshot)).collect()
        };
        let mut out = Vec::with_capacity(snaps.len());
        for snap in snaps {
            out.push(snap.read().await.to_summary());
        }
        out
    }

    /// Counts currently registered/connected networks.
    pub async fn connected_count(&self) -> usize {
        self.list_networks()
            .await
            .into_iter()
            .filter(|n| n.phase == ConnectionPhaseDto::Registered)
            .count()
    }

    /// Lists joined channels (optionally filtered to a single network).
    pub async fn list_channels(
        &self,
        network: Option<&str>,
    ) -> Result<Vec<ChannelSummary>, DaemonError> {
        let snaps: Vec<Arc<RwLock<NetworkSnapshot>>> = {
            let guard = self.networks.read().await;
            if let Some(net) = network {
                let entry = guard
                    .get(net)
                    .ok_or_else(|| DaemonError::NetworkNotFound(net.to_string()))?;
                vec![Arc::clone(&entry.snapshot)]
            } else {
                guard.values().map(|n| Arc::clone(&n.snapshot)).collect()
            }
        };

        let mut out = Vec::new();
        for snap_lock in snaps {
            let snap = snap_lock.read().await;
            for ch in snap.channels.values() {
                let modes = if ch.modes.is_empty() {
                    String::new()
                } else {
                    let mut s = String::from("+");
                    for m in &ch.modes {
                        s.push(*m);
                    }
                    s
                };
                out.push(ChannelSummary {
                    network: snap.name.clone(),
                    name: ch.name.clone(),
                    topic: ch.topic.clone(),
                    member_count: ch.members.len(),
                    modes,
                });
            }
        }
        Ok(out)
    }

    /// Returns the live member list for a joined channel.
    pub async fn channel_names(
        &self,
        network: &str,
        channel: &str,
    ) -> Result<Vec<ChannelMemberDto>, DaemonError> {
        let snap_lock = {
            let guard = self.networks.read().await;
            let entry = guard
                .get(network)
                .ok_or_else(|| DaemonError::NetworkNotFound(network.to_string()))?;
            Arc::clone(&entry.snapshot)
        };
        let snap = snap_lock.read().await;
        let key = channel.to_ascii_lowercase();
        let members = snap
            .channels
            .get(&key)
            .map(|c| c.members.values().cloned().collect())
            .unwrap_or_default();
        Ok(members)
    }

    /// Gracefully sends `QUIT` to all connected networks concurrently with a bounded timeout.
    pub async fn shutdown_all(&self, quit_reason: Option<String>, timeout: Duration) {
        let running: Vec<_> = {
            let mut guard = self.networks.write().await;
            guard
                .iter_mut()
                .map(|(name, entry)| {
                    (
                        name.clone(),
                        entry.ctrl_tx.take(),
                        entry.task.take(),
                        Arc::clone(&entry.snapshot),
                    )
                })
                .collect()
        };

        let mut handles = Vec::with_capacity(running.len());
        for (name, ctrl_tx, task, snapshot) in running {
            if let Some(tx) = ctrl_tx {
                let _ = tx.try_send(SupervisorControl::Disconnect {
                    reason: quit_reason.clone(),
                    done: None,
                });
            }
            if let Some(handle) = task {
                handles.push((name, handle, snapshot));
            }
        }

        let _ = tokio::time::timeout(timeout, async {
            for (_, handle, _) in &mut handles {
                let _ = handle.await;
            }
        })
        .await;

        for (name, handle, snapshot) in handles {
            if !handle.is_finished() {
                handle.abort();
                update_phase(
                    &name,
                    ConnectionPhase::Disconnected,
                    &snapshot,
                    &self.event_bus,
                )
                .await;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_network_supervisor(
    net_name: String,
    conn_cfg: ConnectionConfig,
    auto_join_channels: Vec<String>,
    initial_highlights: Vec<String>,
    default_quit: Option<String>,
    snapshot: Arc<RwLock<NetworkSnapshot>>,
    mut ctrl_rx: mpsc::Receiver<SupervisorControl>,
    event_bus: EventBus,
    storage: StorageWorkerHandle,
    connector: Arc<dyn StreamConnector>,
) {
    let mut backoff = ReconnectBackoff::new(conn_cfg.reconnect);
    let mut matcher = HighlightMatcher::new(&conn_cfg.identity.nick, &initial_highlights);
    let mut tracked_channels: BTreeMap<String, String> = auto_join_channels
        .into_iter()
        .map(|ch| (ch.to_ascii_lowercase(), ch))
        .collect();
    // Preserve any channels previously open before a disconnect/reconnect cycle.
    {
        let snap = snapshot.read().await;
        for (lower, ch) in &snap.channels {
            tracked_channels
                .entry(lower.clone())
                .or_insert_with(|| ch.name.clone());
        }
    }

    loop {
        update_phase(
            &net_name,
            ConnectionPhase::Connecting,
            &snapshot,
            &event_bus,
        )
        .await;

        let connect_res = tokio::select! {
            res = connector.connect(&net_name, &conn_cfg.transport) => Some(res),
            maybe_ctrl = ctrl_rx.recv() => {
                match maybe_ctrl {
                    Some(SupervisorControl::Disconnect { done, .. }) => {
                        update_phase(&net_name, ConnectionPhase::Disconnected, &snapshot, &event_bus).await;
                        if let Some(tx) = done {
                            let _ = tx.send(());
                        }
                        return;
                    }
                    None => {
                        update_phase(&net_name, ConnectionPhase::Disconnected, &snapshot, &event_bus).await;
                        return;
                    }
                    Some(SupervisorControl::UpdateHighlights(pats)) => {
                        matcher.set_patterns(&pats);
                        None
                    }
                    Some(SupervisorControl::Send(_)) => None,
                }
            }
        };

        let Some(connect_res) = connect_res else {
            continue;
        };

        let stream = match connect_res {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(network = %net_name, error = %e, "IRC connection failed");
                publish_server_notice(
                    &event_bus,
                    &net_name,
                    "CONNECT_ERR",
                    format!("Connection failed: {e}"),
                );
                let Some(delay) = backoff.next_delay(Some(&e), std::time::Instant::now()) else {
                    update_phase(
                        &net_name,
                        ConnectionPhase::Disconnected,
                        &snapshot,
                        &event_bus,
                    )
                    .await;
                    return;
                };
                update_phase(
                    &net_name,
                    ConnectionPhase::Reconnecting,
                    &snapshot,
                    &event_bus,
                )
                .await;
                if !wait_backoff(
                    delay,
                    &mut ctrl_rx,
                    &mut matcher,
                    &net_name,
                    &snapshot,
                    &event_bus,
                )
                .await
                {
                    return;
                }
                continue;
            }
        };

        let mut session = IrcSession::from_stream(stream, &conn_cfg);
        let (sess_cmd_tx, sess_cmd_rx) = mpsc::channel(SESSION_CMD_CAPACITY);
        let (core_ev_tx, mut core_ev_rx) = mpsc::channel(CORE_EVENT_CAPACITY);

        let mut session_task = tokio::spawn(async move {
            let res = session.run(sess_cmd_rx, core_ev_tx).await;
            (res, session.state().clone())
        });

        let mut explicit_disconnect = false;
        let mut disconnect_done: Option<oneshot::Sender<()>> = None;

        let session_result: Result<(), CoreError> = loop {
            tokio::select! {
                maybe_ev = core_ev_rx.recv() => {
                    match maybe_ev {
                        Some(ev) => {
                            if matches!(ev, CoreEvent::Registered { .. }) {
                                backoff.on_registered(std::time::Instant::now());
                                for ch in tracked_channels.values() {
                                    let _ = sess_cmd_tx.try_send(SessionCommand::Send {
                                        message: Message::new("JOIN", vec![ch.clone()]),
                                        priority: Priority::Interactive,
                                    });
                                }
                            } else if let CoreEvent::ChannelJoined {
                                ref channel,
                                is_self: true,
                                ..
                            } = ev
                            {
                                tracked_channels
                                    .insert(channel.to_ascii_lowercase(), channel.clone());
                                let _ = sess_cmd_tx.try_send(SessionCommand::Send {
                                    message: Message::new("NAMES", vec![channel.clone()]),
                                    priority: Priority::Interactive,
                                });
                            } else if let CoreEvent::ChannelParted {
                                ref channel,
                                is_self: true,
                                ..
                            }
                            | CoreEvent::ChannelKicked {
                                ref channel,
                                is_self: true,
                                ..
                            } = ev
                            {
                                tracked_channels.remove(&channel.to_ascii_lowercase());
                            }
                            handle_core_event(
                                &net_name,
                                ev,
                                &snapshot,
                                &mut matcher,
                                &event_bus,
                                &storage,
                            )
                            .await;
                        }
                        None => {
                            // Session finished; await its JoinHandle below.
                            match session_task.await {
                                Ok((res, _)) => break res,
                                Err(_) => break Ok(()),
                            }
                        }
                    }
                }
                maybe_ctrl = ctrl_rx.recv() => {
                    match maybe_ctrl {
                        Some(SupervisorControl::Send(cmd)) => {
                            let _ = sess_cmd_tx.send(cmd).await;
                        }
                        Some(SupervisorControl::UpdateHighlights(pats)) => {
                            matcher.set_patterns(&pats);
                        }
                        Some(SupervisorControl::Disconnect { reason, done }) => {
                            explicit_disconnect = true;
                            disconnect_done = done;
                            let quit = reason.or_else(|| default_quit.clone());
                            let _ = sess_cmd_tx.send(SessionCommand::Quit(quit)).await;
                            if tokio::time::timeout(Duration::from_secs(2), &mut session_task)
                                .await
                                .is_err()
                            {
                                session_task.abort();
                            }
                            break Ok(());
                        }
                        None => {
                            explicit_disconnect = true;
                            let _ = sess_cmd_tx.send(SessionCommand::Quit(default_quit.clone())).await;
                            if tokio::time::timeout(Duration::from_secs(2), &mut session_task)
                                .await
                                .is_err()
                            {
                                session_task.abort();
                            }
                            break Ok(());
                        }
                    }
                }
                join_res = &mut session_task => {
                    // Drain any remaining buffered events before leaving session.
                    while let Ok(ev) = core_ev_rx.try_recv() {
                        handle_core_event(
                            &net_name,
                            ev,
                            &snapshot,
                            &mut matcher,
                            &event_bus,
                            &storage,
                        )
                        .await;
                    }
                    match join_res {
                        Ok((res, _)) => break res,
                        Err(_) => break Ok(()),
                    }
                }
            }
        };

        if explicit_disconnect {
            update_phase(
                &net_name,
                ConnectionPhase::Disconnected,
                &snapshot,
                &event_bus,
            )
            .await;
            if let Some(tx) = disconnect_done {
                let _ = tx.send(());
            }
            return;
        }

        match session_result {
            Ok(()) => {
                update_phase(
                    &net_name,
                    ConnectionPhase::Disconnected,
                    &snapshot,
                    &event_bus,
                )
                .await;
                return;
            }
            Err(CoreError::Auth(auth_err)) => {
                tracing::error!(network = %net_name, error = %auth_err, "fatal auth error; stopping reconnect");
                publish_server_notice(
                    &event_bus,
                    &net_name,
                    "AUTH_ERR",
                    format!("Authentication failed: {auth_err}"),
                );
                update_phase(
                    &net_name,
                    ConnectionPhase::Disconnected,
                    &snapshot,
                    &event_bus,
                )
                .await;
                return;
            }
            Err(err) => {
                publish_server_notice(
                    &event_bus,
                    &net_name,
                    "SESSION_ERR",
                    format!("Connection lost: {err}"),
                );
                let Some(delay) = backoff.next_delay(Some(&err), std::time::Instant::now()) else {
                    tracing::error!(network = %net_name, error = %err, "stopping reconnect");
                    update_phase(
                        &net_name,
                        ConnectionPhase::Disconnected,
                        &snapshot,
                        &event_bus,
                    )
                    .await;
                    return;
                };
                tracing::warn!(network = %net_name, error = %err, "IRC session ended; scheduling reconnect");
                update_phase(
                    &net_name,
                    ConnectionPhase::Reconnecting,
                    &snapshot,
                    &event_bus,
                )
                .await;
                if !wait_backoff(
                    delay,
                    &mut ctrl_rx,
                    &mut matcher,
                    &net_name,
                    &snapshot,
                    &event_bus,
                )
                .await
                {
                    return;
                }
            }
        }
    }
}

fn publish_server_notice(event_bus: &EventBus, net_name: &str, code: &str, text: String) {
    event_bus.publish(IpcEvent::ServerReply {
        network: net_name.to_string(),
        target: Some("*server*".into()),
        code: code.to_string(),
        text,
    });
}

/// Sleeps for the full reconnect backoff `delay` while continuing to handle non-fatal
/// control messages (`UpdateHighlights`, `Send`). Returns `false` if disconnected.
async fn wait_backoff(
    delay: Duration,
    ctrl_rx: &mut mpsc::Receiver<SupervisorControl>,
    matcher: &mut HighlightMatcher,
    net_name: &str,
    snapshot: &Arc<RwLock<NetworkSnapshot>>,
    event_bus: &EventBus,
) -> bool {
    let deadline = tokio::time::Instant::now() + delay;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return true,
            maybe_ctrl = ctrl_rx.recv() => {
                match maybe_ctrl {
                    Some(SupervisorControl::Disconnect { done, .. }) => {
                        update_phase(net_name, ConnectionPhase::Disconnected, snapshot, event_bus).await;
                        if let Some(tx) = done {
                            let _ = tx.send(());
                        }
                        return false;
                    }
                    None => {
                        update_phase(net_name, ConnectionPhase::Disconnected, snapshot, event_bus).await;
                        return false;
                    }
                    Some(SupervisorControl::UpdateHighlights(pats)) => {
                        matcher.set_patterns(&pats);
                    }
                    Some(SupervisorControl::Send(_)) => {}
                }
            }
        }
    }
}

async fn update_phase(
    net_name: &str,
    phase: ConnectionPhase,
    snapshot: &Arc<RwLock<NetworkSnapshot>>,
    event_bus: &EventBus,
) {
    let nick = {
        let mut snap = snapshot.write().await;
        snap.phase = phase;
        if matches!(
            phase,
            ConnectionPhase::Disconnected
                | ConnectionPhase::Connecting
                | ConnectionPhase::Reconnecting
        ) {
            snap.active_caps.clear();
        }
        if phase == ConnectionPhase::Disconnected {
            // Preserve open channel entries across disconnect/reconnect; clear stale member lists.
            for ch in snap.channels.values_mut() {
                ch.members.clear();
            }
        }
        snap.nick.clone()
    };
    event_bus.publish(IpcEvent::NetworkStateChanged {
        network: net_name.to_string(),
        phase: map_phase(phase),
        nick,
    });
}

async fn handle_core_event(
    net_name: &str,
    ev: CoreEvent,
    snapshot: &Arc<RwLock<NetworkSnapshot>>,
    matcher: &mut HighlightMatcher,
    event_bus: &EventBus,
    storage: &StorageWorkerHandle,
) {
    match ev {
        CoreEvent::PhaseChanged(phase) => {
            update_phase(net_name, phase, snapshot, event_bus).await;
        }
        CoreEvent::Registered { nick, .. } => {
            matcher.set_nick(&nick);
            {
                let mut snap = snapshot.write().await;
                snap.phase = ConnectionPhase::Registered;
                snap.nick = nick.clone();
            }
            event_bus.publish(IpcEvent::NetworkStateChanged {
                network: net_name.to_string(),
                phase: ConnectionPhaseDto::Registered,
                nick,
            });
        }
        CoreEvent::CapUpdated { added, removed } => {
            let mut snap = snapshot.write().await;
            for cap in added {
                snap.active_caps.insert(cap);
            }
            for cap in removed {
                snap.active_caps.remove(&cap);
            }
        }
        CoreEvent::NickChanged {
            old_nick,
            new_nick,
            is_self,
        } => {
            if is_self {
                matcher.set_nick(&new_nick);
            }
            {
                let mut snap = snapshot.write().await;
                if is_self {
                    snap.nick = new_nick.clone();
                }
                let old_key = old_nick.to_ascii_lowercase();
                let new_key = new_nick.to_ascii_lowercase();
                for ch in snap.channels.values_mut() {
                    if let Some(mut member) = ch.members.remove(&old_key) {
                        member.nick = new_nick.clone();
                        ch.members.insert(new_key.clone(), member);
                    }
                }
            }
            event_bus.publish(IpcEvent::UserNick {
                network: net_name.to_string(),
                old_nick,
                new_nick,
                is_self,
            });
        }
        CoreEvent::ChannelJoined {
            channel,
            nick,
            sender_mask,
            account,
            is_self,
        } => {
            {
                let mut snap = snapshot.write().await;
                let key = channel.to_ascii_lowercase();
                let ch = snap.channels.entry(key).or_insert_with(|| ChannelSnapshot {
                    name: channel.clone(),
                    topic: None,
                    modes: BTreeSet::new(),
                    members: BTreeMap::new(),
                });
                ch.members
                    .entry(nick.to_ascii_lowercase())
                    .and_modify(|m| {
                        if account.is_some() {
                            m.account = account.clone();
                        }
                    })
                    .or_insert_with(|| ChannelMemberDto {
                        nick: nick.clone(),
                        prefixes: Vec::new(),
                        account: account.clone(),
                        away: None,
                    });
            }
            storage.enqueue(NewMessage {
                network: net_name.to_string(),
                target: channel.to_ascii_lowercase(),
                target_display: channel.clone(),
                target_kind: TargetKind::Channel,
                ts_ms: now_unix_ms(),
                msgid: None,
                kind: MessageKind::Join,
                sender_nick: Some(nick.clone()),
                sender_mask: sender_mask.clone(),
                account: account.clone(),
                body: format!("{nick} joined {channel}"),
                tags: BTreeMap::new(),
                is_highlight: false,
            });
            event_bus.publish(IpcEvent::ChannelJoined {
                network: net_name.to_string(),
                channel,
                nick,
                sender_mask,
                account,
                is_self,
            });
        }
        CoreEvent::ChannelParted {
            channel,
            nick,
            sender_mask,
            account,
            reason,
            is_self,
        } => {
            {
                let mut snap = snapshot.write().await;
                let key = channel.to_ascii_lowercase();
                if is_self {
                    snap.channels.remove(&key);
                } else if let Some(ch) = snap.channels.get_mut(&key) {
                    ch.members.remove(&nick.to_ascii_lowercase());
                }
            }
            storage.enqueue(NewMessage {
                network: net_name.to_string(),
                target: channel.to_ascii_lowercase(),
                target_display: channel.clone(),
                target_kind: TargetKind::Channel,
                ts_ms: now_unix_ms(),
                msgid: None,
                kind: MessageKind::Part,
                sender_nick: Some(nick.clone()),
                sender_mask: sender_mask.clone(),
                account: account.clone(),
                body: reason.clone().unwrap_or_default(),
                tags: BTreeMap::new(),
                is_highlight: false,
            });
            event_bus.publish(IpcEvent::ChannelParted {
                network: net_name.to_string(),
                channel,
                nick,
                sender_mask,
                account,
                reason,
                is_self,
            });
        }
        CoreEvent::ChannelKicked {
            channel,
            nick,
            by,
            sender_mask,
            account,
            reason,
            is_self,
        } => {
            {
                let mut snap = snapshot.write().await;
                let key = channel.to_ascii_lowercase();
                if is_self {
                    snap.channels.remove(&key);
                } else if let Some(ch) = snap.channels.get_mut(&key) {
                    ch.members.remove(&nick.to_ascii_lowercase());
                }
            }
            storage.enqueue(NewMessage {
                network: net_name.to_string(),
                target: channel.to_ascii_lowercase(),
                target_display: channel.clone(),
                target_kind: TargetKind::Channel,
                ts_ms: now_unix_ms(),
                msgid: None,
                kind: MessageKind::Kick,
                sender_nick: by.clone(),
                sender_mask: sender_mask.clone(),
                account: account.clone(),
                body: format!("{nick}: {}", reason.as_deref().unwrap_or("")),
                tags: BTreeMap::new(),
                is_highlight: false,
            });
            event_bus.publish(IpcEvent::ChannelKicked {
                network: net_name.to_string(),
                channel,
                nick,
                by,
                sender_mask,
                account,
                reason,
                is_self,
            });
        }
        CoreEvent::UserQuit { nick, reason } => {
            {
                let mut snap = snapshot.write().await;
                let key = nick.to_ascii_lowercase();
                for ch in snap.channels.values_mut() {
                    ch.members.remove(&key);
                }
            }
            event_bus.publish(IpcEvent::UserQuit {
                network: net_name.to_string(),
                nick,
                reason,
            });
        }
        CoreEvent::TopicChanged {
            channel,
            topic,
            set_by,
            ..
        } => {
            {
                let mut snap = snapshot.write().await;
                if let Some(ch) = snap.channels.get_mut(&channel.to_ascii_lowercase()) {
                    ch.topic = topic.clone();
                }
            }
            storage.enqueue(NewMessage {
                network: net_name.to_string(),
                target: channel.to_ascii_lowercase(),
                target_display: channel.clone(),
                target_kind: TargetKind::Channel,
                ts_ms: now_unix_ms(),
                msgid: None,
                kind: MessageKind::Topic,
                sender_nick: set_by.clone(),
                sender_mask: None,
                account: None,
                body: topic.clone().unwrap_or_default(),
                tags: BTreeMap::new(),
                is_highlight: false,
            });
            event_bus.publish(IpcEvent::ChannelTopic {
                network: net_name.to_string(),
                channel,
                topic,
                set_by,
            });
        }
        CoreEvent::ModeChanged { target, modes } => {
            if target.starts_with('#') || target.starts_with('&') {
                event_bus.publish(IpcEvent::ChannelMode {
                    network: net_name.to_string(),
                    channel: target,
                    modes,
                });
            } else if !modes.is_empty() {
                event_bus.publish(IpcEvent::ServerReply {
                    network: net_name.to_string(),
                    target: None,
                    code: "MODE".into(),
                    text: format!("User mode for {target}: {}", modes.join(" ")),
                });
            }
        }
        CoreEvent::Privmsg {
            tags,
            prefix,
            target,
            text,
            is_notice,
        } => {
            let current_nick = snapshot.read().await.nick.clone();
            let sender_nick = prefix
                .as_ref()
                .and_then(|p| p.nick().map(ToString::to_string));
            let sender_mask = prefix.as_ref().map(ToString::to_string);
            let is_echo = sender_nick
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(&current_nick));

            let (kind_str, msg_kind, clean_text) =
                if let Some(CtcpMessage::Action(act)) = CtcpMessage::parse(&text) {
                    ("action".to_string(), MessageKind::Action, act)
                } else if is_notice {
                    ("notice".to_string(), MessageKind::Notice, text)
                } else {
                    ("privmsg".to_string(), MessageKind::Privmsg, text)
                };

            let is_highlight = matcher.is_highlight(&clean_text, is_echo);
            let server_time = tags.get("time").map(ToString::to_string);
            let ts_ms = server_time
                .as_deref()
                .and_then(parse_rfc3339_ms)
                .unwrap_or_else(now_unix_ms);
            let msgid = tags.get("msgid").map(ToString::to_string);
            let account = tags.get("account").map(ToString::to_string);

            // Resolve canonical target buffer (for PMs to us, buffer is the sender's nick).
            let (target_display, target_kind) =
                if target.starts_with('#') || target.starts_with('&') {
                    (target.clone(), TargetKind::Channel)
                } else if target.eq_ignore_ascii_case(&current_nick) {
                    (
                        sender_nick.clone().unwrap_or_else(|| target.clone()),
                        TargetKind::Query,
                    )
                } else {
                    (target.clone(), TargetKind::Query)
                };

            let ignored = !is_echo
                && storage
                    .is_ignored(net_name, sender_nick.as_deref(), sender_mask.as_deref())
                    .await;
            let effective_highlight = is_highlight && !ignored;

            storage.enqueue(NewMessage {
                network: net_name.to_string(),
                target: target_display.to_ascii_lowercase(),
                target_display: target_display.clone(),
                target_kind,
                ts_ms,
                msgid: msgid.clone(),
                kind: msg_kind,
                sender_nick: sender_nick.clone(),
                sender_mask: sender_mask.clone(),
                account: account.clone(),
                body: clean_text.clone(),
                tags: tags.0.clone(),
                is_highlight: effective_highlight,
            });

            if !ignored {
                event_bus.publish(IpcEvent::MessageReceived {
                    network: net_name.to_string(),
                    target: target_display,
                    sender: sender_nick,
                    sender_mask,
                    account,
                    kind: kind_str,
                    text: clean_text,
                    msgid,
                    server_time,
                    tags: tags.0,
                    is_highlight: effective_highlight,
                    is_echo,
                });
            }
        }
        CoreEvent::CtcpReceived {
            tags,
            prefix,
            target,
            ctcp: CtcpMessage::Action(act),
            ..
        } => {
            let current_nick = snapshot.read().await.nick.clone();
            let sender_nick = prefix
                .as_ref()
                .and_then(|p| p.nick().map(ToString::to_string));
            let sender_mask = prefix.as_ref().map(ToString::to_string);
            let is_echo = sender_nick
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(&current_nick));
            let is_highlight = matcher.is_highlight(&act, is_echo);
            let server_time = tags.get("time").map(ToString::to_string);
            let ts_ms = server_time
                .as_deref()
                .and_then(parse_rfc3339_ms)
                .unwrap_or_else(now_unix_ms);
            let msgid = tags.get("msgid").map(ToString::to_string);
            let account = tags.get("account").map(ToString::to_string);

            let (target_display, target_kind) =
                if target.starts_with('#') || target.starts_with('&') {
                    (target.clone(), TargetKind::Channel)
                } else if target.eq_ignore_ascii_case(&current_nick) {
                    (
                        sender_nick.clone().unwrap_or_else(|| target.clone()),
                        TargetKind::Query,
                    )
                } else {
                    (target.clone(), TargetKind::Query)
                };

            let ignored = !is_echo
                && storage
                    .is_ignored(net_name, sender_nick.as_deref(), sender_mask.as_deref())
                    .await;
            let effective_highlight = is_highlight && !ignored;

            storage.enqueue(NewMessage {
                network: net_name.to_string(),
                target: target_display.to_ascii_lowercase(),
                target_display: target_display.clone(),
                target_kind,
                ts_ms,
                msgid: msgid.clone(),
                kind: MessageKind::Action,
                sender_nick: sender_nick.clone(),
                sender_mask: sender_mask.clone(),
                account: account.clone(),
                body: act.clone(),
                tags: tags.0.clone(),
                is_highlight: effective_highlight,
            });

            if !ignored {
                event_bus.publish(IpcEvent::MessageReceived {
                    network: net_name.to_string(),
                    target: target_display,
                    sender: sender_nick,
                    sender_mask,
                    account,
                    kind: "action".into(),
                    text: act,
                    msgid,
                    server_time,
                    tags: tags.0,
                    is_highlight: effective_highlight,
                    is_echo,
                });
            }
        }
        CoreEvent::ReadMarkerUpdated { target, timestamp } => {
            let ts_ms = timestamp
                .as_deref()
                .and_then(parse_rfc3339_ms)
                .unwrap_or_else(now_unix_ms);
            let marker = crusty_storage::ReadMarker {
                network: net_name.to_string(),
                target: target.to_ascii_lowercase(),
                last_read_ts_ms: ts_ms,
                last_read_msg_id: None,
                updated_at_ms: now_unix_ms(),
            };
            let _ = storage.set_read_marker(marker).await;
            event_bus.publish(IpcEvent::ReadMarkerUpdated {
                network: net_name.to_string(),
                target,
                last_read_ts_ms: ts_ms,
                last_read_msg_id: None,
            });
        }
        CoreEvent::ChannelNamesUpdated { channel, members } => {
            let dto_members: Vec<ChannelMemberDto> = members
                .into_iter()
                .map(|m| ChannelMemberDto {
                    nick: m.nick,
                    prefixes: m.prefixes,
                    account: m.account,
                    away: m.away,
                })
                .collect();
            {
                let mut snap = snapshot.write().await;
                let key = channel.to_ascii_lowercase();
                let ch = snap.channels.entry(key).or_insert_with(|| ChannelSnapshot {
                    name: channel.clone(),
                    topic: None,
                    modes: BTreeSet::new(),
                    members: BTreeMap::new(),
                });
                ch.members.clear();
                for m in &dto_members {
                    ch.members.insert(m.nick.to_ascii_lowercase(), m.clone());
                }
            }
            event_bus.publish(IpcEvent::ChannelNamesUpdated {
                network: net_name.to_string(),
                channel,
                members: dto_members,
            });
        }
        CoreEvent::MemberUpdated { channel, nick } => {
            let members = {
                let mut snap = snapshot.write().await;
                let key = channel.to_ascii_lowercase();
                if let Some(ch) = snap.channels.get_mut(&key) {
                    ch.members
                        .entry(nick.to_ascii_lowercase())
                        .or_insert_with(|| ChannelMemberDto {
                            nick,
                            prefixes: Vec::new(),
                            account: None,
                            away: None,
                        });
                    Some(ch.members.values().cloned().collect::<Vec<_>>())
                } else {
                    None
                }
            };
            if let Some(members) = members {
                event_bus.publish(IpcEvent::ChannelNamesUpdated {
                    network: net_name.to_string(),
                    channel,
                    members,
                });
            }
        }
        CoreEvent::StandardReply {
            kind,
            command,
            code,
            context,
            description,
        } => {
            let kind_str = match kind {
                StandardReplyKind::Fail => "FAIL",
                StandardReplyKind::Warn => "WARN",
                StandardReplyKind::Note => "NOTE",
            };
            let ctx = if context.is_empty() {
                String::new()
            } else {
                format!(" {}", context.join(" "))
            };
            event_bus.publish(IpcEvent::ServerReply {
                network: net_name.to_string(),
                target: None,
                code: format!("{kind_str}:{code}"),
                text: format!("[{kind_str} {command}/{code}]{ctx} {description}"),
            });
        }
        CoreEvent::RawMessage(msg) => {
            if let Some((target, code, text)) = format_raw_server_reply(&msg) {
                event_bus.publish(IpcEvent::ServerReply {
                    network: net_name.to_string(),
                    target,
                    code,
                    text,
                });
            }
        }
        CoreEvent::ISupportUpdated
        | CoreEvent::CtcpReceived { .. }
        | CoreEvent::Tagmsg { .. }
        | CoreEvent::BatchCompleted(_)
        | CoreEvent::PongReceived(_) => {}
    }
}

/// Formats unhandled IRC server numerics and protocol replies into user-facing
/// `(target_hint, code, text)` tuples for `IpcEvent::ServerReply`.
fn format_raw_server_reply(msg: &Message) -> Option<(Option<String>, String, String)> {
    if let Ok(code) = msg.command.parse::<u16>() {
        let code_str = format!("{code:03}");
        let p = &msg.params;
        // Skip the leading `<client>` parameter present on all standard IRC numerics.
        let rest = if p.len() > 1 { &p[1..] } else { &p[..] };
        if rest.is_empty() {
            return None;
        }

        return match code {
            // Connection banners, LUSERS, and MOTD -> server buffer so channels stay clean.
            2..=4 | 250..=266 | 372 | 375 | 376 | 422 => {
                Some((Some("*server*".into()), code_str, rest.join(" ")))
            }
            // 301 RPL_AWAY: <me> <nick> :<away message>
            301 if rest.len() >= 2 => Some((
                None,
                code_str,
                format!("[away] {} is away: {}", rest[0], rest[1]),
            )),
            // 305 RPL_UNAWAY / 306 RPL_NOWAWAY: <me> :<text>
            305 | 306 => Some((None, code_str, rest.join(" "))),
            // 311 RPL_WHOISUSER: <me> <nick> <user> <host> * :<realname>
            311 if rest.len() >= 5 => Some((
                None,
                code_str,
                format!(
                    "[whois] {} ({}@{}) — {}",
                    rest[0], rest[1], rest[2], rest[4]
                ),
            )),
            // 312 RPL_WHOISSERVER: <me> <nick> <server> :<server info>
            312 if rest.len() >= 3 => Some((
                None,
                code_str,
                format!("[whois] {} server: {} ({})", rest[0], rest[1], rest[2]),
            )),
            // 313 RPL_WHOISOPERATOR / 671 RPL_WHOISSECURE / 378 / 379
            313 | 378 | 379 | 671 if rest.len() >= 2 => Some((
                None,
                code_str,
                format!("[whois] {} {}", rest[0], rest[1..].join(" ")),
            )),
            // 314 RPL_WHOWASUSER: <me> <nick> <user> <host> * :<realname>
            314 if rest.len() >= 5 => Some((
                None,
                code_str,
                format!(
                    "[whowas] {} ({}@{}) — {}",
                    rest[0], rest[1], rest[2], rest[4]
                ),
            )),
            // 317 RPL_WHOISIDLE: <me> <nick> <secs> [<signon>] :<text>
            317 if rest.len() >= 2 => {
                let idle = rest[1]
                    .parse::<u64>()
                    .map(format_duration_secs)
                    .unwrap_or_else(|_| rest[1].clone());
                Some((None, code_str, format!("[whois] {} idle: {idle}", rest[0])))
            }
            // 318 RPL_ENDOFWHOIS: <me> <nick> :<text>
            318 if rest.len() >= 2 => {
                Some((None, code_str, format!("[whois] {}: {}", rest[0], rest[1])))
            }
            // 319 RPL_WHOISCHANNELS: <me> <nick> :<channels>
            319 if rest.len() >= 2 => Some((
                None,
                code_str,
                format!("[whois] {} channels: {}", rest[0], rest[1]),
            )),
            // 330 RPL_WHOISACCOUNT: <me> <nick> <account> :<text>
            330 if rest.len() >= 3 => Some((
                None,
                code_str,
                format!("[whois] {} {} {}", rest[0], rest[2], rest[1]),
            )),
            // 338 RPL_WHOISACTUALLY: <me> <nick> <host> :<text>
            338 if rest.len() >= 3 => Some((
                None,
                code_str,
                format!("[whois] {} {} {}", rest[0], rest[2], rest[1]),
            )),
            // 324 RPL_CHANNELMODEIS: <me> <channel> <modes...>
            324 if rest.len() >= 2 => Some((
                Some(rest[0].clone()),
                code_str,
                format!("Channel modes for {}: {}", rest[0], rest[1..].join(" ")),
            )),
            // 329 RPL_CREATIONTIME: <me> <channel> <ts>
            329 if rest.len() >= 2 => Some((
                Some(rest[0].clone()),
                code_str,
                format!("Channel {} created at {}", rest[0], rest[1]),
            )),
            // 331 RPL_NOTOPIC: <me> <channel> :<text>
            331 if rest.len() >= 2 => Some((Some(rest[0].clone()), code_str, rest[1].clone())),
            // 367 RPL_BANLIST: <me> <channel> <mask> [setter] [ts]
            367 if rest.len() >= 2 => Some((
                Some(rest[0].clone()),
                code_str,
                format!("Ban list {}: {}", rest[0], rest[1..].join(" ")),
            )),
            // 368 RPL_ENDOFBANLIST: <me> <channel> :<text>
            368 if rest.len() >= 2 => Some((Some(rest[0].clone()), code_str, rest[1].clone())),
            // 400..=599 IRC error numerics
            400..=599 => {
                let target = rest
                    .first()
                    .filter(|s| s.starts_with('#') || s.starts_with('&'))
                    .cloned();
                let body = if rest.len() >= 2 {
                    format!("[{code_str}] {}: {}", rest[0], rest[1..].join(" "))
                } else {
                    format!("[{code_str}] {}", rest[0])
                };
                Some((target, code_str, body))
            }
            // Any other numeric (VERSION, TIME, WHO, LIST, INFO, etc.)
            _ => Some((
                None,
                code_str.clone(),
                format!("[{code_str}] {}", rest.join(" ")),
            )),
        };
    }

    match msg.command.to_ascii_uppercase().as_str() {
        "INVITE" if msg.params.len() >= 2 => {
            let inviter = msg
                .prefix
                .as_ref()
                .and_then(|p| p.nick())
                .unwrap_or("someone");
            Some((
                None,
                "INVITE".into(),
                format!("{inviter} invited you to {}", msg.params[1]),
            ))
        }
        "ERROR" => Some((
            Some("*server*".into()),
            "ERROR".into(),
            format!("Server error: {}", msg.params.join(" ")),
        )),
        _ => None,
    }
}

fn format_duration_secs(total: u64) -> String {
    let days = total / 86_400;
    let hours = (total % 86_400) / 3_600;
    let mins = (total % 3_600) / 60;
    let secs = total % 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if mins > 0 {
        parts.push(format!("{mins}m"));
    }
    if secs > 0 || parts.is_empty() {
        parts.push(format!("{secs}s"));
    }
    parts.join(" ")
}

fn map_phase(phase: ConnectionPhase) -> ConnectionPhaseDto {
    match phase {
        ConnectionPhase::Disconnected => ConnectionPhaseDto::Disconnected,
        ConnectionPhase::Connecting => ConnectionPhaseDto::Connecting,
        ConnectionPhase::NegotiatingCaps => ConnectionPhaseDto::NegotiatingCaps,
        ConnectionPhase::Authenticating => ConnectionPhaseDto::Authenticating,
        ConnectionPhase::Registering => ConnectionPhaseDto::Registering,
        ConnectionPhase::Registered => ConnectionPhaseDto::Registered,
        ConnectionPhase::Reconnecting => ConnectionPhaseDto::Reconnecting,
    }
}

fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let dt = OffsetDateTime::parse(s, &Rfc3339).ok()?;
    Some((dt.unix_timestamp_nanos() / 1_000_000) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_whois_away_errors_and_motd_server_replies() {
        let whois_user: Message = ":irc.example 311 me alice ~alice host.net * :Alice Dev"
            .parse()
            .unwrap();
        let (target, code, text) = format_raw_server_reply(&whois_user).unwrap();
        assert_eq!(target, None);
        assert_eq!(code, "311");
        assert_eq!(text, "[whois] alice (~alice@host.net) — Alice Dev");

        let whois_idle: Message = ":irc.example 317 me alice 3665 1700000000 :seconds idle"
            .parse()
            .unwrap();
        let (target, code, text) = format_raw_server_reply(&whois_idle).unwrap();
        assert_eq!(target, None);
        assert_eq!(code, "317");
        assert_eq!(text, "[whois] alice idle: 1h 1m 5s");

        let whois_end: Message = ":irc.example 318 me alice :End of /WHOIS list."
            .parse()
            .unwrap();
        let (_, code, text) = format_raw_server_reply(&whois_end).unwrap();
        assert_eq!(code, "318");
        assert_eq!(text, "[whois] alice: End of /WHOIS list.");

        let now_away: Message = ":irc.example 306 me :You have been marked as being away"
            .parse()
            .unwrap();
        let (target, code, text) = format_raw_server_reply(&now_away).unwrap();
        assert_eq!(target, None);
        assert_eq!(code, "306");
        assert_eq!(text, "You have been marked as being away");

        let unaway: Message = ":irc.example 305 me :You are no longer marked as being away"
            .parse()
            .unwrap();
        let (target, code, text) = format_raw_server_reply(&unaway).unwrap();
        assert_eq!(target, None);
        assert_eq!(code, "305");
        assert_eq!(text, "You are no longer marked as being away");

        let no_nick: Message = ":irc.example 401 me ghost :No such nick/channel"
            .parse()
            .unwrap();
        let (target, code, text) = format_raw_server_reply(&no_nick).unwrap();
        assert_eq!(target, None);
        assert_eq!(code, "401");
        assert_eq!(text, "[401] ghost: No such nick/channel");

        let chan_err: Message = ":irc.example 482 me #rust :You're not channel operator"
            .parse()
            .unwrap();
        let (target, code, text) = format_raw_server_reply(&chan_err).unwrap();
        assert_eq!(target.as_deref(), Some("#rust"));
        assert_eq!(code, "482");
        assert_eq!(text, "[482] #rust: You're not channel operator");

        let motd: Message = ":irc.example 372 me :- Welcome to the server!"
            .parse()
            .unwrap();
        let (target, code, text) = format_raw_server_reply(&motd).unwrap();
        assert_eq!(target.as_deref(), Some("*server*"));
        assert_eq!(code, "372");
        assert_eq!(text, "- Welcome to the server!");
    }
}
