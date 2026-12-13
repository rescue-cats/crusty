use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use crusty_core::{
    BoxedStream, CoreError, IrcFrameReader, IrcFrameWriter, Message, TransportConfig,
};
use crusty_daemon::{DaemonOptions, DaemonRuntime, StreamConnector, XdgPaths};
use crusty_ipc::{
    connect_tls, connect_unix, error_code, methods, ChannelInviteParams, ChannelKickParams,
    ChannelNamesParams, ChannelNamesResult, ChannelPartParams, ConnectionPhaseDto,
    DaemonReloadResult, DaemonStatusResult, EventEnvelope, HistoryFetchParams, HistoryFetchResult,
    HistoryMarkReadParams, HistorySearchParams, HistorySearchResult, IpcConnection, IpcEvent,
    IpcTlsClientConfig, IpcTlsVerifyMode, MessageRawParams, MessageSendParams,
    NetworkDisconnectParams, NetworkListResult, RpcRequest, RpcResponse, SessionHelloParams,
    SessionHelloResult, SubscriptionFilter, WireFrame, PROTOCOL_VERSION,
};
use sha2::{Digest, Sha256};
use tokio::io::{split, AsyncRead, AsyncWrite, DuplexStream};
use tokio::sync::Mutex;

/// Deterministic in-memory mock IRCd connector handing out pre-wired `tokio::io::duplex` streams.
struct MockIrcConnector {
    streams: Mutex<BTreeMap<String, Vec<DuplexStream>>>,
}

impl MockIrcConnector {
    fn new() -> Self {
        Self {
            streams: Mutex::new(BTreeMap::new()),
        }
    }

    async fn register_stream(&self, network: &str) -> DuplexStream {
        let (client, server) = tokio::io::duplex(16 * 1024);
        self.streams
            .lock()
            .await
            .entry(network.to_string())
            .or_default()
            .push(client);
        server
    }
}

#[async_trait]
impl StreamConnector for MockIrcConnector {
    async fn connect(
        &self,
        network: &str,
        _config: &TransportConfig,
    ) -> Result<BoxedStream, CoreError> {
        let mut guard = self.streams.lock().await;
        let stream = guard
            .get_mut(network)
            .and_then(|v| {
                if v.is_empty() {
                    None
                } else {
                    Some(v.remove(0))
                }
            })
            .ok_or_else(|| {
                CoreError::Transport(crusty_core::TransportError::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    format!("no mock stream registered for {network}"),
                )))
            })?;
        Ok(BoxedStream::new(stream))
    }
}

fn test_xdg(base: &std::path::Path) -> XdgPaths {
    XdgPaths {
        config_dir: base.join("config"),
        data_dir: base.join("data"),
        runtime_dir: base.join("run"),
    }
}

async fn send_rpc<S, P>(
    conn: &mut IpcConnection<S>,
    id: i64,
    method: &str,
    params: &P,
) -> RpcResponse
where
    S: AsyncRead + AsyncWrite + Unpin,
    P: serde::Serialize,
{
    conn.send_request(RpcRequest::typed(id, method, params).unwrap())
        .await
        .unwrap();
    loop {
        match conn.read_frame().await.unwrap().unwrap() {
            WireFrame::Response(resp) => return resp,
            WireFrame::Notification(_) => continue,
            WireFrame::Request(_) => panic!("unexpected server request"),
        }
    }
}

async fn read_next_event<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut IpcConnection<S>,
) -> EventEnvelope {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match conn.read_frame().await.unwrap().unwrap() {
                WireFrame::Notification(notif) if notif.method == methods::EVENT_PUSH => {
                    return serde_json::from_value(notif.params).unwrap();
                }
                _ => continue,
            }
        }
    })
    .await
    .expect("timed out waiting for IPC push event")
}

