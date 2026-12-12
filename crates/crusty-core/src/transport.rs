use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, RootCertStore, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::error::{ParseError, TransportError};
use crate::wire::{Message, MAX_INCOMING_FRAME_LEN};

/// TLS certificate verification strategy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TlsVerifyMode {
    /// Verify against WebPKI + OS native root certificates (default).
    #[default]
    WebPkiAndNative,
    /// Verify that the leaf server certificate matches one of these SHA-256 fingerprints.
    PinnedSha256(Vec<[u8; 32]>),
    /// Skip certificate verification (explicitly opt-in for local dev/self-signed servers).
    DangerSkipVerify,
}

/// TLS configuration for an IRC connection.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct TlsConfig {
    pub verify_mode: TlsVerifyMode,
    /// Optional PEM-encoded client certificate chain (for mTLS / SASL `EXTERNAL`).
    pub client_cert_pem: Option<Vec<u8>>,
    /// Optional PEM-encoded client private key (for mTLS / SASL `EXTERNAL`).
    pub client_key_pem: Option<Vec<u8>>,
}

impl std::fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsConfig")
            .field("verify_mode", &self.verify_mode)
            .field(
                "client_cert_pem",
                &self
                    .client_cert_pem
                    .as_ref()
                    .map(|v| format!("<{} bytes>", v.len())),
            )
            .field(
                "client_key_pem",
                &self.client_key_pem.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// SOCKS5 proxy configuration (RFC 1928 / RFC 1929) with remote DNS resolution.
#[derive(Clone, PartialEq, Eq)]
pub struct Socks5Config {
    /// Proxy `host:port` (e.g., `127.0.0.1:9050`).
    pub proxy_addr: String,
    /// Optional `(username, password)` for RFC 1929 authentication.
    pub auth: Option<(String, String)>,
}

impl std::fmt::Debug for Socks5Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Socks5Config")
            .field("proxy_addr", &self.proxy_addr)
            .field(
                "auth",
                &self.auth.as_ref().map(|(u, _)| (u.as_str(), "<redacted>")),
            )
            .finish()
    }
}

/// Full transport configuration for connecting to an upstream IRC server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportConfig {
    pub host: String,
    pub port: u16,
    /// `Some(TlsConfig)` enables TLS; `None` connects over plaintext TCP.
    pub tls: Option<TlsConfig>,
    pub socks5: Option<Socks5Config>,
}

/// Type-erased async stream supporting TCP, TLS, SOCKS5, and in-memory duplex streams.
pub trait AsyncIrcStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncIrcStream for T {}

/// Boxed [`AsyncIrcStream`].
pub struct BoxedStream(Pin<Box<dyn AsyncIrcStream>>);

impl BoxedStream {
    #[must_use]
    pub fn new<S: AsyncIrcStream + 'static>(stream: S) -> Self {
        Self(Box::pin(stream))
    }
}

impl AsyncRead for BoxedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.0.as_mut().poll_read(cx, buf)
    }
}

impl AsyncWrite for BoxedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.0.as_mut().poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.0.as_mut().poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.0.as_mut().poll_shutdown(cx)
    }
}

const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Establishes an IRC transport stream (Plain TCP, TLS, SOCKS5, or TLS-over-SOCKS5).
pub async fn connect(config: &TransportConfig) -> Result<BoxedStream, TransportError> {
    tokio::time::timeout(CONNECT_TIMEOUT, connect_inner(config))
        .await
        .map_err(|_| {
            TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "connection to {}:{} timed out after {}s",
                    config.host,
                    config.port,
                    CONNECT_TIMEOUT.as_secs()
                ),
            ))
        })?
}

async fn connect_inner(config: &TransportConfig) -> Result<BoxedStream, TransportError> {
    let tcp = if let Some(ref socks) = config.socks5 {
        let mut stream = TcpStream::connect(&socks.proxy_addr).await?;
        socks5_handshake(&mut stream, &config.host, config.port, socks.auth.as_ref()).await?;
        stream
    } else {
        TcpStream::connect((config.host.as_str(), config.port)).await?
    };

    let _ = tcp.set_nodelay(true);

    if let Some(ref tls_cfg) = config.tls {
        let client_config = build_tls_client_config(tls_cfg)?;
        let connector = TlsConnector::from(Arc::new(client_config));
        let server_name = ServerName::try_from(config.host.clone())
            .map_err(|_| TransportError::InvalidServerName(config.host.clone()))?;
        let tls_stream = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| TransportError::TlsVerify(e.to_string()))?;
        Ok(BoxedStream::new(tls_stream))
    } else {
        Ok(BoxedStream::new(tcp))
    }
}

