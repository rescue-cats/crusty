use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crusty_core::{CtcpMessage, Message, Priority};
use crusty_ipc::{
    error_code, is_protocol_compatible, methods, ChannelInviteParams, ChannelJoinParams,
    ChannelKickParams, ChannelListParams, ChannelListResult, ChannelModeParams, ChannelNamesParams,
    ChannelNamesResult, ChannelPartParams, ChannelTopicParams, DaemonReloadResult,
    DaemonStatusResult, EventEnvelope, HistoryFetchParams, HistoryFetchResult,
    HistoryMarkReadParams, HistoryMessageDto, HistorySearchParams, HistorySearchResult,
    IgnoreAddParams, IgnoreListParams, IgnoreListResult, IgnoreRemoveParams, IgnoreRuleDto,
    IpcConnection, IpcEvent, MessageActionParams, MessageCtcpParams, MessageNoticeParams,
    MessageRawParams, MessageSendParams, MessageSendResult, NetworkAddParams, NetworkConnectParams,
    NetworkDisconnectParams, NetworkListResult, NetworkMotdParams, NetworkRemoveParams,
    NickAwayParams, NickChangeParams, NickWhoisParams, ReadMarkerDto, RpcError, RpcRequest,
    RpcResponse, SessionHelloParams, SessionHelloResult, SessionPingResult, SessionSubscribeParams,
    SubscriptionFilter, WireFrame, PROTOCOL_VERSION,
};
use crusty_storage::{
    HistoryCursor, MessageKind, ReadMarker, SearchFilter, StoredId, StoredMessage,
};
use serde::de::DeserializeOwned;
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc, oneshot, Notify, RwLock};

use crate::config::{IpcClientConfig, IpcClientRole};
use crate::event_bus::{now_rfc3339, now_unix_ms, EventBus};
use crate::network_manager::NetworkManager;
use crate::storage_worker::StorageWorkerHandle;

/// Effective authorization scope bound to an authenticated IPC session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPolicy {
    pub name: String,
    pub role: IpcClientRole,
    pub networks: Option<Vec<String>>,
    pub targets: Option<Vec<String>>,
    pub allow_history: bool,
    pub allow_raw: bool,
    pub allow_methods: Vec<String>,
    pub deny_methods: Vec<String>,
}

impl SessionPolicy {
    #[must_use]
    pub fn admin() -> Self {
        Self {
            name: "admin".into(),
            role: IpcClientRole::Admin,
            networks: None,
            targets: None,
            allow_history: true,
            allow_raw: true,
            allow_methods: Vec::new(),
            deny_methods: Vec::new(),
        }
    }

    #[must_use]
    pub fn from_config(cfg: &IpcClientConfig) -> Self {
        Self {
            name: cfg.name.clone(),
            role: cfg.role,
            networks: cfg.networks.clone(),
            targets: cfg.targets.clone(),
            allow_history: cfg.allow_history || cfg.role == IpcClientRole::Admin,
            allow_raw: cfg.allow_raw || cfg.role == IpcClientRole::Admin,
            allow_methods: cfg.allow_methods.clone(),
            deny_methods: cfg.deny_methods.clone(),
        }
    }

