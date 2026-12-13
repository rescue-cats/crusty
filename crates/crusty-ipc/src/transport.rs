use std::path::Path;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, RootCertStore, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::io::{split, AsyncRead, AsyncWrite, DuplexStream, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};

use crate::codec::{NdjsonReader, NdjsonWriter, DEFAULT_MAX_FRAME_LEN};
use crate::dto::{methods, EventEnvelope};
use crate::error::{IpcError, RpcError};
use crate::rpc::{RequestId, RpcNotification, RpcRequest, RpcResponse, WireFrame};

/// High-level bidirectional NDJSON JSON-RPC 2.0 connection over any async stream.
pub struct IpcConnection<S: AsyncRead + AsyncWrite + Unpin> {
    reader: NdjsonReader<ReadHalf<S>>,
    writer: NdjsonWriter<WriteHalf<S>>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> IpcConnection<S> {
    #[must_use]
    pub fn new(stream: S) -> Self {
        Self::with_max_frame_len(stream, DEFAULT_MAX_FRAME_LEN)
    }

    #[must_use]
    pub fn with_max_frame_len(stream: S, max_frame_len: usize) -> Self {
        let (r, w) = split(stream);
        Self {
            reader: NdjsonReader::with_max_len(r, max_frame_len),
            writer: NdjsonWriter::with_max_len(w, max_frame_len),
        }
    }

    pub async fn read_frame(&mut self) -> Result<Option<WireFrame>, IpcError> {
        self.reader.read_frame().await
    }

    pub async fn send_frame(&mut self, frame: &WireFrame) -> Result<(), IpcError> {
        self.writer.write_frame(frame).await
    }

    pub async fn send_request(&mut self, req: RpcRequest) -> Result<(), IpcError> {
        self.send_frame(&WireFrame::Request(req)).await
    }

    pub async fn send_response(&mut self, resp: RpcResponse) -> Result<(), IpcError> {
        self.send_frame(&WireFrame::Response(resp)).await
    }

    pub async fn send_error(&mut self, id: RequestId, err: RpcError) -> Result<(), IpcError> {
        self.send_response(RpcResponse::err(id, err)).await
    }

    pub async fn send_notification(&mut self, notif: RpcNotification) -> Result<(), IpcError> {
        self.send_frame(&WireFrame::Notification(notif)).await
    }

    pub async fn send_event(&mut self, event: &EventEnvelope) -> Result<(), IpcError> {
        let notif = RpcNotification::typed(methods::EVENT_PUSH, event)?;
        self.send_notification(notif).await
    }
}

/// Creates a connected pair of in-memory IPC endpoints (`tokio::io::duplex`).
#[must_use]
pub fn in_memory_pair(
    buffer_size: usize,
) -> (IpcConnection<DuplexStream>, IpcConnection<DuplexStream>) {
    let (a, b) = tokio::io::duplex(buffer_size);
    (IpcConnection::new(a), IpcConnection::new(b))
}

/// Binds a Unix domain socket listener at `path` and enforces `0700` parent dir + `0600` socket permissions.
#[cfg(unix)]
pub fn bind_unix_socket(path: impl AsRef<Path>) -> Result<UnixListener, IpcError> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
            // Restrict parent directory to owner-only before bind() to close any TOCTOU window.
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_socket() {
            std::fs::remove_file(path)?;
        } else {
            return Err(IpcError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!(
                    "refusing to overwrite non-socket file at '{}'",
                    path.display()
                ),
            )));
        }
    }

    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Connects to a local `crustyd` Unix domain socket.
#[cfg(unix)]
pub async fn connect_unix(path: impl AsRef<Path>) -> Result<IpcConnection<UnixStream>, IpcError> {
    let stream = UnixStream::connect(path).await?;
    Ok(IpcConnection::new(stream))
}

/// Server-side TLS 1.3 configuration for optional remote IPC over TCP.
#[derive(Clone)]
pub struct IpcTlsServerConfig {
    pub cert_pem: Vec<u8>,
    pub key_pem: Vec<u8>,
}

impl std::fmt::Debug for IpcTlsServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IpcTlsServerConfig")
            .field("cert_pem", &format!("<{} bytes>", self.cert_pem.len()))
            .field("key_pem", &"<redacted>")
            .finish()
    }
}

/// Client-side certificate verification mode for remote TLS IPC.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum IpcTlsVerifyMode {
    #[default]
    WebPkiAndNative,
    PinnedSha256(Vec<[u8; 32]>),
}

/// Client-side TLS 1.3 configuration for optional remote IPC over TCP.
#[derive(Debug, Clone, Default)]
pub struct IpcTlsClientConfig {
    pub verify_mode: IpcTlsVerifyMode,
}

/// TLS 1.3 TCP listener for remote `crusty-ipc` clients.
pub struct TlsIpcListener {
    tcp: TcpListener,
    acceptor: TlsAcceptor,
}

const TLS_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

impl TlsIpcListener {
    pub fn local_addr(&self) -> Result<std::net::SocketAddr, IpcError> {
        Ok(self.tcp.local_addr()?)
    }