/// Performs an RFC 1928 SOCKS5 CONNECT handshake with remote DNS resolution (`ATYP = 0x03`).
/// Generic over any `AsyncRead + AsyncWrite` so it can be unit-tested over `tokio::io::duplex`.
pub async fn socks5_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    target_host: &str,
    target_port: u16,
    auth: Option<&(String, String)>,
) -> Result<(), TransportError> {
    if target_host.is_empty() || target_host.len() > 255 {
        return Err(TransportError::Socks5(format!(
            "invalid SOCKS5 target host length: {}",
            target_host.len()
        )));
    }

    // 1. Greeting: version 5 + auth methods
    let greeting: Vec<u8> = if auth.is_some() {
        vec![0x05, 0x02, 0x00, 0x02]
    } else {
        vec![0x05, 0x01, 0x00]
    };
    stream.write_all(&greeting).await?;

    let mut method_resp = [0u8; 2];
    stream.read_exact(&mut method_resp).await?;
    if method_resp[0] != 0x05 {
        return Err(TransportError::Socks5(format!(
            "unexpected SOCKS version: {}",
            method_resp[0]
        )));
    }

    match method_resp[1] {
        0x00 => {}
        0x02 => {
            let (user, pass) = auth.ok_or_else(|| {
                TransportError::Socks5("proxy requested username/password auth".into())
            })?;
            if user.len() > 255 || pass.len() > 255 {
                return Err(TransportError::Socks5(
                    "SOCKS5 credentials exceed 255 bytes".into(),
                ));
            }
            let mut auth_req = Vec::with_capacity(3 + user.len() + pass.len());
            auth_req.push(0x01); // RFC 1929 subnegotiation version
            auth_req.push(user.len() as u8);
            auth_req.extend_from_slice(user.as_bytes());
            auth_req.push(pass.len() as u8);
            auth_req.extend_from_slice(pass.as_bytes());
            stream.write_all(&auth_req).await?;

            let mut auth_resp = [0u8; 2];
            stream.read_exact(&mut auth_resp).await?;
            if auth_resp[1] != 0x00 {
                return Err(TransportError::Socks5(
                    "SOCKS5 username/password authentication rejected".into(),
                ));
            }
        }
        0xFF => {
            return Err(TransportError::Socks5(
                "no acceptable SOCKS5 authentication method".into(),
            ));
        }
        other => {
            return Err(TransportError::Socks5(format!(
                "unsupported SOCKS5 auth method: 0x{other:02x}"
            )));
        }
    }

    // 2. CONNECT request using ATYP = 0x03 (domain name) for remote DNS resolution
    let mut req = Vec::with_capacity(7 + target_host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, target_host.len() as u8]);
    req.extend_from_slice(target_host.as_bytes());
    req.extend_from_slice(&target_port.to_be_bytes());
    stream.write_all(&req).await?;

    // 3. Parse CONNECT reply
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await?;
    if header[0] != 0x05 {
        return Err(TransportError::Socks5(format!(
            "unexpected SOCKS5 reply version: {}",
            header[0]
        )));
    }
    if header[1] != 0x00 {
        return Err(TransportError::Socks5(format!(
            "SOCKS5 CONNECT failed with reply code 0x{:02x}",
            header[1]
        )));
    }

    // Consume BND.ADDR + BND.PORT
    match header[3] {
        0x01 => {
            let mut skip = [0u8; 6]; // IPv4 (4) + port (2)
            stream.read_exact(&mut skip).await?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            let mut skip = vec![0u8; usize::from(len[0]) + 2];
            stream.read_exact(&mut skip).await?;
        }
        0x04 => {
            let mut skip = [0u8; 18]; // IPv6 (16) + port (2)
            stream.read_exact(&mut skip).await?;
        }
        other => {
            return Err(TransportError::Socks5(format!(
                "unknown SOCKS5 ATYP in reply: 0x{other:02x}"
            )));
        }
    }

    Ok(())
}

