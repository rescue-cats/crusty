use thiserror::Error;

/// Top-level error type for `crusty-core`.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("wire parse error: {0}")]
    Parse(#[from] ParseError),

    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),

    #[error("authentication error: {0}")]
    Auth(#[from] AuthError),

    #[error("transport error: {0}")]
    Transport(#[from] TransportError),
}

impl CoreError {
    /// Returns `true` if this error represents a fatal authentication failure
    /// that should halt automatic reconnection rather than retrying blindly.
    #[must_use]
    pub fn is_fatal_auth(&self) -> bool {
        matches!(self, Self::Auth(err) if err.is_fatal())
    }
}

/// Wire-level IRC / IRCv3 parsing and serialization errors.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ParseError {
    #[error("empty IRC line")]
    EmptyLine,

    #[error("frame exceeds maximum allowed length of {max} bytes (got {actual})")]
    LineTooLong { max: usize, actual: usize },

    #[error("tags section exceeds maximum allowed length of {max} bytes (got {actual})")]
    TagsTooLong { max: usize, actual: usize },

    #[error("missing command in IRC message")]
    MissingCommand,

    #[error("invalid command token: {0:?}")]
    InvalidCommand(String),

    #[error("invalid empty tag key")]
    EmptyTagKey,

    #[error("invalid empty prefix")]
    EmptyPrefix,
}

/// Protocol and state-machine errors.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("invalid state transition: {0}")]
    InvalidState(String),

    #[error("capability negotiation failed: {0}")]
    CapNegotiation(String),

    #[error("keepalive ping timed out")]
    KeepaliveTimeout,

    #[error("connection closed by remote peer")]
    ConnectionClosed,
}

/// Authentication (SASL / server password) errors.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AuthError {
    #[error("SASL authentication failed ({numeric}): {message}")]
    SaslFailed { numeric: u16, message: String },

    #[error("server password mismatch (464): {0}")]
    PasswordMismatch(String),

    #[error("SASL mechanism {0} not supported by server")]
    UnsupportedMechanism(String),

    #[error("invalid SASL challenge or server signature: {0}")]
    InvalidChallenge(String),

    #[error("SASL base64 decode error: {0}")]
    Base64(String),
}

impl AuthError {
    /// Returns `true` if retrying with the same credentials will not succeed.
    #[must_use]
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::SaslFailed {
                numeric: 904 | 905 | 907,
                ..
            } | Self::PasswordMismatch(_)
                | Self::UnsupportedMechanism(_)
                | Self::InvalidChallenge(_)
        )
    }
}

/// Async transport, TLS, and SOCKS5 errors.
#[derive(Debug, Error)]
pub enum TransportError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("TLS configuration error: {0}")]
    TlsConfig(String),

    #[error("TLS certificate verification failed: {0}")]
    TlsVerify(String),

    #[error("invalid DNS server name {0:?}")]
    InvalidServerName(String),

    #[error("SOCKS5 proxy error: {0}")]
    Socks5(String),

    #[error("wire framing error: {0}")]
    Frame(#[from] ParseError),
}
