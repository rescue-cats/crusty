use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crusty_ipc::{
    connect_tls, connect_unix, methods, EventEnvelope, IpcConnection, IpcTlsClientConfig,
    IpcTlsVerifyMode, RequestId, RpcRequest, RpcResponse, SessionHelloParams, SessionHelloResult,
    SubscriptionFilter, WireFrame, PROTOCOL_VERSION,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::config::{TuiConfig, XdgTuiPaths};
use crate::error::TuiError;

const RPC_TIMEOUT: Duration = Duration::from_secs(10);
const AUTO_SPAWN_WAIT: Duration = Duration::from_secs(3);

/// Parsed IPC endpoint (`unix://...` or `tls://host:port`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    Unix(PathBuf),
    Tls { host: String, port: u16 },
}

impl Endpoint {
    /// Parses an endpoint URI (`unix:///path/to.sock` or `tls://host:port`).
    pub fn parse(raw: &str, xdg: &XdgTuiPaths) -> Result<Self, TuiError> {
        let expanded = xdg.expand_path(raw.trim());
        if let Some(path) = expanded.strip_prefix("unix://") {
            if path.is_empty() {
                return Err(TuiError::Endpoint {
                    endpoint: raw.into(),
                    reason: "empty unix socket path".into(),
                });
            }
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        if let Some(host_port) = expanded.strip_prefix("tls://") {
            let (host, port_str) =
                host_port
                    .rsplit_once(':')
                    .ok_or_else(|| TuiError::Endpoint {
                        endpoint: raw.into(),
                        reason: "expected tls://host:port".into(),
                    })?;
            let port = port_str.parse::<u16>().map_err(|_| TuiError::Endpoint {
                endpoint: raw.into(),
                reason: format!("invalid port '{port_str}'"),
            })?;
            if host.is_empty() {
                return Err(TuiError::Endpoint {
                    endpoint: raw.into(),
                    reason: "empty host".into(),
                });
            }
            return Ok(Self::Tls {
                host: host.to_string(),
                port,
            });
        }
        // Treat bare filesystem path as Unix socket for ergonomics
        if expanded.starts_with('/') || expanded.starts_with("./") {
            return Ok(Self::Unix(PathBuf::from(expanded)));
        }
        Err(TuiError::Endpoint {
            endpoint: raw.into(),
            reason: "expected unix://<path> or tls://<host>:<port>".into(),
        })
    }
}

/// Async JSON-RPC 2.0 + push-event client for `crustyd`.
#[derive(Clone)]
pub struct IpcClient {
    req_tx: mpsc::Sender<RpcRequest>,
    pending: Arc<Mutex<BTreeMap<i64, oneshot::Sender<RpcResponse>>>>,
    next_id: Arc<AtomicI64>,
}

impl IpcClient {
    /// Wraps any connected [`IpcConnection`], runs `session.hello`, and spawns the
    /// background multiplexer separating RPC responses from push [`EventEnvelope`]s.
    pub async fn from_connection<S>(
        conn: IpcConnection<S>,
        client_name: &str,
        token: Option<String>,
        subscriptions: Option<SubscriptionFilter>,
    ) -> Result<(Self, SessionHelloResult, mpsc::Receiver<EventEnvelope>), TuiError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (req_tx, mut req_rx) = mpsc::channel::<RpcRequest>(128);
        let (event_tx, event_rx) = mpsc::channel::<EventEnvelope>(1024);
        let pending: Arc<Mutex<BTreeMap<i64, oneshot::Sender<RpcResponse>>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let task_pending = Arc::clone(&pending);