/// Builds a `rustls::ClientConfig` according to [`TlsConfig`].
pub fn build_tls_client_config(cfg: &TlsConfig) -> Result<rustls::ClientConfig, TransportError> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| TransportError::TlsConfig(e.to_string()))?;

    let wants_client_auth = match (&cfg.client_cert_pem, &cfg.client_key_pem) {
        (Some(cert_pem), Some(key_pem)) => {
            let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| TransportError::TlsConfig(format!("invalid client cert PEM: {e}")))?;
            if certs.is_empty() {
                return Err(TransportError::TlsConfig(
                    "client_cert_pem contained no certificates".into(),
                ));
            }
            let key: PrivateKeyDer<'static> = PrivateKeyDer::from_pem_slice(key_pem)
                .map_err(|e| TransportError::TlsConfig(format!("invalid client key PEM: {e}")))?;
            Some((certs, key))
        }
        (None, None) => None,
        _ => {
            return Err(TransportError::TlsConfig(
                "both client_cert_pem and client_key_pem must be provided for mTLS".into(),
            ));
        }
    };

    let config = match &cfg.verify_mode {
        TlsVerifyMode::WebPkiAndNative => {
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let native = rustls_native_certs::load_native_certs();
            for cert in native.certs {
                let _ = roots.add(cert);
            }
            let with_roots = builder.with_root_certificates(roots);
            match wants_client_auth {
                Some((certs, key)) => with_roots
                    .with_client_auth_cert(certs, key)
                    .map_err(|e| TransportError::TlsConfig(e.to_string()))?,
                None => with_roots.with_no_client_auth(),
            }
        }
        TlsVerifyMode::PinnedSha256(pins) => {
            let verifier = Arc::new(PinnedFingerprintVerifier {
                pins: pins.clone(),
                provider,
            });
            let with_custom = builder
                .dangerous()
                .with_custom_certificate_verifier(verifier);
            match wants_client_auth {
                Some((certs, key)) => with_custom
                    .with_client_auth_cert(certs, key)
                    .map_err(|e| TransportError::TlsConfig(e.to_string()))?,
                None => with_custom.with_no_client_auth(),
            }
        }
        TlsVerifyMode::DangerSkipVerify => {
            let verifier = Arc::new(NoOpVerifier { provider });
            let with_custom = builder
                .dangerous()
                .with_custom_certificate_verifier(verifier);
            match wants_client_auth {
                Some((certs, key)) => with_custom
                    .with_client_auth_cert(certs, key)
                    .map_err(|e| TransportError::TlsConfig(e.to_string()))?,
                None => with_custom.with_no_client_auth(),
            }
        }
    };

    Ok(config)
}

