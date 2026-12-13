//! Protocol-first NDJSON / JSON-RPC 2.0 IPC layer for `crusty`.
//!
//! Shared between `crustyd`, `crusty-tui`, `crusty ctl`, and external bots/scripts.
//! Strictly zero internal workspace dependencies.

pub mod codec;
pub mod dto;
pub mod error;
pub mod rpc;
pub mod transport;

pub use codec::{NdjsonReader, NdjsonWriter, DEFAULT_MAX_FRAME_LEN};
pub use dto::{
    is_protocol_compatible, methods, ChannelInviteParams, ChannelJoinParams, ChannelKickParams,
    ChannelListParams, ChannelListResult, ChannelMemberDto, ChannelModeParams, ChannelNamesParams,
    ChannelNamesResult, ChannelPartParams, ChannelSummary, ChannelTopicParams, ConnectionPhaseDto,
    DaemonReloadResult, DaemonStatusResult, EventEnvelope, HistoryFetchParams, HistoryFetchResult,
    HistoryMarkReadParams, HistoryMessageDto, HistorySearchParams, HistorySearchResult,
    IgnoreAddParams, IgnoreListParams, IgnoreListResult, IgnoreRemoveParams, IgnoreRuleDto,
    IpcEvent, MessageActionParams, MessageCtcpParams, MessageNoticeParams, MessageRawParams,
    MessageSendParams, MessageSendResult, NetworkAddParams, NetworkConnectParams,
    NetworkDisconnectParams, NetworkListResult, NetworkMotdParams, NetworkRemoveParams,
    NetworkSummary, NickAwayParams, NickChangeParams, NickWhoisParams, ReadMarkerDto,
    SessionHelloParams, SessionHelloResult, SessionPingResult, SessionSubscribeParams,
    SubscriptionFilter, PROTOCOL_VERSION,
};
pub use error::{error_code, IpcError, RpcError};
pub use rpc::{RequestId, RpcNotification, RpcRequest, RpcResponse, WireFrame, JSONRPC_VERSION};
pub use transport::{
    bind_tls, connect_tls, in_memory_pair, IpcConnection, IpcTlsClientConfig, IpcTlsServerConfig,
    IpcTlsVerifyMode, TlsIpcListener,
};
#[cfg(unix)]
pub use transport::{bind_unix_socket, connect_unix};