        tokio::spawn(async move {
            let mut conn = conn;
            loop {
                tokio::select! {
                    maybe_req = req_rx.recv() => {
                        match maybe_req {
                            Some(req) => {
                                if conn.send_request(req).await.is_err() {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    frame_res = conn.read_frame() => {
                        match frame_res {
                            Ok(Some(WireFrame::Response(resp))) => {
                                if let RequestId::Int(id) = resp.id {
                                    if let Some(tx) = task_pending.lock().await.remove(&id) {
                                        let _ = tx.send(resp);
                                    }
                                }
                            }
                            Ok(Some(WireFrame::Notification(notif))) if notif.method == methods::EVENT_PUSH => {
                                if let Ok(env) = serde_json::from_value::<EventEnvelope>(notif.params) {
                                    // Non-blocking try_send prevents a burst of push events from
                                    // deadlocking concurrent RPC responses on the same multiplexer.
                                    if let Err(mpsc::error::TrySendError::Full(_)) = event_tx.try_send(env) {
                                        tracing::warn!("TUI event channel full; dropping push event");
                                    }
                                }
                            }
                            Ok(Some(_)) => {}
                            Ok(None) | Err(_) => break,
                        }
                    }
                }
            }
            task_pending.lock().await.clear();
        });

        let client = Self {
            req_tx,
            pending,
            next_id: Arc::new(AtomicI64::new(1)),
        };

        let hello: SessionHelloResult = client
            .call(
                methods::SESSION_HELLO,
                &SessionHelloParams {
                    protocol_version: PROTOCOL_VERSION.into(),
                    client_name: client_name.into(),
                    token,
                    subscriptions,
                },
            )
            .await?;

        Ok((client, hello, event_rx))
    }

    /// Connects to `crustyd` over Unix socket (auto-spawning ephemeral `crustyd` if absent
    /// and `auto_spawn = true`) or remote TLS 1.3 TCP.
    pub async fn connect_or_spawn(
        cfg: &TuiConfig,
        xdg: &XdgTuiPaths,
        endpoint_override: Option<&str>,
        persist: bool,
        client_name: &str,
    ) -> Result<(Self, SessionHelloResult, mpsc::Receiver<EventEnvelope>), TuiError> {
        let endpoint = match endpoint_override.or(cfg.connection.endpoint.as_deref()) {
            Some(raw) => Endpoint::parse(raw, xdg)?,
            None => Endpoint::Unix(xdg.default_socket_path()),
        };

        let token = match &cfg.connection.token {
            Some(src) => Some(src.resolve(cfg.allow_plaintext_secrets).await?),
            None => None,
        };

        match endpoint {
            Endpoint::Unix(sock_path) => {
                let conn = match connect_unix(&sock_path).await {
                    Ok(c) => c,
                    Err(_) if cfg.connection.auto_spawn => {
                        let mut child =
                            spawn_local_daemon(&cfg.connection.daemon_bin, &sock_path, persist)
                                .await?;
                        wait_for_unix_socket(&sock_path, AUTO_SPAWN_WAIT, &mut child).await?
                    }
                    Err(e) => return Err(TuiError::Ipc(e)),
                };
                Self::from_connection(conn, client_name, token, None).await
            }
            Endpoint::Tls { host, port } => {
                let verify_mode = if cfg.connection.tls_pinned_sha256.is_empty() {
                    IpcTlsVerifyMode::WebPkiAndNative
                } else {
                    let mut pins = Vec::with_capacity(cfg.connection.tls_pinned_sha256.len());
                    for hex in &cfg.connection.tls_pinned_sha256 {
                        pins.push(parse_sha256_hex(hex)?);
                    }
                    IpcTlsVerifyMode::PinnedSha256(pins)
                };
                let conn = connect_tls(&host, port, &IpcTlsClientConfig { verify_mode }).await?;
                Self::from_connection(conn, client_name, token, None).await
            }
        }
    }

    /// Sends a typed JSON-RPC 2.0 request and awaits the typed result.
    pub async fn call<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<R, TuiError> {
        let val = serde_json::to_value(params).map_err(|e| TuiError::Command(e.to_string()))?;
        let res = self.call_raw(method, val).await?;
        serde_json::from_value(res).map_err(|e| TuiError::Ipc(crusty_ipc::IpcError::Json(e)))
    }

    /// Sends a JSON-RPC 2.0 request with raw JSON params and returns the result JSON value.
    pub async fn call_raw(&self, method: &str, params: Value) -> Result<Value, TuiError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        let req = RpcRequest::new(id, method, params);
        if self.req_tx.send(req).await.is_err() {
            self.pending.lock().await.remove(&id);
            return Err(TuiError::Ipc(crusty_ipc::IpcError::Io(
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "IPC connection closed"),
            )));
        }

        let resp = match tokio::time::timeout(RPC_TIMEOUT, rx).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(_)) => {
                self.pending.lock().await.remove(&id);
                return Err(TuiError::Ipc(crusty_ipc::IpcError::Io(
                    std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "IPC connection closed before response",
                    ),
                )));
            }
            Err(_) => {
                self.pending.lock().await.remove(&id);
                return Err(TuiError::Ipc(crusty_ipc::IpcError::Io(
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("RPC '{method}' timed out"),
                    ),
                )));
            }
        };

        if let Some(err) = resp.error {
            return Err(TuiError::Rpc(err));
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }
}

