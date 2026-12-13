use std::collections::VecDeque;
use std::time::Duration;

use crusty_daemon::{DaemonOptions, DaemonRuntime, XdgPaths};
use crusty_ipc::{
    connect_unix, methods, ChannelJoinParams, ChannelPartParams, ChannelTopicParams,
    ConnectionPhaseDto, EventEnvelope, HistoryFetchParams, HistoryFetchResult, IpcConnection,
    IpcEvent, MessageActionParams, MessageSendParams, NetworkConnectParams,
    NetworkDisconnectParams, NickAwayParams, NickChangeParams, NickWhoisParams, RpcRequest,
    RpcResponse, SessionHelloParams, SubscriptionFilter, WireFrame, PROTOCOL_VERSION,
};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};

struct E2eClient<S: AsyncRead + AsyncWrite + Unpin> {
    conn: IpcConnection<S>,
    next_id: i64,
    buffered: VecDeque<EventEnvelope>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> E2eClient<S> {
    fn new(conn: IpcConnection<S>) -> Self {
        Self {
            conn,
            next_id: 1,
            buffered: VecDeque::new(),
        }
    }

    async fn rpc<P: serde::Serialize>(&mut self, method: &str, params: &P) -> RpcResponse {
        let id = self.next_id;
        self.next_id += 1;
        self.conn
            .send_request(RpcRequest::typed(id, method, params).unwrap())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match self
                    .conn
                    .read_frame()
                    .await
                    .expect("IPC read error")
                    .expect("IPC EOF while awaiting response")
                {
                    WireFrame::Response(resp) => return resp,
                    WireFrame::Notification(notif) if notif.method == methods::EVENT_PUSH => {
                        let env: EventEnvelope = serde_json::from_value(notif.params).unwrap();
                        self.buffered.push_back(env);
                    }
                    WireFrame::Notification(_) => {}
                    WireFrame::Request(_) => panic!("unexpected server request"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for RPC response to {method}"))
    }

    async fn rpc_ok<P: serde::Serialize>(&mut self, method: &str, params: &P) {
        let resp = self.rpc(method, params).await;
        assert!(
            resp.error.is_none(),
            "RPC {method} returned error: {:?}",
            resp.error
        );
    }

    async fn wait_event<F>(&mut self, label: &str, mut pred: F) -> EventEnvelope
    where
        F: FnMut(&IpcEvent) -> bool,
    {
        if let Some(pos) = self.buffered.iter().position(|e| pred(&e.event)) {
            let env = self.buffered.remove(pos).unwrap();
            return env;
        }
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match self
                    .conn
                    .read_frame()
                    .await
                    .expect("IPC read error")
                    .expect("IPC EOF while awaiting event")
                {
                    WireFrame::Notification(notif) if notif.method == methods::EVENT_PUSH => {
                        let env: EventEnvelope = serde_json::from_value(notif.params).unwrap();
                        if pred(&env.event) {
                            return env;
                        }
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for event: {label}"))
    }
}

async fn wait_for_tcp(addr: &str) {
    for attempt in 0..20 {
        match tokio::net::TcpStream::connect(addr).await {
            Ok(_) => return,
            Err(_) if attempt < 19 => tokio::time::sleep(Duration::from_millis(500)).await,
            Err(e) => panic!("Ergo IRCd at {addr} not reachable: {e}"),
        }
    }
}

/// Full-stack E2E test: `crustyd` (`DaemonRuntime` + `crusty-core` + `crusty-storage` + `crusty-ipc`)
/// against a live Dockerized Ergo IRCd (`ghcr.io/ergochat/ergo:stable`).
///
/// Exercises `/join` (+ auto `NAMES`), `/topic`, `PRIVMSG`, `/me`, `/nick`, `/whois` (including
/// default Crusty realname banner), `/away <reason>`, `/away` clear, `/part`, and `/disconnect`.
#[tokio::test]
#[ignore = "requires live Dockerized Ergo IRCd (set ERGO_ADDR)"]
async fn daemon_ergo_e2e_irc_commands() {
    let addr = std::env::var("ERGO_ADDR").unwrap_or_else(|_| "127.0.0.1:6667".into());
    let (host, port_str) = addr.rsplit_once(':').expect("ERGO_ADDR must be host:port");
    let port: u16 = port_str.parse().expect("valid port");

    wait_for_tcp(&addr).await;

    let tmp = tempfile::tempdir().unwrap();
    let xdg = XdgPaths {
        config_dir: tmp.path().join("config"),
        data_dir: tmp.path().join("data"),
        runtime_dir: tmp.path().join("run"),
    };
    std::fs::create_dir_all(&xdg.config_dir).unwrap();
    std::fs::create_dir_all(&xdg.data_dir).unwrap();
    std::fs::create_dir_all(&xdg.runtime_dir).unwrap();

    let cfg_path = xdg.default_config_path();
    let sock_path = xdg.default_socket_path();

    // Omit `realname` intentionally so we also verify the default Crusty WHOIS banner.
    let toml_cfg = format!(
        r#"
[networks.ergo]
server = "{host}"
port = {port}
tls = false
nick = "crustyd_e2e1"
username = "crustye2e"
auto_connect = false
channels = []
"#
    );
    std::fs::write(&cfg_path, toml_cfg).unwrap();

    let opts = DaemonOptions {
        config_path: cfg_path,
        socket_override: Some(sock_path.clone()),
        pid_file_override: Some(xdg.runtime_dir.join("crustyd.pid")),
        ephemeral: false,
        ephemeral_grace: Duration::from_secs(1),
        install_signal_handlers: false,
    };

    let runtime = DaemonRuntime::start(opts, xdg).await.unwrap();
    let daemon_task = tokio::spawn(async move { runtime.run_until_shutdown().await.unwrap() });

    let conn = connect_unix(&sock_path).await.unwrap();
    let mut client = E2eClient::new(conn);

    // 1. Handshake & subscribe to all events on "ergo"
    client
        .rpc_ok(
            methods::SESSION_HELLO,
            &SessionHelloParams {
                protocol_version: PROTOCOL_VERSION.into(),
                client_name: "daemon-ergo-e2e".into(),
                token: None,
                subscriptions: Some(SubscriptionFilter {
                    networks: Some(vec!["ergo".into()]),
                    event_kinds: None,
                    ..SubscriptionFilter::default()
                }),
            },
        )
        .await;

    // 2. Connect to Ergo
    client
        .rpc_ok(
            methods::NETWORK_CONNECT,
            &NetworkConnectParams {
                network: "ergo".into(),
            },
        )
        .await;
    client
        .wait_event("network.state_changed Registered", |ev| {
            matches!(
                ev,
                IpcEvent::NetworkStateChanged {
                    network,
                    phase: ConnectionPhaseDto::Registered,
                    nick,
                } if network == "ergo" && nick == "crustyd_e2e1"
            )
        })
        .await;

    // 3. /join #crusty-e2e-cmds + verify auto-NAMES
    let channel = "#crusty-e2e-cmds";
    client
        .rpc_ok(
            methods::CHANNEL_JOIN,
            &ChannelJoinParams {
                network: "ergo".into(),
                channel: channel.into(),
                key: None,
            },
        )
        .await;
    client
        .wait_event("channel.joined self", |ev| {
            matches!(
                ev,
                IpcEvent::ChannelJoined {
                    network,
                    channel: ch,
                    is_self: true,
                    ..
                } if network == "ergo" && ch == channel
            )
        })
        .await;
    client
        .wait_event("channel.names_updated", |ev| {
            matches!(
                ev,
                IpcEvent::ChannelNamesUpdated {
                    network,
                    channel: ch,
                    members,
                } if network == "ergo"
                    && ch == channel
                    && members.iter().any(|m| m.nick == "crustyd_e2e1")
            )
        })
        .await;

    // 4. /topic
    client
        .rpc_ok(
            methods::CHANNEL_TOPIC,
            &ChannelTopicParams {
                network: "ergo".into(),
                channel: channel.into(),
                topic: Some("Crusty E2E topic".into()),
            },
        )
        .await;
    client
        .wait_event("channel.topic updated", |ev| {
            matches!(
                ev,
                IpcEvent::ChannelTopic {
                    network,
                    channel: ch,
                    topic: Some(t),
                    ..
                } if network == "ergo" && ch == channel && t == "Crusty E2E topic"
            )
        })
        .await;

    // 5. Regular PRIVMSG (echo-message)
    client
        .rpc_ok(
            methods::MESSAGE_SEND,
            &MessageSendParams {
                network: "ergo".into(),
                target: channel.into(),
                text: "hello from daemon e2e".into(),
            },
        )
        .await;
    client
        .wait_event("message.received privmsg", |ev| {
            matches!(
                ev,
                IpcEvent::MessageReceived {
                    network,
                    target,
                    kind,
                    text,
                    ..
                } if network == "ergo"
                    && target == channel
                    && kind == "privmsg"
                    && text == "hello from daemon e2e"
            )
        })
        .await;

    // 6. /me (CTCP ACTION)
    client
        .rpc_ok(
            methods::MESSAGE_ACTION,
            &MessageActionParams {
                network: "ergo".into(),
                target: channel.into(),
                text: "waves at Ergo".into(),
            },
        )
        .await;
    client
        .wait_event("message.received action", |ev| {
            matches!(
                ev,
                IpcEvent::MessageReceived {
                    network,
                    target,
                    kind,
                    text,
                    ..
                } if network == "ergo"
                    && target == channel
                    && kind == "action"
                    && text == "waves at Ergo"
            )
        })
        .await;

    // 7. /nick change
    client
        .rpc_ok(
            methods::NICK_CHANGE,
            &NickChangeParams {
                network: "ergo".into(),
                nick: "crustyd_e2e2".into(),
            },
        )
        .await;
    client
        .wait_event("user.nick self", |ev| {
            matches!(
                ev,
                IpcEvent::UserNick {
                    network,
                    old_nick,
                    new_nick,
                    is_self: true,
                } if network == "ergo"
                    && old_nick == "crustyd_e2e1"
                    && new_nick == "crustyd_e2e2"
            )
        })
        .await;

    // 8. /whois self — verify 311 contains default Crusty banner and 318 completes
    client
        .rpc_ok(
            methods::NICK_WHOIS,
            &NickWhoisParams {
                network: "ergo".into(),
                nick: "crustyd_e2e2".into(),
            },
        )
        .await;
    let whois_user = client
        .wait_event("server.reply 311 WHOIS", |ev| {
            matches!(
                ev,
                IpcEvent::ServerReply {
                    network,
                    code,
                    ..
                } if network == "ergo" && code == "311"
            )
        })
        .await;
    if let IpcEvent::ServerReply { text, .. } = whois_user.event {
        assert!(
            text.contains("crusty ") && text.contains("github.com/rescue-cats/crusty"),
            "expected default Crusty WHOIS realname banner in 311 reply, got: {text}"
        );
    }
    client
        .wait_event("server.reply 318 End of WHOIS", |ev| {
            matches!(
                ev,
                IpcEvent::ServerReply {
                    network,
                    code,
                    ..
                } if network == "ergo" && code == "318"
            )
        })
        .await;

    // 9. /away <reason> -> 306 RPL_NOWAWAY
    client
        .rpc_ok(
            methods::NICK_AWAY,
            &NickAwayParams {
                network: "ergo".into(),
                message: Some("grabbing coffee".into()),
            },
        )
        .await;
    client
        .wait_event("server.reply 306 RPL_NOWAWAY", |ev| {
            matches!(
                ev,
                IpcEvent::ServerReply {
                    network,
                    code,
                    ..
                } if network == "ergo" && code == "306"
            )
        })
        .await;

    // 10. /away (clear) -> 305 RPL_UNAWAY
    client
        .rpc_ok(
            methods::NICK_AWAY,
            &NickAwayParams {
                network: "ergo".into(),
                message: None,
            },
        )
        .await;
    client
        .wait_event("server.reply 305 RPL_UNAWAY", |ev| {
            matches!(
                ev,
                IpcEvent::ServerReply {
                    network,
                    code,
                    ..
                } if network == "ergo" && code == "305"
            )
        })
        .await;

    // 11. /part
    client
        .rpc_ok(
            methods::CHANNEL_PART,
            &ChannelPartParams {
                network: "ergo".into(),
                channel: channel.into(),
                reason: Some("leaving e2e".into()),
            },
        )
        .await;
    client
        .wait_event("channel.parted self", |ev| {
            matches!(
                ev,
                IpcEvent::ChannelParted {
                    network,
                    channel: ch,
                    is_self: true,
                    ..
                } if network == "ergo" && ch == channel
            )
        })
        .await;

    // 12. /disconnect
    client
        .rpc_ok(
            methods::NETWORK_DISCONNECT,
            &NetworkDisconnectParams {
                network: "ergo".into(),
                reason: Some("e2e complete".into()),
            },
        )
        .await;
    client
        .wait_event("network.state_changed Disconnected", |ev| {
            matches!(
                ev,
                IpcEvent::NetworkStateChanged {
                    network,
                    phase: ConnectionPhaseDto::Disconnected,
                    ..
                } if network == "ergo"
            )
        })
        .await;

    // Cleanly shut down daemon
    client.rpc_ok(methods::DAEMON_SHUTDOWN, &json!({})).await;
    daemon_task.await.unwrap();
}

/// Verifies disconnect -> reconnect -> channel rejoin against live Ergo IRCd does not
/// duplicate stored messages in SQLite when Ergo replays channel history on join.
#[tokio::test]
#[ignore = "requires live Dockerized Ergo IRCd (set ERGO_ADDR)"]
async fn daemon_ergo_e2e_reconnect_and_history_dedup() {
    let addr = std::env::var("ERGO_ADDR").unwrap_or_else(|_| "127.0.0.1:6667".into());
    let (host, port_str) = addr.rsplit_once(':').expect("ERGO_ADDR must be host:port");
    let port: u16 = port_str.parse().expect("valid port");

    wait_for_tcp(&addr).await;

    let tmp = tempfile::tempdir().unwrap();
    let xdg = XdgPaths {
        config_dir: tmp.path().join("config"),
        data_dir: tmp.path().join("data"),
        runtime_dir: tmp.path().join("run"),
    };
    std::fs::create_dir_all(&xdg.config_dir).unwrap();
    std::fs::create_dir_all(&xdg.data_dir).unwrap();
    std::fs::create_dir_all(&xdg.runtime_dir).unwrap();

    let cfg_path = xdg.default_config_path();
    let sock_path = xdg.default_socket_path();

    let toml_cfg = format!(
        r#"
[networks.ergo]
server = "{host}"
port = {port}
tls = false
nick = "crustyd_dedup"
username = "crustydedup"
auto_connect = false
channels = []
"#
    );
    std::fs::write(&cfg_path, toml_cfg).unwrap();

    let opts = DaemonOptions {
        config_path: cfg_path,
        socket_override: Some(sock_path.clone()),
        pid_file_override: Some(xdg.runtime_dir.join("crustyd.pid")),
        ephemeral: false,
        ephemeral_grace: Duration::from_secs(1),
        install_signal_handlers: false,
    };

    let runtime = DaemonRuntime::start(opts, xdg).await.unwrap();
    let daemon_task = tokio::spawn(async move { runtime.run_until_shutdown().await.unwrap() });

    let conn = connect_unix(&sock_path).await.unwrap();
    let mut client = E2eClient::new(conn);

    client
        .rpc_ok(
            methods::SESSION_HELLO,
            &SessionHelloParams {
                protocol_version: PROTOCOL_VERSION.into(),
                client_name: "daemon-ergo-dedup-e2e".into(),
                token: None,
                subscriptions: Some(SubscriptionFilter {
                    networks: Some(vec!["ergo".into()]),
                    event_kinds: None,
                    ..SubscriptionFilter::default()
                }),
            },
        )
        .await;

    let channel = "#crusty-e2e-dedup";
    let unique_text = format!(
        "dedup-probe-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    );

    // 1. Connect, join channel, send a unique message
    client
        .rpc_ok(
            methods::NETWORK_CONNECT,
            &NetworkConnectParams {
                network: "ergo".into(),
            },
        )
        .await;
    client
        .wait_event("initial Registered", |ev| {
            matches!(
                ev,
                IpcEvent::NetworkStateChanged {
                    network,
                    phase: ConnectionPhaseDto::Registered,
                    ..
                } if network == "ergo"
            )
        })
        .await;

    client
        .rpc_ok(
            methods::CHANNEL_JOIN,
            &ChannelJoinParams {
                network: "ergo".into(),
                channel: channel.into(),
                key: None,
            },
        )
        .await;
    client
        .wait_event("initial ChannelJoined", |ev| {
            matches!(
                ev,
                IpcEvent::ChannelJoined {
                    network,
                    channel: ch,
                    is_self: true,
                    ..
                } if network == "ergo" && ch == channel
            )
        })
        .await;

    client
        .rpc_ok(
            methods::MESSAGE_SEND,
            &MessageSendParams {
                network: "ergo".into(),
                target: channel.into(),
                text: unique_text.clone(),
            },
        )
        .await;
    client
        .wait_event("echoed privmsg", |ev| {
            matches!(
                ev,
                IpcEvent::MessageReceived {
                    network,
                    target,
                    text,
                    ..
                } if network == "ergo" && target == channel && text == &unique_text
            )
        })
        .await;

    // 2. Disconnect, reconnect, and rejoin (triggers Ergo history replay on join)
    client
        .rpc_ok(
            methods::NETWORK_DISCONNECT,
            &NetworkDisconnectParams {
                network: "ergo".into(),
                reason: Some("testing reconnect dedup".into()),
            },
        )
        .await;
    client
        .wait_event("Disconnected", |ev| {
            matches!(
                ev,
                IpcEvent::NetworkStateChanged {
                    network,
                    phase: ConnectionPhaseDto::Disconnected,
                    ..
                } if network == "ergo"
            )
        })
        .await;
    // Discard any stale buffered events from the first session (e.g. duplicate Registered
    // notifications from PhaseChanged + Registered) before reconnecting.
    client.buffered.clear();

    client
        .rpc_ok(
            methods::NETWORK_CONNECT,
            &NetworkConnectParams {
                network: "ergo".into(),
            },
        )
        .await;
    client
        .wait_event("reconnected Registered", |ev| {
            matches!(
                ev,
                IpcEvent::NetworkStateChanged {
                    network,
                    phase: ConnectionPhaseDto::Registered,
                    ..
                } if network == "ergo"
            )
        })
        .await;

    client
        .rpc_ok(
            methods::CHANNEL_JOIN,
            &ChannelJoinParams {
                network: "ergo".into(),
                channel: channel.into(),
                key: None,
            },
        )
        .await;
    client
        .wait_event("rejoined ChannelJoined", |ev| {
            matches!(
                ev,
                IpcEvent::ChannelJoined {
                    network,
                    channel: ch,
                    is_self: true,
                    ..
                } if network == "ergo" && ch == channel
            )
        })
        .await;

    // Allow brief storage flush after any replay batch
    tokio::time::sleep(Duration::from_millis(500)).await;

    // 3. Query SQLite history via IPC and assert unique_text was stored exactly once
    let resp = client
        .rpc(
            methods::HISTORY_FETCH,
            &HistoryFetchParams {
                network: "ergo".into(),
                target: channel.into(),
                limit: 50,
                before_id: None,
                after_id: None,
                before_ts_ms: None,
                after_ts_ms: None,
            },
        )
        .await;
    assert!(
        resp.error.is_none(),
        "history.fetch failed: {:?}",
        resp.error
    );
    let history: HistoryFetchResult = serde_json::from_value(resp.result.unwrap()).unwrap();
    let matches = history
        .messages
        .iter()
        .filter(|m| m.body == unique_text)
        .count();
    assert_eq!(
        matches, 1,
        "expected unique message to appear exactly once after reconnect replay, found {matches}"
    );

    client.rpc_ok(methods::DAEMON_SHUTDOWN, &json!({})).await;
    daemon_task.await.unwrap();
}