/// Drives a minimal IRCv3 handshake (CAP LS 302 -> NICK/USER -> 001 -> auto-JOIN).
async fn drive_mock_ircd_handshake(
    reader: &mut IrcFrameReader<tokio::io::ReadHalf<DuplexStream>>,
    writer: &mut IrcFrameWriter<tokio::io::WriteHalf<DuplexStream>>,
    expected_nick: &str,
) {
    let mut got_nick = false;
    let mut got_user = false;
    let mut cap_ended = false;

    while !(got_nick && got_user && cap_ended) {
        let msg = tokio::time::timeout(Duration::from_secs(5), reader.read_message())
            .await
            .expect("timeout during mock IRC handshake")
            .unwrap()
            .expect("EOF during mock IRC handshake");
        match msg.command.as_str() {
            "CAP" => {
                if msg.params.first().map(String::as_str) == Some("LS") {
                    writer
                        .write_message(
                            &":mock.ircd CAP * LS :server-time message-tags echo-message"
                                .parse::<Message>()
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                } else if msg.params.first().map(String::as_str) == Some("REQ") {
                    let req = msg.params.get(1).cloned().unwrap_or_default();
                    writer
                        .write_message(
                            &format!(":mock.ircd CAP * ACK :{req}")
                                .parse::<Message>()
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                } else if msg.params.first().map(String::as_str) == Some("END") {
                    cap_ended = true;
                }
            }
            "NICK" => got_nick = true,
            "USER" => got_user = true,
            _ => {}
        }
    }

    writer
        .write_message(
            &format!(":mock.ircd 001 {expected_nick} :Welcome to MockNet")
                .parse::<Message>()
                .unwrap(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn headless_logger_and_bot_over_unix_socket() {
    let dir = tempfile::TempDir::new().unwrap();
    let xdg = test_xdg(dir.path());
    std::fs::create_dir_all(&xdg.config_dir).unwrap();

    let cfg_path = xdg.default_config_path();
    let log_dir = xdg.data_dir.join("logs");
    let db_path = xdg.data_dir.join("crusty.db");
    let sock_path = xdg.runtime_dir.join("crustyd.sock");

    let config_toml = format!(
        r##"
[ipc]
unix_socket = "{sock}"

[storage]
db_path = "{db}"
batch_size = 1
flush_interval_ms = 20

[logging]
flat_files = true
format = "jsonl"
dir = "{logs}"

[networks.mocknet]
server = "mock.ircd"
port = 6667
tls = false
nick = "crusty_bot"
auto_connect = true
channels = ["#bots"]
highlights = ["urgent"]
"##,
        sock = sock_path.display(),
        db = db_path.display(),
        logs = log_dir.display(),
    );
    std::fs::write(&cfg_path, config_toml).unwrap();

    let connector = Arc::new(MockIrcConnector::new());
    let server_stream = connector.register_stream("mocknet").await;

    // Spawn mock IRCd task
    let ircd_task = tokio::spawn(async move {
        let (r, w) = split(server_stream);
        let mut reader = IrcFrameReader::new(r);
        let mut writer = IrcFrameWriter::new(w);

        drive_mock_ircd_handshake(&mut reader, &mut writer, "crusty_bot").await;

        // Expect auto-JOIN #bots
        let join_msg = reader.read_message().await.unwrap().unwrap();
        assert_eq!(join_msg.command, "JOIN");
        assert_eq!(join_msg.params[0], "#bots");
        writer
            .write_message(&":crusty_bot!u@h JOIN #bots".parse::<Message>().unwrap())
            .await
            .unwrap();

        // Expect automatic NAMES #bots on self-JOIN and respond with 353 + 366
        let names_msg = tokio::time::timeout(Duration::from_secs(5), reader.read_message())
            .await
            .expect("timeout waiting for automatic NAMES")
            .unwrap()
            .unwrap();
        assert_eq!(names_msg.command, "NAMES");
        assert_eq!(names_msg.params[0], "#bots");
        writer
            .write_message(
                &":mock.ircd 353 crusty_bot = #bots :@alice +bob crusty_bot"
                    .parse::<Message>()
                    .unwrap(),
            )
            .await
            .unwrap();
        writer
            .write_message(
                &":mock.ircd 366 crusty_bot #bots :End of /NAMES list."
                    .parse::<Message>()
                    .unwrap(),
            )
            .await
            .unwrap();

        // Wait briefly for bot IPC client to subscribe, then send a highlighted message & bot trigger
        tokio::time::sleep(Duration::from_millis(120)).await;
        writer
            .write_message(
                &"@msgid=m1;time=2026-12-11T20:00:00Z :alice!a@h PRIVMSG #bots :!ping urgent check"
                    .parse::<Message>()
                    .unwrap(),
            )
            .await
            .unwrap();

        // Expect bot reply `PRIVMSG #bots :pong`
        let reply = tokio::time::timeout(Duration::from_secs(5), reader.read_message())
            .await
            .expect("timeout waiting for bot PRIVMSG reply")
            .unwrap()
            .unwrap();
        assert_eq!(reply.command, "PRIVMSG");
        assert_eq!(reply.params[0], "#bots");
        assert_eq!(reply.params[1], "pong");

        // Expect clean QUIT on daemon shutdown
        let quit = tokio::time::timeout(Duration::from_secs(5), reader.read_message())
            .await
            .expect("timeout waiting for QUIT")
            .unwrap()
            .unwrap();
        assert_eq!(quit.command, "QUIT");
    });

    let opts = DaemonOptions {
        config_path: cfg_path,
        socket_override: Some(sock_path.clone()),
        pid_file_override: Some(xdg.runtime_dir.join("crustyd.pid")),
        ephemeral: false,
        ephemeral_grace: Duration::from_secs(1),
        install_signal_handlers: false,
    };
    let runtime = DaemonRuntime::start_with_connector(opts, xdg.clone(), connector)
        .await
        .unwrap();

    // Verify Unix socket has 0600 permissions
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let daemon_task = tokio::spawn(async move { runtime.run_until_shutdown().await.unwrap() });

    // Connect external bot client over Unix socket with filtered subscription
    let mut bot = connect_unix(&sock_path).await.unwrap();
    let hello_resp = send_rpc(
        &mut bot,
        1,
        methods::SESSION_HELLO,
        &SessionHelloParams {
            protocol_version: PROTOCOL_VERSION.into(),
            client_name: "ping-bot".into(),
            token: None,
            subscriptions: Some(SubscriptionFilter {
                networks: Some(vec!["mocknet".into()]),
                event_kinds: Some(vec!["message.received".into()]),
                ..SubscriptionFilter::default()
            }),
        },
    )
    .await;
    assert!(hello_resp.error.is_none());
    let hello: SessionHelloResult = serde_json::from_value(hello_resp.result.unwrap()).unwrap();
    assert_eq!(hello.protocol_version, PROTOCOL_VERSION);

    // Receive filtered message.received push event
    let ev = read_next_event(&mut bot).await;
    match ev.event {
        IpcEvent::MessageReceived {
            network,
            target,
            sender,
            text,
            is_highlight,
            ..
        } => {
            assert_eq!(network, "mocknet");
            assert_eq!(target, "#bots");
            assert_eq!(sender.as_deref(), Some("alice"));
            assert_eq!(text, "!ping urgent check");
            assert!(is_highlight);
        }
        other => panic!("expected message.received, got {other:?}"),
    }

    // Bot replies via message.send RPC
    let send_resp = send_rpc(
        &mut bot,
        2,
        methods::MESSAGE_SEND,
        &MessageSendParams {
            network: "mocknet".into(),
            target: "#bots".into(),
            text: "pong".into(),
        },
    )
    .await;
    assert!(send_resp.error.is_none());

    // Wait briefly for storage worker micro-batch, then verify SQLite history.fetch & history.search
    tokio::time::sleep(Duration::from_millis(80)).await;
    let fetch_resp = send_rpc(
        &mut bot,
        3,
        methods::HISTORY_FETCH,
        &HistoryFetchParams {
            network: "mocknet".into(),
            target: "#bots".into(),
            before_id: None,
            after_id: None,
            before_ts_ms: None,
            after_ts_ms: None,
            limit: 10,
        },
    )
    .await;
    let fetched: HistoryFetchResult = serde_json::from_value(fetch_resp.result.unwrap()).unwrap();
    assert!(fetched
        .messages
        .iter()
        .any(|m| m.body == "!ping urgent check" && m.is_highlight));

    let search_resp = send_rpc(
        &mut bot,
        4,
        methods::HISTORY_SEARCH,
        &HistorySearchParams {
            query: "urgent".into(),
            network: Some("mocknet".into()),
            target: None,
            sender_nick: None,
            limit: 10,
        },
    )
    .await;
    let searched: HistorySearchResult =
        serde_json::from_value(search_resp.result.unwrap()).unwrap();
    assert_eq!(searched.messages.len(), 1);

    // Verify channel.names reflects the 353/366 reply triggered by auto-NAMES on JOIN
    let names_resp = send_rpc(
        &mut bot,
        5,
        methods::CHANNEL_NAMES,
        &ChannelNamesParams {
            network: "mocknet".into(),
            channel: "#bots".into(),
        },
    )
    .await;
    let names: ChannelNamesResult = serde_json::from_value(names_resp.result.unwrap()).unwrap();
    assert_eq!(names.members.len(), 3);
    assert!(names
        .members
        .iter()
        .any(|m| m.nick == "alice" && m.prefixes == vec!['@']));
    assert!(names
        .members
        .iter()
        .any(|m| m.nick == "bob" && m.prefixes == vec!['+']));

    // Shutdown daemon cleanly via RPC
    let sd_resp = send_rpc(
        &mut bot,
        5,
        methods::DAEMON_SHUTDOWN,
        &serde_json::json!({}),
    )
    .await;
    assert!(sd_resp.error.is_none());

    daemon_task.await.unwrap();
    ircd_task.await.unwrap();

    // Verify flat-file JSONL log was flushed to disk and Unix socket was unlinked
    assert!(!sock_path.exists());
    let log_file = log_dir
        .join("mocknet")
        .join("#bots")
        .join("2026-12-11.jsonl");
    let log_contents = std::fs::read_to_string(&log_file).expect("expected JSONL log file");
    assert!(log_contents.contains("!ping urgent check"));
}

#[tokio::test]
async fn tls_ipc_auth_errors_read_marker_sync_and_hot_reload() {
    let dir = tempfile::TempDir::new().unwrap();
    let xdg = test_xdg(dir.path());
    std::fs::create_dir_all(&xdg.config_dir).unwrap();

    // Generate self-signed cert for TLS 1.3 IPC
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let pin: [u8; 32] = Sha256::digest(cert.cert.der().as_ref()).into();
    let cert_path = dir.path().join("ipc.crt");
    let key_path = dir.path().join("ipc.key");
    let token_path = dir.path().join("ipc.token");
    std::fs::write(&cert_path, cert.cert.pem()).unwrap();
    std::fs::write(&key_path, cert.key_pair.serialize_pem()).unwrap();
    std::fs::write(&token_path, "super-secret-token\n").unwrap();

    let cfg_path = xdg.default_config_path();
    let sock_path = xdg.runtime_dir.join("crustyd.sock");
    let db_path = xdg.data_dir.join("crusty.db");

    let initial_toml = format!(
        r#"
[ipc]
unix_socket = "{sock}"
tls_listen = "127.0.0.1:0"
tls_cert = "{cert}"
tls_key = "{key}"
auth_token = {{ file = "{token}" }}

[storage]
db_path = "{db}"
"#,
        sock = sock_path.display(),
        cert = cert_path.display(),
        key = key_path.display(),
        token = token_path.display(),
        db = db_path.display(),
    );
    std::fs::write(&cfg_path, &initial_toml).unwrap();

    let connector = Arc::new(MockIrcConnector::new());
    let opts = DaemonOptions {
        config_path: cfg_path.clone(),
        socket_override: Some(sock_path.clone()),
        pid_file_override: None,
        ephemeral: false,
        ephemeral_grace: Duration::from_secs(1),
        install_signal_handlers: false,
    };
    let runtime = DaemonRuntime::start_with_connector(opts, xdg.clone(), connector)
        .await
        .unwrap();
    let tls_addr = runtime.tls_addr().unwrap();
    let daemon_task = tokio::spawn(async move { runtime.run_until_shutdown().await.unwrap() });

    let tls_client_cfg = IpcTlsClientConfig {
        verify_mode: IpcTlsVerifyMode::PinnedSha256(vec![pin]),
    };

    // 1. Pre-hello rejection, version mismatch, bad token, then valid auth over TLS 1.3
    let mut c1 = connect_tls("127.0.0.1", tls_addr.port(), &tls_client_cfg)
        .await
        .unwrap();

    let pre_hello = send_rpc(&mut c1, 1, methods::DAEMON_STATUS, &serde_json::json!({})).await;
    assert_eq!(pre_hello.error.unwrap().code, error_code::UNAUTHORIZED);

    let bad_ver = send_rpc(
        &mut c1,
        2,
        methods::SESSION_HELLO,
        &SessionHelloParams {
            protocol_version: "2.0".into(),
            client_name: "c1".into(),
            token: Some("super-secret-token".into()),
            subscriptions: None,
        },
    )
    .await;
    assert_eq!(bad_ver.error.unwrap().code, error_code::VERSION_MISMATCH);

    let bad_tok = send_rpc(
        &mut c1,
        3,
        methods::SESSION_HELLO,
        &SessionHelloParams {
            protocol_version: PROTOCOL_VERSION.into(),
            client_name: "c1".into(),
            token: Some("wrong-token".into()),
            subscriptions: None,
        },
    )
    .await;
    assert_eq!(bad_tok.error.unwrap().code, error_code::UNAUTHORIZED);

    let ok_hello = send_rpc(
        &mut c1,
        4,
        methods::SESSION_HELLO,
        &SessionHelloParams {
            protocol_version: PROTOCOL_VERSION.into(),
            client_name: "c1".into(),
            token: Some("super-secret-token".into()),
            subscriptions: None,
        },
    )
    .await;
    assert!(ok_hello.error.is_none());

    // 2. Unknown network returns -32001
    let bad_net = send_rpc(
        &mut c1,
        5,
        methods::MESSAGE_SEND,
        &MessageSendParams {
            network: "nonexistent".into(),
            target: "#rust".into(),
            text: "hi".into(),
        },
    )
    .await;
    assert_eq!(
        bad_net.error.unwrap().code,
        error_code::NETWORK_NOT_CONNECTED
    );

    // 3. Second client receives read_marker.updated when c1 calls history.mark_read
    let mut c2 = connect_unix(&sock_path).await.unwrap();
    let c2_hello = send_rpc(
        &mut c2,
        1,
        methods::SESSION_HELLO,
        &SessionHelloParams {
            protocol_version: PROTOCOL_VERSION.into(),
            client_name: "c2".into(),
            token: Some("super-secret-token".into()),
            subscriptions: None,
        },
    )
    .await;
    assert!(c2_hello.error.is_none());

    let mark_resp = send_rpc(
        &mut c1,
        6,
        methods::HISTORY_MARK_READ,
        &HistoryMarkReadParams {
            network: "libera".into(),
            target: "#rust".into(),
            last_read_ts_ms: 1_765_480_000_000,
            last_read_msg_id: Some(42),
        },
    )
    .await;
    assert!(mark_resp.error.is_none());

    let synced = read_next_event(&mut c2).await;
    assert_eq!(
        synced.event,
        IpcEvent::ReadMarkerUpdated {
            network: "libera".into(),
            target: "#rust".into(),
            last_read_ts_ms: 1_765_480_000_000,
            last_read_msg_id: Some(42),
        }
    );

    // 4. Hot reload adds a new network without dropping IPC clients
    let updated_toml = format!(
        r#"{initial_toml}
[networks.oftc]
server = "irc.oftc.net"
port = 6697
tls = true
nick = "crusty_user"
auto_connect = false
"#
    );
    std::fs::write(&cfg_path, updated_toml).unwrap();

    let reload_resp = send_rpc(&mut c1, 7, methods::DAEMON_RELOAD, &serde_json::json!({})).await;
    let reload: DaemonReloadResult = serde_json::from_value(reload_resp.result.unwrap()).unwrap();
    assert!(reload.reloaded);

    let list_resp = send_rpc(&mut c1, 8, methods::NETWORK_LIST, &serde_json::json!({})).await;
    let list: NetworkListResult = serde_json::from_value(list_resp.result.unwrap()).unwrap();
    assert_eq!(list.networks.len(), 1);
    assert_eq!(list.networks[0].name, "oftc");

    let status_resp = send_rpc(&mut c1, 9, methods::DAEMON_STATUS, &serde_json::json!({})).await;
    let status: DaemonStatusResult = serde_json::from_value(status_resp.result.unwrap()).unwrap();
    assert_eq!(status.active_ipc_sessions, 2);

    // Shutdown cleanly
    let _ = send_rpc(
        &mut c1,
        10,
        methods::DAEMON_SHUTDOWN,
        &serde_json::json!({}),
    )
    .await;
    daemon_task.await.unwrap();
}

#[tokio::test]
async fn ephemeral_daemon_auto_exits_after_last_client_disconnects() {
    let dir = tempfile::TempDir::new().unwrap();
    let xdg = test_xdg(dir.path());
    let sock_path: PathBuf = xdg.runtime_dir.join("ephemeral.sock");

    let opts = DaemonOptions {
        config_path: xdg.default_config_path(),
        socket_override: Some(sock_path.clone()),
        pid_file_override: None,
        ephemeral: true,
        ephemeral_grace: Duration::from_millis(120),
        install_signal_handlers: false,
    };
    let runtime = DaemonRuntime::start_with_connector(opts, xdg, Arc::new(MockIrcConnector::new()))
        .await
        .unwrap();
    let daemon_task = tokio::spawn(async move { runtime.run_until_shutdown().await.unwrap() });

    let mut client = connect_unix(&sock_path).await.unwrap();
    let hello = send_rpc(
        &mut client,
        1,
        methods::SESSION_HELLO,
        &SessionHelloParams {
            protocol_version: PROTOCOL_VERSION.into(),
            client_name: "crusty-tui".into(),
            token: None,
            subscriptions: None,
        },
    )
    .await;
    assert!(hello.error.is_none());

    // Detach client -> daemon should auto-exit after ~120ms grace period
    let detach = send_rpc(
        &mut client,
        2,
        methods::SESSION_DETACH,
        &serde_json::json!({}),
    )
    .await;
    assert!(detach.error.is_none());
    drop(client);

    tokio::time::timeout(Duration::from_secs(3), daemon_task)
        .await
        .expect("ephemeral daemon did not auto-exit in time")
        .unwrap();

    assert!(!sock_path.exists());
}

#[tokio::test]
async fn disconnect_sends_quit_closes_stream_and_blocks_sends() {
    let dir = tempfile::TempDir::new().unwrap();
    let xdg = test_xdg(dir.path());
    std::fs::create_dir_all(&xdg.config_dir).unwrap();

    let cfg_path = xdg.default_config_path();
    let sock_path = xdg.runtime_dir.join("disconnect.sock");

    let config_toml = format!(
        r##"
[ipc]
unix_socket = "{sock}"

[storage]
db_path = "{db}"

[networks.mocknet]
server = "mock.ircd"
port = 6667
tls = false
nick = "crusty_user"
auto_connect = true
channels = ["#test"]
"##,
        sock = sock_path.display(),
        db = xdg.data_dir.join("disconnect.db").display(),
    );
    std::fs::write(&cfg_path, config_toml).unwrap();

    let connector = Arc::new(MockIrcConnector::new());
    let server_stream = connector.register_stream("mocknet").await;

    let ircd_task = tokio::spawn(async move {
        let (r, w) = split(server_stream);
        let mut reader = IrcFrameReader::new(r);
        let mut writer = IrcFrameWriter::new(w);

        drive_mock_ircd_handshake(&mut reader, &mut writer, "crusty_user").await;

        let join_msg = reader.read_message().await.unwrap().unwrap();
        assert_eq!(join_msg.command, "JOIN");
        writer
            .write_message(&":crusty_user!u@h JOIN #test".parse::<Message>().unwrap())
            .await
            .unwrap();

        let names_msg = reader.read_message().await.unwrap().unwrap();
        assert_eq!(names_msg.command, "NAMES");

        // Expect QUIT with reason when client invokes network.disconnect
        let quit_msg = tokio::time::timeout(Duration::from_secs(5), reader.read_message())
            .await
            .expect("timeout waiting for QUIT")
            .unwrap()
            .expect("expected QUIT before EOF");
        assert_eq!(quit_msg.command, "QUIT");
        assert_eq!(quit_msg.params.first().map(String::as_str), Some("bye"));

        // Stream must close (EOF) right after QUIT
        let eof = tokio::time::timeout(Duration::from_secs(3), reader.read_message())
            .await
            .expect("timeout waiting for stream close after QUIT")
            .unwrap();
        assert!(eof.is_none(), "expected EOF after QUIT, got {eof:?}");
    });

    let opts = DaemonOptions {
        config_path: cfg_path,
        socket_override: Some(sock_path.clone()),
        pid_file_override: Some(xdg.runtime_dir.join("disconnect.pid")),
        ephemeral: false,
        ephemeral_grace: Duration::from_secs(1),
        install_signal_handlers: false,
    };
    let runtime = DaemonRuntime::start_with_connector(opts, xdg, connector)
        .await
        .unwrap();
    let daemon_task = tokio::spawn(async move { runtime.run_until_shutdown().await.unwrap() });

    let mut client = connect_unix(&sock_path).await.unwrap();
    let hello = send_rpc(
        &mut client,
        1,
        methods::SESSION_HELLO,
        &SessionHelloParams {
            protocol_version: PROTOCOL_VERSION.into(),
            client_name: "test-tui".into(),
            token: None,
            subscriptions: None,
        },
    )
    .await;
    assert!(hello.error.is_none());

    // Wait briefly for registration + JOIN
    tokio::time::sleep(Duration::from_millis(120)).await;

    // Issue network.disconnect
    let disc = send_rpc(
        &mut client,
        2,
        methods::NETWORK_DISCONNECT,
        &NetworkDisconnectParams {
            network: "mocknet".into(),
            reason: Some("bye".into()),
        },
    )
    .await;
    assert!(disc.error.is_none());

    // Mock IRCd must have received QUIT and EOF
    ircd_task.await.unwrap();

    // Subsequent message.send must fail because the network is disconnected
    let send_after = send_rpc(
        &mut client,
        3,
        methods::MESSAGE_SEND,
        &MessageSendParams {
            network: "mocknet".into(),
            target: "#test".into(),
            text: "should fail".into(),
        },
    )
    .await;
    assert!(send_after.error.is_some());

    // network.list must report Disconnected
    let list_resp = send_rpc(
        &mut client,
        4,
        methods::NETWORK_LIST,
        &serde_json::json!({}),
    )
    .await;
    let listed: NetworkListResult = serde_json::from_value(list_resp.result.unwrap()).unwrap();
    assert_eq!(listed.networks[0].phase, ConnectionPhaseDto::Disconnected);

    let _ = send_rpc(
        &mut client,
        5,
        methods::DAEMON_SHUTDOWN,
        &serde_json::json!({}),
    )
    .await;
    daemon_task.await.unwrap();
}

#[tokio::test]
async fn local_echo_and_persistence_without_echo_message_cap() {
    let dir = tempfile::TempDir::new().unwrap();
    let xdg = test_xdg(dir.path());
    std::fs::create_dir_all(&xdg.config_dir).unwrap();
    let sock_path = xdg.runtime_dir.join("noecho.sock");
    let cfg_path = xdg.default_config_path();

    let config_toml = format!(
        r##"
[ipc]
unix_socket = "{sock}"

[storage]
db_path = "{db}"

[networks.noecho]
server = "irc.noecho.local"
port = 6667
tls = false
nick = "catz"
auto_connect = true
channels = ["#test"]
"##,
        sock = sock_path.display(),
        db = xdg.data_dir.join("noecho.db").display(),
    );
    std::fs::write(&cfg_path, config_toml).unwrap();

    let connector = Arc::new(MockIrcConnector::new());
    let server_stream = connector.register_stream("noecho").await;

    let ircd_task = tokio::spawn(async move {
        let (r, w) = tokio::io::split(server_stream);
        let mut reader = IrcFrameReader::new(r);
        let mut writer = IrcFrameWriter::new(w);

        let mut saw_cap_end = false;
        while !saw_cap_end {
            let msg = reader.read_message().await.unwrap().unwrap();
            match msg.command.as_str() {
                "CAP" if msg.params.first().map(String::as_str) == Some("LS") => {
                    // Intentionally omit `echo-message` (like Libera.chat / Solanum)
                    writer
                        .write_message(
                            &":mock.ircd CAP * LS :server-time multi-prefix"
                                .parse()
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                }
                "CAP" if msg.params.first().map(String::as_str) == Some("REQ") => {
                    let req = msg.params.get(1).cloned().unwrap_or_default();
                    writer
                        .write_message(&format!(":mock.ircd CAP * ACK :{req}").parse().unwrap())
                        .await
                        .unwrap();
                }
                "CAP" if msg.params.first().map(String::as_str) == Some("END") => {
                    saw_cap_end = true;
                }
                _ => {}
            }
        }

        writer
            .write_message(
                &":mock.ircd 001 catz :Welcome to NoEcho IRC"
                    .parse()
                    .unwrap(),
            )
            .await
            .unwrap();

        let join_msg = reader.read_message().await.unwrap().unwrap();
        assert_eq!(join_msg.command, "JOIN");
        writer
            .write_message(&":catz!u@h JOIN #test".parse().unwrap())
            .await
            .unwrap();

        let names_msg = reader.read_message().await.unwrap().unwrap();
        assert_eq!(names_msg.command, "NAMES");

        // Expect PRIVMSG from client; do NOT echo it back.
        let privmsg = tokio::time::timeout(Duration::from_secs(5), reader.read_message())
            .await
            .expect("timeout waiting for PRIVMSG")
            .unwrap()
            .expect("expected PRIVMSG");
        assert_eq!(privmsg.command, "PRIVMSG");
        assert_eq!(privmsg.params, vec!["#test", "hello without echo"]);
    });

    let opts = DaemonOptions {
        config_path: cfg_path,
        socket_override: Some(sock_path.clone()),
        pid_file_override: Some(xdg.runtime_dir.join("noecho.pid")),
        ephemeral: false,
        ephemeral_grace: Duration::from_secs(1),
        install_signal_handlers: false,
    };
    let runtime = DaemonRuntime::start_with_connector(opts, xdg, connector)
        .await
        .unwrap();
    let daemon_task = tokio::spawn(async move { runtime.run_until_shutdown().await.unwrap() });

    let mut client = connect_unix(&sock_path).await.unwrap();
    let hello = send_rpc(
        &mut client,
        1,
        methods::SESSION_HELLO,
        &SessionHelloParams {
            protocol_version: PROTOCOL_VERSION.into(),
            client_name: "test-tui".into(),
            token: None,
            subscriptions: Some(SubscriptionFilter {
                networks: Some(vec!["noecho".into()]),
                event_kinds: Some(vec!["message.received".into()]),
                ..SubscriptionFilter::default()
            }),
        },
    )
    .await;
    assert!(hello.error.is_none());

    // Wait briefly for registration + JOIN
    tokio::time::sleep(Duration::from_millis(120)).await;

    let send_resp = send_rpc(
        &mut client,
        2,
        methods::MESSAGE_SEND,
        &MessageSendParams {
            network: "noecho".into(),
            target: "#test".into(),
            text: "hello without echo".into(),
        },
    )
    .await;
    assert!(send_resp.error.is_none());

    // Daemon must synthesize a local echo event
    let ev = read_next_event(&mut client).await;
    match ev.event {
        IpcEvent::MessageReceived {
            network,
            target,
            sender,
            text,
            is_echo,
            ..
        } => {
            assert_eq!(network, "noecho");
            assert_eq!(target, "#test");
            assert_eq!(sender.as_deref(), Some("catz"));
            assert_eq!(text, "hello without echo");
            assert!(is_echo);
        }
        other => panic!("expected synthesized message.received echo, got {other:?}"),
    }

    // And the local echo must be persisted to SQLite history
    let fetch_resp = send_rpc(
        &mut client,
        3,
        methods::HISTORY_FETCH,
        &HistoryFetchParams {
            network: "noecho".into(),
            target: "#test".into(),
            before_id: None,
            after_id: None,
            before_ts_ms: None,
            after_ts_ms: None,
            limit: 10,
        },
    )
    .await;
    let fetched: HistoryFetchResult = serde_json::from_value(fetch_resp.result.unwrap()).unwrap();
    assert!(fetched
        .messages
        .iter()
        .any(|m| m.body == "hello without echo" && m.sender_nick.as_deref() == Some("catz")));

    ircd_task.await.unwrap();

    let _ = send_rpc(
        &mut client,
        4,
        methods::DAEMON_SHUTDOWN,
        &serde_json::json!({}),
    )
    .await;
    daemon_task.await.unwrap();
}

#[tokio::test]
async fn scoped_bot_client_enforces_roles_targets_kick_invite_and_sender_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let xdg = test_xdg(tmp.path());
    std::fs::create_dir_all(&xdg.config_dir).unwrap();
    std::fs::create_dir_all(&xdg.runtime_dir).unwrap();

    let bot_tok_path = tmp.path().join("bot.token");
    std::fs::write(&bot_tok_path, "bot-secret-token\n").unwrap();

    let sock_path = xdg.runtime_dir.join("scoped.sock");
    let db_path = tmp.path().join("scoped.db");
    let cfg_path = xdg.config_dir.join("daemon.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r##"
[ipc]
unix_socket = "{sock}"
allow_raw_commands = true

[[ipc.clients]]
name = "modbot"
token = {{ file = "{bot_tok}" }}
role = "bot"
networks = ["botnet"]
targets = ["#allowed"]
allow_history = false
allow_raw = false
deny_methods = ["channel.part"]

[storage]
db_path = "{db}"

[networks.botnet]
server = "mock.local"
port = 6667
tls = false
nick = "crustybot"
auto_connect = true
channels = ["#allowed"]
"##,
            sock = sock_path.display(),
            bot_tok = bot_tok_path.display(),
            db = db_path.display(),
        ),
    )
    .unwrap();

    let connector = Arc::new(MockIrcConnector::new());
    let server_stream = connector.register_stream("botnet").await;

    let ircd_task = tokio::spawn(async move {
        let (r, w) = split(server_stream);
        let mut reader = IrcFrameReader::new(r);
        let mut writer = IrcFrameWriter::new(w);

        let mut saw_nick = false;
        let mut saw_user = false;
        let mut saw_cap_end = false;
        while !(saw_nick && saw_user && saw_cap_end) {
            let msg = reader.read_message().await.unwrap().unwrap();
            match msg.command.as_str() {
                "CAP" if msg.params.first().map(String::as_str) == Some("LS") => {
                    writer
                        .write_message(
                            &":mock.local CAP * LS :account-tag extended-join"
                                .parse()
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                }
                "CAP" if msg.params.first().map(String::as_str) == Some("REQ") => {
                    let req = msg.params.get(1).cloned().unwrap_or_default();
                    writer
                        .write_message(&format!(":mock.local CAP * ACK :{req}").parse().unwrap())
                        .await
                        .unwrap();
                }
                "CAP" if msg.params.first().map(String::as_str) == Some("END") => {
                    saw_cap_end = true;
                }
                "NICK" => saw_nick = true,
                "USER" => saw_user = true,
                _ => {}
            }
        }

        writer
            .write_message(
                &":mock.local 001 crustybot :Welcome to botnet"
                    .parse()
                    .unwrap(),
            )
            .await
            .unwrap();

        let join_msg = reader.read_message().await.unwrap().unwrap();
        assert_eq!(join_msg.command, "JOIN");
        writer
            .write_message(
                &":crustybot!bot@host JOIN #allowed botacct :Crusty Bot"
                    .parse()
                    .unwrap(),
            )
            .await
            .unwrap();

        let names_msg = reader.read_message().await.unwrap().unwrap();
        assert_eq!(names_msg.command, "NAMES");

        // Wait briefly so the scoped bot IPC client is subscribed before pushing events.
        tokio::time::sleep(Duration::from_millis(120)).await;

        // Disallowed channel message (must be hidden from scoped bot)
        writer
            .write_message(
                &"@account=secret_user :eve!e@host PRIVMSG #secret :top secret"
                    .parse()
                    .unwrap(),
            )
            .await
            .unwrap();

        // Allowed channel message with account-tag and full sender mask
        writer
            .write_message(
                &"@account=alice_acct :alice!u@example.org PRIVMSG #allowed :!kick troll"
                    .parse()
                    .unwrap(),
            )
            .await
            .unwrap();

        // Expect KICK and INVITE from the scoped bot
        let kick_msg = tokio::time::timeout(Duration::from_secs(5), reader.read_message())
            .await
            .expect("timeout waiting for KICK")
            .unwrap()
            .unwrap();
        assert_eq!(kick_msg.command, "KICK");
        assert_eq!(kick_msg.params, vec!["#allowed", "troll", "spam"]);

        let invite_msg = tokio::time::timeout(Duration::from_secs(5), reader.read_message())
            .await
            .expect("timeout waiting for INVITE")
            .unwrap()
            .unwrap();
        assert_eq!(invite_msg.command, "INVITE");
        assert_eq!(invite_msg.params, vec!["bob", "#allowed"]);
    });

    let opts = DaemonOptions {
        config_path: cfg_path,
        socket_override: Some(sock_path.clone()),
        pid_file_override: Some(xdg.runtime_dir.join("scoped.pid")),
        ephemeral: false,
        ephemeral_grace: Duration::from_secs(1),
        install_signal_handlers: false,
    };
    let runtime = DaemonRuntime::start_with_connector(opts, xdg, connector)
        .await
        .unwrap();
    let daemon_task = tokio::spawn(async move { runtime.run_until_shutdown().await.unwrap() });

    // Connect scoped bot with token over Unix socket + ignore_echo
    let mut bot = connect_unix(&sock_path).await.unwrap();
    let hello = send_rpc(
        &mut bot,
        1,
        methods::SESSION_HELLO,
        &SessionHelloParams {
            protocol_version: PROTOCOL_VERSION.into(),
            client_name: "modbot".into(),
            token: Some("bot-secret-token".into()),
            subscriptions: Some(SubscriptionFilter {
                networks: None,
                event_kinds: Some(vec!["message.received".into()]),
                targets: None,
                ignore_echo: true,
            }),
        },
    )
    .await;
    assert!(hello.error.is_none());

    // Forbidden RPCs for role=bot / deny_methods / disallowed target
    let shutdown_err = send_rpc(
        &mut bot,
        2,
        methods::DAEMON_SHUTDOWN,
        &serde_json::json!({}),
    )
    .await;
    assert_eq!(shutdown_err.error.unwrap().code, error_code::FORBIDDEN);

    let hist_err = send_rpc(
        &mut bot,
        3,
        methods::HISTORY_FETCH,
        &HistoryFetchParams {
            network: "botnet".into(),
            target: "#allowed".into(),
            before_id: None,
            after_id: None,
            before_ts_ms: None,
            after_ts_ms: None,
            limit: 10,
        },
    )
    .await;
    assert_eq!(hist_err.error.unwrap().code, error_code::FORBIDDEN);

    let raw_err = send_rpc(
        &mut bot,
        4,
        methods::MESSAGE_RAW,
        &MessageRawParams {
            network: "botnet".into(),
            line: "PING :x".into(),
        },
    )
    .await;
    assert_eq!(raw_err.error.unwrap().code, error_code::FORBIDDEN);

    let part_err = send_rpc(
        &mut bot,
        5,
        methods::CHANNEL_PART,
        &ChannelPartParams {
            network: "botnet".into(),
            channel: "#allowed".into(),
            reason: None,
        },
    )
    .await;
    assert_eq!(part_err.error.unwrap().code, error_code::FORBIDDEN);

    let wrong_target_err = send_rpc(
        &mut bot,
        6,
        methods::MESSAGE_SEND,
        &MessageSendParams {
            network: "botnet".into(),
            target: "#secret".into(),
            text: "nope".into(),
        },
    )
    .await;
    assert_eq!(wrong_target_err.error.unwrap().code, error_code::FORBIDDEN);

    // Bot receives ONLY #allowed message, with sender_mask + account populated
    let ev = read_next_event(&mut bot).await;
    match ev.event {
        IpcEvent::MessageReceived {
            network,
            target,
            sender,
            sender_mask,
            account,
            text,
            ..
        } => {
            assert_eq!(network, "botnet");
            assert_eq!(target, "#allowed");
            assert_eq!(sender.as_deref(), Some("alice"));
            assert_eq!(sender_mask.as_deref(), Some("alice!u@example.org"));
            assert_eq!(account.as_deref(), Some("alice_acct"));
            assert_eq!(text, "!kick troll");
        }
        other => panic!("expected message.received for #allowed, got {other:?}"),
    }

    // Allowed moderation RPCs: channel.kick & channel.invite
    let kick_resp = send_rpc(
        &mut bot,
        7,
        methods::CHANNEL_KICK,
        &ChannelKickParams {
            network: "botnet".into(),
            channel: "#allowed".into(),
            nick: "troll".into(),
            reason: Some("spam".into()),
        },
    )
    .await;
    assert!(kick_resp.error.is_none());

    let invite_resp = send_rpc(
        &mut bot,
        8,
        methods::CHANNEL_INVITE,
        &ChannelInviteParams {
            network: "botnet".into(),
            channel: "#allowed".into(),
            nick: "bob".into(),
        },
    )
    .await;
    assert!(invite_resp.error.is_none());

    ircd_task.await.unwrap();

    // Tokenless local Unix client still has admin role when require_token_on_unix = false
    let mut admin = connect_unix(&sock_path).await.unwrap();
    let admin_hello = send_rpc(
        &mut admin,
        1,
        methods::SESSION_HELLO,
        &SessionHelloParams {
            protocol_version: PROTOCOL_VERSION.into(),
            client_name: "local-tui".into(),
            token: None,
            subscriptions: None,
        },
    )
    .await;
    assert!(admin_hello.error.is_none());

    let shutdown_ok = send_rpc(
        &mut admin,
        2,
        methods::DAEMON_SHUTDOWN,
        &serde_json::json!({}),
    )
    .await;
    assert!(shutdown_ok.error.is_none());
    daemon_task.await.unwrap();
}

#[tokio::test]
async fn require_token_on_unix_rejects_tokenless_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    let xdg = test_xdg(tmp.path());
    std::fs::create_dir_all(&xdg.config_dir).unwrap();
    std::fs::create_dir_all(&xdg.runtime_dir).unwrap();

    let admin_tok_path = tmp.path().join("admin.token");
    std::fs::write(&admin_tok_path, "admin-only-token\n").unwrap();

    let sock_path = xdg.runtime_dir.join("strict.sock");
    let db_path = tmp.path().join("strict.db");
    let cfg_path = xdg.config_dir.join("daemon.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
[ipc]
unix_socket = "{sock}"
auth_token = {{ file = "{tok}" }}
require_token_on_unix = true

[storage]
db_path = "{db}"
"#,
            sock = sock_path.display(),
            tok = admin_tok_path.display(),
            db = db_path.display(),
        ),
    )
    .unwrap();

    let connector = Arc::new(MockIrcConnector::new());
    let opts = DaemonOptions {
        config_path: cfg_path,
        socket_override: Some(sock_path.clone()),
        pid_file_override: Some(xdg.runtime_dir.join("strict.pid")),
        ephemeral: false,
        ephemeral_grace: Duration::from_secs(1),
        install_signal_handlers: false,
    };
    let runtime = DaemonRuntime::start_with_connector(opts, xdg, connector)
        .await
        .unwrap();
    let daemon_task = tokio::spawn(async move { runtime.run_until_shutdown().await.unwrap() });

    let mut client = connect_unix(&sock_path).await.unwrap();
    let no_tok = send_rpc(
        &mut client,
        1,
        methods::SESSION_HELLO,
        &SessionHelloParams {
            protocol_version: PROTOCOL_VERSION.into(),
            client_name: "anon".into(),
            token: None,
            subscriptions: None,
        },
    )
    .await;
    assert_eq!(no_tok.error.unwrap().code, error_code::UNAUTHORIZED);

    let ok = send_rpc(
        &mut client,
        2,
        methods::SESSION_HELLO,
        &SessionHelloParams {
            protocol_version: PROTOCOL_VERSION.into(),
            client_name: "admin".into(),
            token: Some("admin-only-token".into()),
            subscriptions: None,
        },
    )
    .await;
    assert!(ok.error.is_none());

    let _ = send_rpc(
        &mut client,
        3,
        methods::DAEMON_SHUTDOWN,
        &serde_json::json!({}),
    )
    .await;
    daemon_task.await.unwrap();
}