async fn spawn_local_daemon(
    daemon_bin: &str,
    sock_path: &std::path::Path,
    persist: bool,
) -> Result<tokio::process::Child, TuiError> {
    let mut cmd = tokio::process::Command::new(daemon_bin);
    cmd.arg("--socket").arg(sock_path);
    if !persist {
        cmd.arg("--ephemeral");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    cmd.spawn()
        .map_err(|e| TuiError::SpawnDaemon(format!("could not spawn '{daemon_bin}': {e}")))
}

async fn read_child_stderr(child: &mut tokio::process::Child) -> String {
    let Some(mut stderr) = child.stderr.take() else {
        return String::new();
    };
    let mut buf = Vec::with_capacity(1024);
    let _ = tokio::time::timeout(Duration::from_millis(200), stderr.read_to_end(&mut buf)).await;
    String::from_utf8_lossy(&buf).trim().to_string()
}

async fn wait_for_unix_socket(
    sock_path: &std::path::Path,
    timeout: Duration,
    child: &mut tokio::process::Child,
) -> Result<IpcConnection<tokio::net::UnixStream>, TuiError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match connect_unix(sock_path).await {
            Ok(conn) => return Ok(conn),
            Err(e) => {
                if let Ok(Some(status)) = child.try_wait() {
                    let stderr = read_child_stderr(child).await;
                    let detail = if stderr.is_empty() {
                        format!("crustyd exited early with {status}")
                    } else {
                        format!("crustyd exited early with {status}: {stderr}")
                    };
                    return Err(TuiError::SpawnDaemon(detail));
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(TuiError::SpawnDaemon(format!(
                        "timed out waiting for crustyd socket '{}': {e}",
                        sock_path.display()
                    )));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

fn parse_sha256_hex(input: &str) -> Result<[u8; 32], TuiError> {
    let cleaned: String = input
        .chars()
        .filter(|c| *c != ':' && !c.is_whitespace())
        .collect();
    if cleaned.len() != 64 {
        return Err(TuiError::Config(format!(
            "invalid SHA-256 fingerprint length (expected 64 hex chars, got {})",
            cleaned.len()
        )));
    }
    let mut out = [0u8; 32];
    for (idx, chunk) in cleaned.as_bytes().chunks_exact(2).enumerate() {
        let s = std::str::from_utf8(chunk)
            .map_err(|_| TuiError::Config("invalid UTF-8 in SHA-256".into()))?;
        out[idx] = u8::from_str_radix(s, 16)
            .map_err(|_| TuiError::Config(format!("invalid hex byte '{s}'")))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unix_and_tls_endpoints() {
        let xdg = XdgTuiPaths {
            config_dir: PathBuf::from("/cfg/crusty"),
            runtime_dir: PathBuf::from("/run/crusty"),
        };
        assert_eq!(
            Endpoint::parse("unix://$XDG_RUNTIME_DIR/crusty/crustyd.sock", &xdg).unwrap(),
            Endpoint::Unix(PathBuf::from("/run/crusty/crustyd.sock"))
        );
        assert_eq!(
            Endpoint::parse("tls://bouncer.example.com:6698", &xdg).unwrap(),
            Endpoint::Tls {
                host: "bouncer.example.com".into(),
                port: 6698,
            }
        );
        assert!(Endpoint::parse("http://bad", &xdg).is_err());
    }
}