    #[must_use]
    pub fn allows_method(&self, method: &str) -> bool {
        if self.deny_methods.iter().any(|p| method_matches(p, method)) {
            return false;
        }
        if self.allow_methods.iter().any(|p| method_matches(p, method)) {
            return true;
        }
        match self.role {
            IpcClientRole::Admin => true,
            IpcClientRole::Bot => match method {
                methods::SESSION_HELLO
                | methods::SESSION_PING
                | methods::SESSION_SUBSCRIBE
                | methods::SESSION_DETACH
                | methods::NETWORK_LIST
                | methods::NETWORK_MOTD
                | methods::CHANNEL_LIST
                | methods::CHANNEL_JOIN
                | methods::CHANNEL_PART
                | methods::CHANNEL_TOPIC
                | methods::CHANNEL_NAMES
                | methods::CHANNEL_MODE
                | methods::CHANNEL_KICK
                | methods::CHANNEL_INVITE
                | methods::MESSAGE_SEND
                | methods::MESSAGE_NOTICE
                | methods::MESSAGE_ACTION
                | methods::MESSAGE_CTCP
                | methods::NICK_WHOIS
                | methods::NICK_AWAY
                | methods::IGNORE_LIST => true,
                methods::HISTORY_FETCH | methods::HISTORY_SEARCH | methods::HISTORY_MARK_READ => {
                    self.allow_history
                }
                methods::MESSAGE_RAW => self.allow_raw,
                _ => false,
            },
            IpcClientRole::Readonly => match method {
                methods::SESSION_HELLO
                | methods::SESSION_PING
                | methods::SESSION_SUBSCRIBE
                | methods::SESSION_DETACH
                | methods::NETWORK_LIST
                | methods::CHANNEL_LIST
                | methods::CHANNEL_NAMES
                | methods::IGNORE_LIST => true,
                methods::HISTORY_FETCH | methods::HISTORY_SEARCH => self.allow_history,
                _ => false,
            },
        }
    }

    #[must_use]
    pub fn allows_network(&self, network: &str) -> bool {
        match &self.networks {
            Some(allowed) => allowed.iter().any(|n| n == network),
            None => true,
        }
    }

    #[must_use]
    pub fn allows_target(&self, target: &str) -> bool {
        match &self.targets {
            Some(allowed) => allowed.iter().any(|t| t.eq_ignore_ascii_case(target)),
            None => true,
        }
    }

    #[must_use]
    pub fn allows_event(&self, event: &IpcEvent) -> bool {
        if let Some(ev_net) = event.network() {
            if !self.allows_network(ev_net) {
                return false;
            }
        }
        if let Some(ev_target) = event.target() {
            if !self.allows_target(ev_target) {
                return false;
            }
        }
        true
    }

    fn check_method(&self, method: &str) -> Result<(), RpcError> {
        if self.allows_method(method) {
            Ok(())
        } else {
            Err(RpcError::forbidden(format!(
                "client '{}' is not permitted to call '{method}'",
                self.name
            )))
        }
    }

    fn check_network(&self, network: &str) -> Result<(), RpcError> {
        if self.allows_network(network) {
            Ok(())
        } else {
            Err(RpcError::forbidden(format!(
                "client '{}' is not permitted to access network '{network}'",
                self.name
            )))
        }
    }

    fn check_target(&self, target: &str) -> Result<(), RpcError> {
        if self.allows_target(target) {
            Ok(())
        } else {
            Err(RpcError::forbidden(format!(
                "client '{}' is not permitted to access target '{target}'",
                self.name
            )))
        }
    }
}

/// Resolved `[[ipc.clients]]` entry with plaintext secret kept in memory only.
#[derive(Clone)]
pub struct ResolvedIpcClient {
    pub token: String,
    pub policy: SessionPolicy,
}

impl std::fmt::Debug for ResolvedIpcClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedIpcClient")
            .field("token", &"<redacted>")
            .field("policy", &self.policy)
            .finish()
    }
}

fn method_matches(pattern: &str, method: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        method.starts_with(prefix)
    } else {
        pattern == method
    }
}

/// Control signals sent from RPC handlers (`daemon.reload`, `daemon.shutdown`) to `DaemonRuntime`.
pub enum DaemonControl {
    Reload(oneshot::Sender<Result<String, String>>),
    Shutdown,
}

