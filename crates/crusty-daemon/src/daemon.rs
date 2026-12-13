use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crusty_ipc::{bind_tls, bind_unix_socket, IpcConnection, IpcTlsServerConfig, TlsIpcListener};
use crusty_storage::{JsonlSink, LogSink, PlainTextSink, RetentionPolicy, SqliteStorage};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use crate::config::{DaemonConfig, IpcClientConfig, LogFormat, LoggingConfig, XdgPaths};
use crate::error::DaemonError;
use crate::event_bus::{EventBus, DEFAULT_EVENT_BUS_CAPACITY};
use crate::ipc_server::{
    serve_connection, DaemonControl, IpcServerContext, ResolvedIpcClient, SessionPolicy,
};
use crate::network_manager::{DefaultStreamConnector, NetworkManager, StreamConnector};
use crate::pid::PidLock;
use crate::storage_worker::StorageWorker;

const QUIT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// Runtime startup options for [`DaemonRuntime`].
#[derive(Debug, Clone)]
pub struct DaemonOptions {
    pub config_path: PathBuf,
    pub socket_override: Option<PathBuf>,
    pub pid_file_override: Option<PathBuf>,
    pub ephemeral: bool,
    pub ephemeral_grace: Duration,
    pub install_signal_handlers: bool,
}

impl DaemonOptions {
    #[must_use]
    pub fn from_xdg(xdg: &XdgPaths) -> Self {
        Self {
            config_path: xdg.default_config_path(),
            socket_override: None,
            pid_file_override: None,
            ephemeral: false,
            ephemeral_grace: Duration::from_secs(5),
            install_signal_handlers: true,
        }
    }
}

/// Running headless `crustyd` instance.
pub struct DaemonRuntime {
    options: DaemonOptions,
    xdg: XdgPaths,
    socket_path: Option<PathBuf>,
    tls_addr: Option<SocketAddr>,
    pid_lock: PidLock,
    ctx: Arc<IpcServerContext>,
    storage_worker: StorageWorker,
    control_rx: mpsc::Receiver<DaemonControl>,
    shutdown_tx: broadcast::Sender<()>,
    listener_tasks: Vec<JoinHandle<()>>,
}

impl DaemonRuntime {
    /// Starts `crustyd` using the default production TCP/TLS/SOCKS5 IRC connector.
    pub async fn start(options: DaemonOptions, xdg: XdgPaths) -> Result<Self, DaemonError> {
        Self::start_with_connector(options, xdg, Arc::new(DefaultStreamConnector)).await
    }

    /// Starts `crustyd` with a custom [`StreamConnector`] (enables deterministic mock IRCd tests).
    pub async fn start_with_connector(
        options: DaemonOptions,
        xdg: XdgPaths,
        connector: Arc<dyn StreamConnector>,
    ) -> Result<Self, DaemonError> {
        let config = DaemonConfig::load_or_default(&options.config_path)?;

        let socket_path = options
            .socket_override
            .clone()
            .or_else(|| {
                config
                    .ipc
                    .unix_socket
                    .as_deref()
                    .map(|p| xdg.expand_path(p))
            })
            .or_else(|| Some(xdg.default_socket_path()));

        let pid_path = if options.ephemeral {
            options.pid_file_override.clone()
        } else {
            Some(
                options
                    .pid_file_override
                    .clone()
                    .unwrap_or_else(|| xdg.default_pid_path()),
            )
        };

        let pid_lock = PidLock::acquire(pid_path, socket_path.clone())?;

        // Open SQLite storage backend (per-network `<db_dir>/<network>.db` by default).
        let sqlite = if let Some(ref raw_dir) = config.storage.db_dir {
            let dir = xdg.expand_path(raw_dir);
            SqliteStorage::open_dir(&dir).map_err(DaemonError::Storage)?
        } else if let Some(ref raw_path) = config.storage.db_path {
            let path = xdg.expand_path(raw_path);
            let is_single_file = matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("db" | "sqlite" | "sqlite3")
            );
            if is_single_file {
                SqliteStorage::open(&path).map_err(DaemonError::Storage)?
            } else {
                SqliteStorage::open_dir(&path).map_err(DaemonError::Storage)?
            }
        } else {
            let dir = xdg.default_db_dir();
            SqliteStorage::open_dir(&dir).map_err(DaemonError::Storage)?
        };
        let initial_sinks = build_log_sinks(&config.logging, &xdg)?;
        let retention = Some(RetentionPolicy {
            max_age_days: config.storage.max_age_days,
            max_messages_per_target: config.storage.max_messages_per_target,
        });