    /// Accepts a raw TCP connection and returns a clone of the [`TlsAcceptor`] so callers
    /// can spawn the TLS handshake off the accept loop (preventing slow-handshake DoS).
    pub async fn accept_tcp(
        &self,
    ) -> Result<(TcpStream, std::net::SocketAddr, TlsAcceptor), IpcError> {
        let (stream, addr) = self.tcp.accept().await?;
        let _ = stream.set_nodelay(true);
        Ok((stream, addr, self.acceptor.clone()))
    }

    /// Completes the TLS 1.3 server handshake with a bounded timeout and `max_frame_len`.
    pub async fn handshake(
        acceptor: TlsAcceptor,
        stream: TcpStream,
        max_frame_len: usize,
    ) -> Result<IpcConnection<TlsStream<TcpStream>>, IpcError> {
        let tls = tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream))
            .await
            .map_err(|_| IpcError::Tls("TLS IPC handshake timed out".into()))?
            .map_err(|e| IpcError::Tls(e.to_string()))?;
        Ok(IpcConnection::with_max_frame_len(
            TlsStream::Server(tls),
            max_frame_len,
        ))
    }

    pub async fn accept(
        &self,
    ) -> Result<(IpcConnection<TlsStream<TcpStream>>, std::net::SocketAddr), IpcError> {
        let (stream, addr, acceptor) = self.accept_tcp().await?;
        let conn = Self::handshake(acceptor, stream, DEFAULT_MAX_FRAME_LEN).await?;
        Ok((conn, addr))
    }
}

/// Binds a TLS 1.3 TCP IPC listener on `addr`.
pub async fn bind_tls(addr: &str, cfg: &IpcTlsServerConfig) -> Result<TlsIpcListener, IpcError> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cfg.cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| IpcError::Tls(format!("invalid server cert PEM: {e}")))?;
    if certs.is_empty() {
        return Err(IpcError::Tls(
            "server cert PEM contained no certificates".into(),
        ));
    }
    let key: PrivateKeyDer<'static> = PrivateKeyDer::from_pem_slice(&cfg.key_pem)
        .map_err(|e| IpcError::Tls(format!("invalid server key PEM: {e}")))?;

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| IpcError::Tls(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| IpcError::Tls(e.to_string()))?;

    let tcp = TcpListener::bind(addr).await?;
    Ok(TlsIpcListener {
        tcp,
        acceptor: TlsAcceptor::from(Arc::new(server_cfg)),
    })
}

/// Connects to a remote `crustyd` TLS 1.3 IPC endpoint.
pub async fn connect_tls(
    host: &str,
    port: u16,
    cfg: &IpcTlsClientConfig,
) -> Result<IpcConnection<TlsStream<TcpStream>>, IpcError> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| IpcError::Tls(e.to_string()))?;

    let client_cfg = match &cfg.verify_mode {
        IpcTlsVerifyMode::WebPkiAndNative => {
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let native = rustls_native_certs::load_native_certs();
            for cert in native.certs {
                let _ = roots.add(cert);
            }
            builder.with_root_certificates(roots).with_no_client_auth()
        }
        IpcTlsVerifyMode::PinnedSha256(pins) => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedVerifier {
                pins: pins.clone(),
                provider,
            }))
            .with_no_client_auth(),
    };

    let tcp = TcpStream::connect((host, port)).await?;
    let connector = TlsConnector::from(Arc::new(client_cfg));
    let server_name = ServerName::try_from(host.to_string())
        .map_err(|_| IpcError::Tls(format!("invalid server name: {host}")))?;
    let tls = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| IpcError::Tls(e.to_string()))?;
    Ok(IpcConnection::new(TlsStream::Client(tls)))
}

#[derive(Debug)]
struct PinnedVerifier {
    pins: Vec<[u8; 32]>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let digest: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if self.pins.iter().any(|p| p == &digest) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "IPC server certificate SHA-256 fingerprint mismatch".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::dto::{
        IpcEvent, MessageSendParams, MessageSendResult, SessionHelloParams, SessionHelloResult,
        PROTOCOL_VERSION,
    };