/// Shared state accessible by every active IPC session handler.
pub struct IpcServerContext {
    pub started_at: Instant,
    pub event_bus: EventBus,
    pub networks: Arc<NetworkManager>,
    pub storage: StorageWorkerHandle,
    pub auth_token: RwLock<Option<String>>,
    pub require_token_on_unix: RwLock<bool>,
    pub clients: RwLock<Vec<ResolvedIpcClient>>,
    pub allow_raw_commands: RwLock<bool>,
    pub bouncer_enabled: RwLock<bool>,
    pub control_tx: mpsc::Sender<DaemonControl>,
    pub active_sessions: AtomicUsize,
    pub next_session_id: AtomicU64,
    pub session_changed: Notify,
}

impl IpcServerContext {
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        event_bus: EventBus,
        networks: Arc<NetworkManager>,
        storage: StorageWorkerHandle,
        auth_token: Option<String>,
        require_token_on_unix: bool,
        clients: Vec<ResolvedIpcClient>,
        allow_raw_commands: bool,
        bouncer_enabled: bool,
        control_tx: mpsc::Sender<DaemonControl>,
    ) -> Self {
        Self {
            started_at: Instant::now(),
            event_bus,
            networks,
            storage,
            auth_token: RwLock::new(auth_token),
            require_token_on_unix: RwLock::new(require_token_on_unix),
            clients: RwLock::new(clients),
            allow_raw_commands: RwLock::new(allow_raw_commands),
            bouncer_enabled: RwLock::new(bouncer_enabled),
            control_tx,
            active_sessions: AtomicUsize::new(0),
            next_session_id: AtomicU64::new(1),
            session_changed: Notify::new(),
        }
    }

    #[must_use]
    pub fn active_session_count(&self) -> usize {
        self.active_sessions.load(Ordering::SeqCst)
    }
}

struct SessionGuard {
    ctx: Arc<IpcServerContext>,
}

impl SessionGuard {
    fn enter(ctx: Arc<IpcServerContext>) -> Self {
        ctx.active_sessions.fetch_add(1, Ordering::SeqCst);
        ctx.session_changed.notify_waiters();
        Self { ctx }
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.ctx.active_sessions.fetch_sub(1, Ordering::SeqCst);
        self.ctx.session_changed.notify_waiters();
    }
}