        let storage_worker = StorageWorker::spawn(
            Arc::new(sqlite),
            initial_sinks,
            config.storage.batch_size,
            Duration::from_millis(config.storage.flush_interval_ms),
            retention,
        );

        let event_bus = EventBus::new(DEFAULT_EVENT_BUS_CAPACITY);
        let networks = Arc::new(NetworkManager::new(
            event_bus.clone(),
            storage_worker.handle(),
            connector,
            xdg.clone(),
            config.allow_plaintext_secrets,
        ));

        let auth_token = match &config.ipc.auth_token {
            Some(src) => Some(src.resolve(config.allow_plaintext_secrets).await?),
            None => None,
        };
        let resolved_clients =
            resolve_ipc_clients(&config.ipc.clients, config.allow_plaintext_secrets).await?;

        if config.bouncer.enabled {
            tracing::warn!(
                "bouncer.enabled = true in daemon.toml, but IRCv3 bouncer listener is not yet implemented (scheduled for M5)"
            );
        }

        let (control_tx, control_rx) = mpsc::channel(32);
        let ctx = Arc::new(IpcServerContext::new(
            event_bus,
            Arc::clone(&networks),
            storage_worker.handle(),
            auth_token,
            config.ipc.require_token_on_unix,
            resolved_clients,
            config.ipc.allow_raw_commands,
            false,
            control_tx,
        ));

        let (shutdown_tx, _) = broadcast::channel(8);
        let mut listener_tasks = Vec::new();
        let max_frame_len = config.ipc.max_frame_len;