#[derive(Debug)]
struct PinnedFingerprintVerifier {
    pins: Vec<[u8; 32]>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedFingerprintVerifier {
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
                "server certificate SHA-256 fingerprint did not match any pinned value".into(),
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

#[derive(Debug)]
struct NoOpVerifier {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for NoOpVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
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

/// Bounded IRC line reader preventing OOM on untrusted/unterminated streams.
pub struct IrcFrameReader<R> {
    reader: BufReader<R>,
    buf: Vec<u8>,
    max_frame_len: usize,
}

impl<R: AsyncRead + Unpin> IrcFrameReader<R> {
    #[must_use]
    pub fn new(reader: R) -> Self {
        Self::with_max_len(reader, MAX_INCOMING_FRAME_LEN)
    }

    #[must_use]
    pub fn with_max_len(reader: R, max_frame_len: usize) -> Self {
        Self {
            reader: BufReader::new(reader),
            buf: Vec::with_capacity(512),
            max_frame_len,
        }
    }

    /// Reads and parses the next IRC [`Message`], returning `Ok(None)` on clean EOF.
    ///
    /// Cancellation-safe: partial bytes already consumed from `BufReader` remain in
    /// `self.buf` across calls if this future is dropped inside `tokio::select!`.
    pub async fn read_message(&mut self) -> Result<Option<Message>, TransportError> {
        loop {
            loop {
                let available = self.reader.fill_buf().await?;
                if available.is_empty() {
                    if self.buf.is_empty() {
                        return Ok(None);
                    }
                    break;
                }
                if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                    let take = pos + 1;
                    let actual = self.buf.len() + take;
                    if actual > self.max_frame_len {
                        self.reader.consume(take);
                        self.buf.clear();
                        return Err(TransportError::Frame(ParseError::LineTooLong {
                            max: self.max_frame_len,
                            actual,
                        }));
                    }
                    self.buf.extend_from_slice(&available[..take]);
                    self.reader.consume(take);
                    break;
                }
                let len = available.len();
                let actual = self.buf.len() + len;
                if actual > self.max_frame_len {
                    self.reader.consume(len);
                    self.buf.clear();
                    return Err(TransportError::Frame(ParseError::LineTooLong {
                        max: self.max_frame_len,
                        actual,
                    }));
                }
                self.buf.extend_from_slice(available);
                self.reader.consume(len);
            }

            let line = std::mem::take(&mut self.buf);
            // Skip blank lines gracefully per RFC 1459.
            if line == b"\r\n" || line == b"\n" || line.is_empty() {
                continue;
            }
            let msg = Message::parse_bytes_with_limit(&line, self.max_frame_len)?;
            return Ok(Some(msg));
        }
    }
}

/// Framed IRC line writer.
pub struct IrcFrameWriter<W> {
    writer: W,
}

impl<W: AsyncWrite + Unpin> IrcFrameWriter<W> {
    #[must_use]
    pub fn new(writer: W) -> Self {
        Self { writer }
    }

    pub async fn write_message(&mut self, msg: &Message) -> Result<(), TransportError> {
        let wire = msg.to_wire();
        self.writer.write_all(wire.as_bytes()).await?;
        self.writer.flush().await?;
        Ok(())
    }

    pub async fn shutdown(&mut self) -> Result<(), TransportError> {
        self.writer.shutdown().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_reader_enforces_oom_limit() {
        let (mut client, server) = tokio::io::duplex(256);
        let write_task = tokio::spawn(async move {
            let _ = client.write_all(&[b'X'; 128]).await;
        });

        let mut reader = IrcFrameReader::with_max_len(server, 64);
        let err = reader.read_message().await.unwrap_err();
        assert!(matches!(
            err,
            TransportError::Frame(ParseError::LineTooLong { max: 64, .. })
        ));
        let _ = write_task.await;
    }

    #[tokio::test]
    async fn socks5_handshake_remote_dns_and_auth() {
        let (mut client, mut proxy) = tokio::io::duplex(1024);

        let proxy_task = tokio::spawn(async move {
            let mut greet = [0u8; 4];
            proxy.read_exact(&mut greet).await.unwrap();
            assert_eq!(greet, [0x05, 0x02, 0x00, 0x02]);
            proxy.write_all(&[0x05, 0x02]).await.unwrap();

            // RFC 1929 auth
            let mut auth_hdr = [0u8; 2];
            proxy.read_exact(&mut auth_hdr).await.unwrap();
            assert_eq!(auth_hdr, [0x01, 3]);
            let mut rest = [0u8; 3 + 1 + 4];
            proxy.read_exact(&mut rest).await.unwrap();
            assert_eq!(&rest[..3], b"usr");
            assert_eq!(rest[3], 4);
            assert_eq!(&rest[4..], b"pass");
            proxy.write_all(&[0x01, 0x00]).await.unwrap();

            // CONNECT with ATYP=0x03 (remote DNS)
            let mut req_hdr = [0u8; 5];
            proxy.read_exact(&mut req_hdr).await.unwrap();
            assert_eq!(&req_hdr[..4], &[0x05, 0x01, 0x00, 0x03]);
            let host_len = usize::from(req_hdr[4]);
            let mut host_port = vec![0u8; host_len + 2];
            proxy.read_exact(&mut host_port).await.unwrap();
            assert_eq!(&host_port[..host_len], b"irc.libera.chat");
            assert_eq!(
                u16::from_be_bytes([host_port[host_len], host_port[host_len + 1]]),
                6697
            );

            // Success reply (IPv4 0.0.0.0:0)
            proxy
                .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
        });

        let auth = ("usr".to_string(), "pass".to_string());
        socks5_handshake(&mut client, "irc.libera.chat", 6697, Some(&auth))
            .await
            .expect("socks5 handshake succeeds");
        proxy_task.await.unwrap();
    }
}
