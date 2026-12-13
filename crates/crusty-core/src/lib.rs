//! Pure IRC / IRCv3 protocol engine for `crusty`.
//!
//! Provides wire parsing/serialization, `CASEMAPPING`, `ISUPPORT`, CTCP, IRCv3 `CAP`
//! negotiation, SASL (`PLAIN`, `EXTERNAL`, `SCRAM-SHA-256`), a pure per-network state
//! machine, priority flood control, reconnect backoff, keepalive watchdog, and async
//! `rustls` TLS / SOCKS5 transport.

pub mod cap;
pub mod casemapping;
pub mod client;
pub mod ctcp;
pub mod error;
pub mod isupport;
pub mod queue;
pub mod reconnect;
pub mod sasl;
pub mod state;
pub mod transport;
pub mod wire;

pub use cap::{CapAction, CapNegotiator, DEFAULT_CAPABILITIES};
pub use casemapping::CaseMapping;
pub use client::{ConnectionConfig, IrcSession, SessionCommand};
pub use ctcp::{CtcpConfig, CtcpMessage, CtcpResponder};
pub use error::{AuthError, CoreError, ParseError, ProtocolError, TransportError};
pub use isupport::{ChanModes, PrefixSpec, ServerCapabilities};
pub use queue::{FloodConfig, Priority, QueuePoll, SendQueue};
pub use reconnect::{
    KeepaliveAction, KeepaliveConfig, KeepaliveWatchdog, ReconnectBackoff, ReconnectPolicy,
    SuspendDetector,
};
pub use sasl::{SaslConfig, SaslStateMachine, SaslStep};
pub use state::{
    ChannelState, ConnectionPhase, CoreEvent, IdentityConfig, MemberState, NetworkState,
    PendingBatch, StateTransition,
};
pub use transport::{
    build_tls_client_config, connect, socks5_handshake, BoxedStream, IrcFrameReader,
    IrcFrameWriter, Socks5Config, TlsConfig, TlsVerifyMode, TransportConfig,
};
pub use wire::{Command, Message, Prefix, StandardReplyKind, Tags};

/// Crate identifier for diagnostics.
pub const CRATE_NAME: &str = "crusty-core";