/// Runs a single bidirectional JSON-RPC 2.0 + push-event IPC session until detach,
/// EOF, protocol error, or daemon shutdown.
pub async fn serve_connection<S>(
    mut conn: IpcConnection<S>,
    ctx: Arc<IpcServerContext>,
    require_token: bool,
    mut shutdown_rx: broadcast::Receiver<()>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let _guard = SessionGuard::enter(Arc::clone(&ctx));

    let mut authed = false;
    let mut policy = SessionPolicy::admin();
    let mut filter = SubscriptionFilter::default();
    let mut event_rx: Option<broadcast::Receiver<EventEnvelope>> = None;

    loop {
        tokio::select! {
            _ = shutdown_rx.recv() => {
                return;
            }
            frame_res = conn.read_frame() => {
                let frame = match frame_res {
                    Ok(Some(f)) => f,
                    Ok(None) => return,
                    Err(e) => {
                        tracing::debug!(error = %e, "IPC connection closed with framing error");
                        return;
                    }
                };

                let WireFrame::Request(req) = frame else {
                    continue;
                };

                if !authed {
                    if req.method != methods::SESSION_HELLO {
                        let _ = conn
                            .send_error(
                                req.id,
                                RpcError::unauthorized("session.hello must be the first request"),
                            )
                            .await;
                        continue;
                    }
                    match handle_hello(&req, &ctx, require_token).await {
                        Ok((resp, sub_filter, sess_policy)) => {
                            authed = true;
                            policy = sess_policy;
                            filter = sub_filter;
                            event_rx = Some(ctx.event_bus.subscribe());
                            if conn.send_response(resp).await.is_err() {
                                return;
                            }
                        }
                        Err(err) => {
                            let _ = conn.send_error(req.id, err).await;
                        }
                    }
                    continue;
                }

                // Authenticated request dispatch
                if req.method == methods::SESSION_SUBSCRIBE {
                    if let Err(err) = policy.check_method(&req.method) {
                        if conn.send_error(req.id, err).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    match parse_params::<SessionSubscribeParams>(req.params) {
                        Ok(p) => {
                            filter = p.subscriptions;
                            if let Ok(resp) = RpcResponse::ok(req.id, &json!({"subscribed": true})) {
                                if conn.send_response(resp).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Err(err) => {
                            if conn.send_error(req.id, err).await.is_err() {
                                return;
                            }
                        }
                    }
                    continue;
                }

                if req.method == methods::SESSION_DETACH {
                    if let Ok(resp) = RpcResponse::ok(req.id, &json!({"detached": true})) {
                        let _ = conn.send_response(resp).await;
                    }
                    return;
                }

                let resp = dispatch_rpc(req, &ctx, &policy).await;
                if conn.send_response(resp).await.is_err() {
                    return;
                }
            }
            ev_res = async {
                match event_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match ev_res {
                    Ok(envelope) => {
                        if policy.allows_event(&envelope.event)
                            && filter.matches(&envelope.event)
                            && conn.send_event(&envelope).await.is_err()
                        {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(dropped_count)) => {
                        let lagged = EventEnvelope {
                            seq: ctx.event_bus.last_seq(),
                            ts: now_rfc3339(),
                            event: IpcEvent::StreamLagged { dropped_count },
                        };
                        if conn.send_event(&lagged).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    }
}

async fn handle_hello(
    req: &RpcRequest,
    ctx: &IpcServerContext,
    require_token: bool,
) -> Result<(RpcResponse, SubscriptionFilter, SessionPolicy), RpcError> {
    let params: SessionHelloParams = parse_params(req.params.clone())?;

    if !is_protocol_compatible(&params.protocol_version, PROTOCOL_VERSION) {
        return Err(RpcError::version_mismatch(format!(
            "incompatible protocol_version '{}' (server supports '{}')",
            params.protocol_version, PROTOCOL_VERSION
        )));
    }

    let expected_admin = ctx.auth_token.read().await.clone();
    let clients = ctx.clients.read().await.clone();
    let require_unix = *ctx.require_token_on_unix.read().await;

    let policy = match params.token.as_deref() {
        Some(provided) => {
            let mut matched: Option<SessionPolicy> = None;
            if let Some(ref admin_tok) = expected_admin {
                if constant_time_eq(admin_tok.as_bytes(), provided.as_bytes()) {
                    matched = Some(SessionPolicy::admin());
                }
            }
            if matched.is_none() {
                for client in &clients {
                    if constant_time_eq(client.token.as_bytes(), provided.as_bytes()) {
                        matched = Some(client.policy.clone());
                    }
                }
            }
            matched.ok_or_else(|| RpcError::unauthorized("invalid bearer token"))?
        }
        None => {
            if require_token || require_unix {
                if expected_admin.is_none() && clients.is_empty() {
                    return Err(RpcError::unauthorized("server auth token not configured"));
                }
                return Err(RpcError::unauthorized("missing bearer token"));
            }
            SessionPolicy::admin()
        }
    };

    let id_num = ctx.next_session_id.fetch_add(1, Ordering::Relaxed);
    let result = SessionHelloResult {
        server_version: env!("CARGO_PKG_VERSION").to_string(),
        protocol_version: PROTOCOL_VERSION.to_string(),
        session_id: format!("sess-{id_num}"),
        last_seq: ctx.event_bus.last_seq(),
    };

    let resp = RpcResponse::ok(req.id.clone(), &result)
        .map_err(|e| RpcError::new(error_code::INTERNAL_ERROR, e.to_string()))?;

    Ok((resp, params.subscriptions.unwrap_or_default(), policy))
}

async fn dispatch_rpc(
    req: RpcRequest,
    ctx: &IpcServerContext,
    policy: &SessionPolicy,
) -> RpcResponse {
    let id = req.id.clone();
    match dispatch_rpc_inner(req, ctx, policy).await {
        Ok(val) => RpcResponse {
            jsonrpc: crusty_ipc::JSONRPC_VERSION.into(),
            id,
            result: Some(val),
            error: None,
        },
        Err(err) => RpcResponse::err(id, err),
    }
}

async fn dispatch_rpc_inner(
    req: RpcRequest,
    ctx: &IpcServerContext,
    policy: &SessionPolicy,
) -> Result<serde_json::Value, RpcError> {
    policy.check_method(&req.method)?;

    match req.method.as_str() {
        // ---------------------------------------------------------------------
        // session.*
        // ---------------------------------------------------------------------
        methods::SESSION_PING => to_json(&SessionPingResult { ts: now_rfc3339() }),

        // ---------------------------------------------------------------------
        // daemon.*
        // ---------------------------------------------------------------------
        methods::DAEMON_STATUS => {
            let connected_networks = ctx.networks.connected_count().await;
            let bouncer_enabled = *ctx.bouncer_enabled.read().await;
            to_json(&DaemonStatusResult {
                version: env!("CARGO_PKG_VERSION").to_string(),
                protocol_version: PROTOCOL_VERSION.to_string(),
                uptime_secs: ctx.started_at.elapsed().as_secs(),
                connected_networks,
                active_ipc_sessions: ctx.active_session_count(),
                bouncer_enabled,
            })
        }
        methods::DAEMON_RELOAD => {
            let (tx, rx) = oneshot::channel();
            ctx.control_tx
                .send(DaemonControl::Reload(tx))
                .await
                .map_err(|_| RpcError::new(error_code::INTERNAL_ERROR, "daemon shutting down"))?;
            match rx.await {
                Ok(Ok(msg)) => to_json(&DaemonReloadResult {
                    reloaded: true,
                    message: msg,
                }),
                Ok(Err(err)) => to_json(&DaemonReloadResult {
                    reloaded: false,
                    message: err,
                }),
                Err(_) => Err(RpcError::new(
                    error_code::INTERNAL_ERROR,
                    "reload task dropped",
                )),
            }
        }
        methods::DAEMON_SHUTDOWN => {
            let _ = ctx.control_tx.send(DaemonControl::Shutdown).await;
            Ok(json!({"shutting_down": true}))
        }

        // ---------------------------------------------------------------------
        // network.*
        // ---------------------------------------------------------------------
        methods::NETWORK_LIST => {
            let mut networks = ctx.networks.list_networks().await;
            networks.retain(|n| policy.allows_network(&n.name));
            for n in &mut networks {
                n.channels.retain(|c| policy.allows_target(c));
            }
            to_json(&NetworkListResult { networks })
        }
        methods::NETWORK_CONNECT => {
            let p: NetworkConnectParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            ctx.networks
                .connect_network(&p.network)
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }
        methods::NETWORK_DISCONNECT => {
            let p: NetworkDisconnectParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            ctx.networks
                .disconnect_network(&p.network, p.reason)
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }
        methods::NETWORK_ADD => {
            let p: NetworkAddParams = parse_params(req.params)?;
            policy.check_network(&p.name)?;
            ctx.networks
                .add_network(p)
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }
        methods::NETWORK_REMOVE => {
            let p: NetworkRemoveParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            ctx.networks
                .remove_network(&p.network)
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }
        methods::NETWORK_MOTD => {
            let p: NetworkMotdParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            let args = p.target.into_iter().collect();
            ctx.networks
                .send_message(
                    &p.network,
                    Message::new("MOTD", args),
                    Priority::Interactive,
                )
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }

        // ---------------------------------------------------------------------
        // channel.*
        // ---------------------------------------------------------------------
        methods::CHANNEL_LIST => {
            let p: ChannelListParams = parse_params(req.params)?;
            if let Some(ref net) = p.network {
                policy.check_network(net)?;
            }
            let mut channels = ctx
                .networks
                .list_channels(p.network.as_deref())
                .await
                .map_err(|e| e.to_rpc_error())?;
            channels.retain(|c| policy.allows_network(&c.network) && policy.allows_target(&c.name));
            to_json(&ChannelListResult { channels })
        }
        methods::CHANNEL_JOIN => {
            let p: ChannelJoinParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            policy.check_target(&p.channel)?;
            let mut args = vec![p.channel];
            if let Some(key) = p.key {
                args.push(key);
            }
            ctx.networks
                .send_message(
                    &p.network,
                    Message::new("JOIN", args),
                    Priority::Interactive,
                )
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }
        methods::CHANNEL_PART => {
            let p: ChannelPartParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            policy.check_target(&p.channel)?;
            let mut args = vec![p.channel];
            if let Some(reason) = p.reason {
                args.push(reason);
            }
            ctx.networks
                .send_message(
                    &p.network,
                    Message::new("PART", args),
                    Priority::Interactive,
                )
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }
        methods::CHANNEL_TOPIC => {
            let p: ChannelTopicParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            policy.check_target(&p.channel)?;
            let mut args = vec![p.channel];
            if let Some(topic) = p.topic {
                args.push(topic);
            }
            ctx.networks
                .send_message(
                    &p.network,
                    Message::new("TOPIC", args),
                    Priority::Interactive,
                )
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }
        methods::CHANNEL_NAMES => {
            let p: ChannelNamesParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            policy.check_target(&p.channel)?;
            let members = ctx
                .networks
                .channel_names(&p.network, &p.channel)
                .await
                .map_err(|e| e.to_rpc_error())?;
            to_json(&ChannelNamesResult {
                network: p.network,
                channel: p.channel,
                members,
            })
        }
        methods::CHANNEL_MODE => {
            let p: ChannelModeParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            policy.check_target(&p.channel)?;
            let mut args = vec![p.channel];
            args.extend(p.modes);
            ctx.networks
                .send_message(
                    &p.network,
                    Message::new("MODE", args),
                    Priority::Interactive,
                )
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }
        methods::CHANNEL_KICK => {
            let p: ChannelKickParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            policy.check_target(&p.channel)?;
            let mut args = vec![p.channel, p.nick];
            if let Some(reason) = p.reason {
                args.push(reason);
            }
            ctx.networks
                .send_message(
                    &p.network,
                    Message::new("KICK", args),
                    Priority::Interactive,
                )
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }
        methods::CHANNEL_INVITE => {
            let p: ChannelInviteParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            policy.check_target(&p.channel)?;
            // RFC 1459 / IRCv3 wire order: INVITE <nickname> <channel>
            ctx.networks
                .send_message(
                    &p.network,
                    Message::new("INVITE", vec![p.nick, p.channel]),
                    Priority::Interactive,
                )
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }

        // ---------------------------------------------------------------------
        // message.*
        // ---------------------------------------------------------------------
        methods::MESSAGE_SEND => {
            let p: MessageSendParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            policy.check_target(&p.target)?;
            ctx.networks
                .send_chat_message(&p.network, p.target, MessageKind::Privmsg, p.text)
                .await
                .map_err(|e| e.to_rpc_error())?;
            to_json(&MessageSendResult { msgid: None })
        }
        methods::MESSAGE_NOTICE => {
            let p: MessageNoticeParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            policy.check_target(&p.target)?;
            ctx.networks
                .send_chat_message(&p.network, p.target, MessageKind::Notice, p.text)
                .await
                .map_err(|e| e.to_rpc_error())?;
            to_json(&MessageSendResult { msgid: None })
        }
        methods::MESSAGE_ACTION => {
            let p: MessageActionParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            policy.check_target(&p.target)?;
            ctx.networks
                .send_chat_message(&p.network, p.target, MessageKind::Action, p.text)
                .await
                .map_err(|e| e.to_rpc_error())?;
            to_json(&MessageSendResult { msgid: None })
        }
        methods::MESSAGE_CTCP => {
            let p: MessageCtcpParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            policy.check_target(&p.target)?;
            let body = CtcpMessage::Unknown {
                tag: p.tag.to_ascii_uppercase(),
                params: p.params,
            }
            .to_wire();
            ctx.networks
                .send_message(
                    &p.network,
                    Message::new("PRIVMSG", vec![p.target, body]),
                    Priority::Interactive,
                )
                .await
                .map_err(|e| e.to_rpc_error())?;
            to_json(&MessageSendResult { msgid: None })
        }
        methods::MESSAGE_RAW => {
            if !*ctx.allow_raw_commands.read().await {
                return Err(RpcError::unauthorized(
                    "message.raw is disabled by configuration",
                ));
            }
            let p: MessageRawParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            let msg: Message = p
                .line
                .parse()
                .map_err(|e| RpcError::invalid_params(format!("invalid raw IRC line: {e}")))?;
            ctx.networks
                .send_message(&p.network, msg, Priority::Interactive)
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }

        // ---------------------------------------------------------------------
        // history.*
        // ---------------------------------------------------------------------
        methods::HISTORY_FETCH => {
            let p: HistoryFetchParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            policy.check_target(&p.target)?;
            let cursor = if let Some(id) = p.before_id {
                HistoryCursor::BeforeId(id)
            } else if let Some(id) = p.after_id {
                HistoryCursor::AfterId(id)
            } else if let Some(ts) = p.before_ts_ms {
                HistoryCursor::BeforeTsMs(ts)
            } else if let Some(ts) = p.after_ts_ms {
                HistoryCursor::AfterTsMs(ts)
            } else {
                HistoryCursor::Latest
            };
            let limit = p.limit.clamp(1, 1000);
            let _ = ctx.storage.flush().await;
            let rows = ctx
                .storage
                .fetch_history(&p.network, &p.target.to_ascii_lowercase(), cursor, limit)
                .await
                .map_err(|e| e.to_rpc_error())?;
            let messages = rows.into_iter().map(stored_to_dto).collect();
            to_json(&HistoryFetchResult { messages })
        }
        methods::HISTORY_SEARCH => {
            let p: HistorySearchParams = parse_params(req.params)?;
            if let Some(ref net) = p.network {
                policy.check_network(net)?;
            }
            if let Some(ref target) = p.target {
                policy.check_target(target)?;
            }
            let limit = p.limit.clamp(1, 500);
            let filter = SearchFilter {
                network: p.network,
                target: p.target.map(|t| t.to_ascii_lowercase()),
                sender_nick: p.sender_nick,
                since_ts_ms: None,
                until_ts_ms: None,
            };
            let _ = ctx.storage.flush().await;
            let rows = ctx
                .storage
                .search_messages(&p.query, filter, limit)
                .await
                .map_err(|e| e.to_rpc_error())?;
            let messages = rows
                .into_iter()
                .filter(|m| {
                    policy.allows_network(&m.network) && policy.allows_target(&m.target_display)
                })
                .map(stored_to_dto)
                .collect();
            to_json(&HistorySearchResult { messages })
        }
        methods::HISTORY_MARK_READ => {
            let p: HistoryMarkReadParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            policy.check_target(&p.target)?;
            let marker = ReadMarker {
                network: p.network.clone(),
                target: p.target.to_ascii_lowercase(),
                last_read_ts_ms: p.last_read_ts_ms,
                last_read_msg_id: p.last_read_msg_id.map(StoredId),
                updated_at_ms: now_unix_ms(),
            };
            ctx.storage
                .set_read_marker(marker)
                .await
                .map_err(|e| e.to_rpc_error())?;

            ctx.event_bus.publish(IpcEvent::ReadMarkerUpdated {
                network: p.network.clone(),
                target: p.target.clone(),
                last_read_ts_ms: p.last_read_ts_ms,
                last_read_msg_id: p.last_read_msg_id,
            });

            to_json(&ReadMarkerDto {
                network: p.network,
                target: p.target,
                last_read_ts_ms: p.last_read_ts_ms,
                last_read_msg_id: p.last_read_msg_id,
            })
        }

        // ---------------------------------------------------------------------
        // nick.*
        // ---------------------------------------------------------------------
        methods::NICK_CHANGE => {
            let p: NickChangeParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            ctx.networks
                .send_message(
                    &p.network,
                    Message::new("NICK", vec![p.nick]),
                    Priority::Control,
                )
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }
        methods::NICK_WHOIS => {
            let p: NickWhoisParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            ctx.networks
                .send_message(
                    &p.network,
                    Message::new("WHOIS", vec![p.nick]),
                    Priority::Interactive,
                )
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }
        methods::NICK_AWAY => {
            let p: NickAwayParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            let args = p.message.into_iter().collect();
            ctx.networks
                .send_message(
                    &p.network,
                    Message::new("AWAY", args),
                    Priority::Interactive,
                )
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({"ok": true}))
        }

        // ---------------------------------------------------------------------
        // ignore.*
        // ---------------------------------------------------------------------
        methods::IGNORE_ADD => {
            let p: IgnoreAddParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            let rule = ctx
                .storage
                .add_ignore(&p.network, &p.pattern)
                .await
                .map_err(|e| e.to_rpc_error())?;
            to_json(&IgnoreRuleDto {
                network: rule.network,
                pattern: rule.pattern,
                created_at_ms: rule.created_at_ms,
            })
        }
        methods::IGNORE_REMOVE => {
            let p: IgnoreRemoveParams = parse_params(req.params)?;
            policy.check_network(&p.network)?;
            let removed = ctx
                .storage
                .remove_ignore(&p.network, &p.pattern)
                .await
                .map_err(|e| e.to_rpc_error())?;
            Ok(json!({ "removed": removed }))
        }
        methods::IGNORE_LIST => {
            let p: IgnoreListParams = if req.params.is_null() {
                IgnoreListParams::default()
            } else {
                parse_params(req.params)?
            };
            if let Some(ref net) = p.network {
                policy.check_network(net)?;
            }
            let rows = ctx
                .storage
                .list_ignores(p.network.as_deref())
                .await
                .map_err(|e| e.to_rpc_error())?;
            let rules = rows
                .into_iter()
                .filter(|r| policy.allows_network(&r.network))
                .map(|r| IgnoreRuleDto {
                    network: r.network,
                    pattern: r.pattern,
                    created_at_ms: r.created_at_ms,
                })
                .collect();
            to_json(&IgnoreListResult { rules })
        }

        other => Err(RpcError::method_not_found(other)),
    }
}

fn parse_params<T: DeserializeOwned>(val: serde_json::Value) -> Result<T, RpcError> {
    serde_json::from_value(val).map_err(|e| RpcError::invalid_params(e.to_string()))
}

fn to_json<T: serde::Serialize>(val: &T) -> Result<serde_json::Value, RpcError> {
    serde_json::to_value(val).map_err(|e| RpcError::new(error_code::INTERNAL_ERROR, e.to_string()))
}

fn stored_to_dto(msg: StoredMessage) -> HistoryMessageDto {
    HistoryMessageDto {
        id: msg.id.0,
        network: msg.network,
        target: msg.target_display,
        ts_ms: msg.ts_ms,
        msgid: msg.msgid,
        kind: msg.kind.as_str().to_string(),
        sender_nick: msg.sender_nick,
        body: msg.body,
        tags: msg.tags,
        is_highlight: msg.is_highlight,
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}