    #[tokio::test]
    async fn in_memory_duplex_hello_send_and_event_round_trip() {
        let (mut client, mut server) = in_memory_pair(8192);

        let server_task = tokio::spawn(async move {
            let Some(WireFrame::Request(req)) = server.read_frame().await.unwrap() else {
                panic!("expected session.hello request");
            };
            assert_eq!(req.method, methods::SESSION_HELLO);
            let params: SessionHelloParams = serde_json::from_value(req.params).unwrap();
            assert_eq!(params.protocol_version, PROTOCOL_VERSION);

            server
                .send_response(
                    RpcResponse::ok(
                        req.id,
                        &SessionHelloResult {
                            server_version: "0.1.0".into(),
                            protocol_version: PROTOCOL_VERSION.into(),
                            session_id: "sess-1".into(),
                            last_seq: 0,
                        },
                    )
                    .unwrap(),
                )
                .await
                .unwrap();

            let Some(WireFrame::Request(req2)) = server.read_frame().await.unwrap() else {
                panic!("expected message.send");
            };
            let send_p: MessageSendParams = serde_json::from_value(req2.params).unwrap();
            assert_eq!(send_p.text, "hello ipc");

            server
                .send_response(
                    RpcResponse::ok(
                        req2.id,
                        &MessageSendResult {
                            msgid: Some("m-42".into()),
                        },
                    )
                    .unwrap(),
                )
                .await
                .unwrap();

            server
                .send_event(&EventEnvelope {
                    seq: 1,
                    ts: "2026-12-11T19:00:00Z".into(),
                    event: IpcEvent::MessageReceived {
                        network: send_p.network,
                        target: send_p.target,
                        sender: Some("alice".into()),
                        sender_mask: None,
                        account: None,
                        kind: "privmsg".into(),
                        text: send_p.text,
                        msgid: Some("m-42".into()),
                        server_time: None,
                        tags: BTreeMap::new(),
                        is_highlight: false,
                        is_echo: true,
                    },
                })
                .await
                .unwrap();
        });

        client
            .send_request(
                RpcRequest::typed(
                    1i64,
                    methods::SESSION_HELLO,
                    &SessionHelloParams {
                        protocol_version: PROTOCOL_VERSION.into(),
                        client_name: "crusty-tui".into(),
                        token: None,
                        subscriptions: None,
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let Some(WireFrame::Response(hello_resp)) = client.read_frame().await.unwrap() else {
            panic!("expected hello response");
        };
        assert!(hello_resp.error.is_none());

        client
            .send_request(
                RpcRequest::typed(
                    2i64,
                    methods::MESSAGE_SEND,
                    &MessageSendParams {
                        network: "libera".into(),
                        target: "#rust".into(),
                        text: "hello ipc".into(),
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let Some(WireFrame::Response(send_resp)) = client.read_frame().await.unwrap() else {
            panic!("expected send response");
        };
        assert!(send_resp.error.is_none());

        let Some(WireFrame::Notification(ev_notif)) = client.read_frame().await.unwrap() else {
            panic!("expected event notification");
        };
        assert_eq!(ev_notif.method, methods::EVENT_PUSH);
        let env: EventEnvelope = serde_json::from_value(ev_notif.params).unwrap();
        assert_eq!(env.seq, 1);

        server_task.await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_socket_enforces_0600_and_round_trips() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let sock_path = dir.path().join("crustyd.sock");

        let listener = bind_unix_socket(&sock_path).unwrap();
        let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut conn = IpcConnection::new(stream);
            let Some(WireFrame::Request(req)) = conn.read_frame().await.unwrap() else {
                panic!("expected request");
            };
            conn.send_response(RpcResponse::ok(req.id, &"pong").unwrap())
                .await
                .unwrap();
        });

        let mut client = connect_unix(&sock_path).await.unwrap();
        client
            .send_request(RpcRequest::new(
                1i64,
                methods::SESSION_PING,
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        let Some(WireFrame::Response(resp)) = client.read_frame().await.unwrap() else {
            panic!("expected response");
        };
        assert_eq!(resp.result, Some(serde_json::json!("pong")));
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn tls13_tcp_pinned_round_trip_and_mismatch_rejection() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let pin: [u8; 32] = Sha256::digest(cert.cert.der().as_ref()).into();

        let srv_cfg = IpcTlsServerConfig {
            cert_pem: cert.cert.pem().into_bytes(),
            key_pem: cert.key_pair.serialize_pem().into_bytes(),
        };
        let listener = bind_tls("127.0.0.1:0", &srv_cfg).await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            // 1. Mismatched pin connection attempt (TLS handshake fails)
            let _ = listener.accept().await;
            // 2. Valid pinned connection
            let (mut conn, _) = listener.accept().await.unwrap();
            let Some(WireFrame::Request(req)) = conn.read_frame().await.unwrap() else {
                panic!("expected ping");
            };
            conn.send_response(RpcResponse::ok(req.id, &"tls-ok").unwrap())
                .await
                .unwrap();
        });

        // Mismatched pin fails
        let bad = connect_tls(
            "127.0.0.1",
            addr.port(),
            &IpcTlsClientConfig {
                verify_mode: IpcTlsVerifyMode::PinnedSha256(vec![[0u8; 32]]),
            },
        )
        .await;
        assert!(matches!(bad, Err(IpcError::Tls(_))));

        // Matching pin succeeds
        let mut good = connect_tls(
            "127.0.0.1",
            addr.port(),
            &IpcTlsClientConfig {
                verify_mode: IpcTlsVerifyMode::PinnedSha256(vec![pin]),
            },
        )
        .await
        .unwrap();
        good.send_request(RpcRequest::new(
            7i64,
            methods::SESSION_PING,
            serde_json::json!({}),
        ))
        .await
        .unwrap();
        let Some(WireFrame::Response(resp)) = good.read_frame().await.unwrap() else {
            panic!("expected response");
        };
        assert_eq!(resp.result, Some(serde_json::json!("tls-ok")));
        srv.await.unwrap();
    }
}