        // Bind Unix domain socket listener (0600 permissions)
        #[cfg(unix)]
        if let Some(ref sock) = socket_path {
            let listener = bind_unix_socket(sock).map_err(DaemonError::Ipc)?;
            tracing::info!(socket = %sock.display(), "listening on IPC Unix socket");
            let task_ctx = Arc::clone(&ctx);
            let task_shutdown_tx = shutdown_tx.clone();
            let mut accept_shutdown = shutdown_tx.subscribe();
            listener_tasks.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = accept_shutdown.recv() => break,
                        res = listener.accept() => {
                            match res {
                                Ok((stream, _)) => {
                                    let conn = IpcConnection::with_max_frame_len(stream, max_frame_len);
                                    let conn_ctx = Arc::clone(&task_ctx);
                                    let conn_shutdown = task_shutdown_tx.subscribe();
                                    tokio::spawn(serve_connection(conn, conn_ctx, false, conn_shutdown));
                                }
                                Err(e) => {
                                    tracing::warn!(error = %e, "Unix IPC accept failed");
                                }
                            }
                        }
                    }
                }
            }));
        }

        // Bind optional TLS 1.3 TCP listener
        let mut tls_addr = None;
        if let Some(ref listen_addr) = config.ipc.tls_listen {
            let cert_path = xdg.expand_path(
                config
                    .ipc
                    .tls_cert
                    .as_deref()
                    .ok_or_else(|| DaemonError::Config("missing ipc.tls_cert".into()))?,
            );
            let key_path = xdg.expand_path(
                config
                    .ipc
                    .tls_key
                    .as_deref()
                    .ok_or_else(|| DaemonError::Config("missing ipc.tls_key".into()))?,
            );
            let tls_cfg = IpcTlsServerConfig {
                cert_pem: tokio::fs::read(&cert_path).await?,
                key_pem: tokio::fs::read(&key_path).await?,
            };
            let tls_listener: TlsIpcListener = bind_tls(listen_addr, &tls_cfg)
                .await
                .map_err(DaemonError::Ipc)?;
            let bound = tls_listener.local_addr().map_err(DaemonError::Ipc)?;
            tracing::info!(addr = %bound, "listening on IPC TLS 1.3 TCP");
            tls_addr = Some(bound);

            let task_ctx = Arc::clone(&ctx);
            let task_shutdown_tx = shutdown_tx.clone();
            let mut accept_shutdown = shutdown_tx.subscribe();
            listener_tasks.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = accept_shutdown.recv() => break,
                        res = tls_listener.accept_tcp() => {
                            match res {
                                Ok((stream, addr, acceptor)) => {
                                    let conn_ctx = Arc::clone(&task_ctx);
                                    let conn_shutdown = task_shutdown_tx.subscribe();
                                    tokio::spawn(async move {
                                        match TlsIpcListener::handshake(acceptor, stream, max_frame_len).await {
                                            Ok(conn) => {
                                                serve_connection(conn, conn_ctx, true, conn_shutdown).await;
                                            }
                                            Err(e) => {
                                                tracing::warn!(peer = %addr, error = %e, "TLS IPC handshake failed");
                                            }
                                        }
                                    });
                                }
                                Err(e) => {
                                    tracing::warn!(error = %e, "TLS IPC accept failed");
                                }
                            }
                        }
                    }
                }
            }));
        }

        // Spawn auto_connect networks
        networks.start_initial(config.networks).await?;

        Ok(Self {
            options,
            xdg,
            socket_path,
            tls_addr,
            pid_lock,
            ctx,
            storage_worker,
            control_rx,
            shutdown_tx,
            listener_tasks,
        })
    }

    #[must_use]
    pub fn socket_path(&self) -> Option<&Path> {
        self.socket_path.as_deref()
    }

    #[must_use]
    pub fn tls_addr(&self) -> Option<SocketAddr> {
        self.tls_addr
    }

    #[must_use]
    pub fn context(&self) -> Arc<IpcServerContext> {
        Arc::clone(&self.ctx)
    }

    /// Runs the daemon event loop until `SIGTERM`, `SIGINT`, `daemon.shutdown` RPC,
    /// or `--ephemeral` idle exit, then performs ordered graceful shutdown.
    pub async fn run_until_shutdown(mut self) -> Result<(), DaemonError> {
        let ephemeral_task = if self.options.ephemeral {
            let ctx = Arc::clone(&self.ctx);
            let grace = self.options.ephemeral_grace;
            let control_tx = self.ctx.control_tx.clone();
            Some(tokio::spawn(async move {
                run_ephemeral_watcher(ctx, grace, control_tx).await;
            }))
        } else {
            None
        };

        #[cfg(unix)]
        let mut sigterm = if self.options.install_signal_handlers {
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok()
        } else {
            None
        };
        #[cfg(unix)]
        let mut sighup = if self.options.install_signal_handlers {
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok()
        } else {
            None
        };

        let install_ctrl_c = self.options.install_signal_handlers;

        loop {
            tokio::select! {
                maybe_ctrl = self.control_rx.recv() => {
                    match maybe_ctrl {
                        Some(DaemonControl::Reload(reply)) => {
                            let res = self.reload_config().await;
                            let _ = reply.send(res.map_err(|e| e.to_string()));
                        }
                        Some(DaemonControl::Shutdown) | None => {
                            tracing::info!("shutdown requested via IPC/ephemeral watcher");
                            break;
                        }
                    }
                }
                _ = async {
                    if install_ctrl_c {
                        let _ = tokio::signal::ctrl_c().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    tracing::info!("received SIGINT; shutting down");
                    break;
                }
                _ = async {
                    #[cfg(unix)]
                    if let Some(ref mut s) = sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                    #[cfg(not(unix))]
                    std::future::pending::<()>().await;
                } => {
                    tracing::info!("received SIGTERM; shutting down");
                    break;
                }
                _ = async {
                    #[cfg(unix)]
                    if let Some(ref mut s) = sighup {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                    #[cfg(not(unix))]
                    std::future::pending::<()>().await;
                } => {
                    tracing::info!("received SIGHUP; reloading daemon.toml");
                    if let Err(e) = self.reload_config().await {
                        tracing::error!(error = %e, "SIGHUP reload failed");
                    }
                }
            }
        }

        if let Some(ep) = ephemeral_task {
            ep.abort();
        }

        self.graceful_shutdown().await
    }

    async fn reload_config(&self) -> Result<String, DaemonError> {
        let new_cfg = DaemonConfig::load_or_default(&self.options.config_path)?;
        let new_sinks = build_log_sinks(&new_cfg.logging, &self.xdg)?;
        self.ctx.storage.reload_sinks(new_sinks).await;

        let new_token = match &new_cfg.ipc.auth_token {
            Some(src) => Some(src.resolve(new_cfg.allow_plaintext_secrets).await?),
            None => None,
        };
        let new_clients =
            resolve_ipc_clients(&new_cfg.ipc.clients, new_cfg.allow_plaintext_secrets).await?;
        *self.ctx.auth_token.write().await = new_token;
        *self.ctx.require_token_on_unix.write().await = new_cfg.ipc.require_token_on_unix;
        *self.ctx.clients.write().await = new_clients;
        *self.ctx.allow_raw_commands.write().await = new_cfg.ipc.allow_raw_commands;
        *self.ctx.bouncer_enabled.write().await = new_cfg.bouncer.enabled;

        self.ctx
            .networks
            .reconcile(new_cfg.networks, new_cfg.allow_plaintext_secrets)
            .await?;

        Ok("reloaded daemon.toml".into())
    }

    async fn graceful_shutdown(mut self) -> Result<(), DaemonError> {
        // 1. Send QUIT to all connected IRC networks (bounded timeout).
        self.ctx
            .networks
            .shutdown_all(Some("crustyd shutting down".into()), QUIT_SHUTDOWN_TIMEOUT)
            .await;

        // 2. Stop accepting new IPC connections and signal active sessions to close.
        let _ = self.shutdown_tx.send(());
        for handle in self.listener_tasks.drain(..) {
            let _ = tokio::time::timeout(Duration::from_secs(1), handle).await;
        }

        // 3. Drain and flush StorageWorker + all flat-file LogSinks.
        self.storage_worker.shutdown().await?;

        // 4. Unlink Unix socket & PID file.
        self.pid_lock.cleanup();
        Ok(())
    }
}

async fn run_ephemeral_watcher(
    ctx: Arc<IpcServerContext>,
    grace: Duration,
    control_tx: mpsc::Sender<DaemonControl>,
) {
    // Wait until at least one IPC client connects.
    while ctx.active_session_count() == 0 {
        ctx.session_changed.notified().await;
    }

    loop {
        while ctx.active_session_count() > 0 {
            ctx.session_changed.notified().await;
        }
        // Count reached 0; wait for grace period unless a new client reconnects.
        let reconnected = tokio::time::timeout(grace, async {
            while ctx.active_session_count() == 0 {
                ctx.session_changed.notified().await;
            }
        })
        .await
        .is_ok();

        if !reconnected && ctx.active_session_count() == 0 {
            let _ = control_tx.send(DaemonControl::Shutdown).await;
            return;
        }
    }
}

fn build_log_sinks(
    logging: &LoggingConfig,
    xdg: &XdgPaths,
) -> Result<Vec<Arc<dyn LogSink>>, DaemonError> {
    if !logging.flat_files {
        return Ok(Vec::new());
    }
    let dir = logging
        .dir
        .as_deref()
        .map(|p| xdg.expand_path(p))
        .unwrap_or_else(|| xdg.default_log_dir());
    let sink: Arc<dyn LogSink> = match logging.format {
        LogFormat::Text => Arc::new(PlainTextSink::new(dir)),
        LogFormat::Jsonl => Arc::new(JsonlSink::new(dir)),
    };
    Ok(vec![sink])
}

async fn resolve_ipc_clients(
    clients: &[IpcClientConfig],
    allow_plaintext: bool,
) -> Result<Vec<ResolvedIpcClient>, DaemonError> {
    let mut resolved = Vec::with_capacity(clients.len());
    for cfg in clients {
        if cfg.name.trim().is_empty() {
            return Err(DaemonError::Config(
                "[[ipc.clients]] entry must specify a non-empty 'name'".into(),
            ));
        }
        let Some(ref src) = cfg.token else {
            return Err(DaemonError::Config(format!(
                "[[ipc.clients]] '{}' must specify a 'token'",
                cfg.name
            )));
        };
        let token = src.resolve(allow_plaintext).await?;
        resolved.push(ResolvedIpcClient {
            token,
            policy: SessionPolicy::from_config(cfg),
        });
    }
    Ok(resolved)
}
