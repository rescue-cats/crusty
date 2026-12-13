use std::time::Duration;

use crusty_ipc::{
    bind_tls, methods, ChannelListResult, ChannelNamesResult, HistoryFetchParams,
    HistoryFetchResult, HistoryMessageDto, IpcTlsServerConfig, NetworkListResult, RpcError,
    RpcResponse, SessionHelloParams, SessionHelloResult, SessionPingResult, WireFrame,
    PROTOCOL_VERSION,
};
use crusty_tui::app::resync_after_reconnect;
use crusty_tui::{
    AppState, BufferId, DisplayMessage, IpcClient, LayoutConfig, TokenSource, TuiConfig,
    XdgTuiPaths,
};
use serde_json::json;
use sha2::{Digest, Sha256};

fn generate_test_cert() -> (Vec<u8>, Vec<u8>, String) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into(), "127.0.0.1".into()])
        .expect("generate self-signed cert");
    let der = cert.cert.der().as_ref();
    let fp = Sha256::digest(der);
    let fp_hex = fp.iter().map(|b| format!("{b:02x}")).collect::<String>();
    (
        cert.cert.pem().into_bytes(),
        cert.key_pair.serialize_pem().into_bytes(),
        fp_hex,
    )
}

#[tokio::test]
async fn tui_ipc_client_connects_over_tls13_with_pinned_cert_and_token() {
    let (cert_pem, key_pem, fp_hex) = generate_test_cert();
    let expected_token = "super-secret-remote-token";

    let listener = bind_tls("127.0.0.1:0", &IpcTlsServerConfig { cert_pem, key_pem })
        .await
        .expect("bind TLS 1.3 IPC listener");
    let port = listener.local_addr().unwrap().port();

    // Spawn a minimal TLS 1.3 IPC server accepting up to 3 connections:
    // 1) valid pin + valid token -> succeeds
    // 2) wrong pin -> TLS handshake fails on client
    // 3) valid pin + wrong token -> auth rejected by server
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let Ok((tcp, _, acceptor)) = listener.accept_tcp().await else {
                break;
            };
            let Ok(mut conn) = crusty_ipc::TlsIpcListener::handshake(
                acceptor,
                tcp,
                crusty_ipc::DEFAULT_MAX_FRAME_LEN,
            )
            .await
            else {
                // Expected when client rejects mismatched SHA-256 pin.
                continue;
            };

            while let Ok(Some(frame)) = conn.read_frame().await {
                let WireFrame::Request(req) = frame else {
                    continue;
                };
                match req.method.as_str() {
                    methods::SESSION_HELLO => {
                        let params: SessionHelloParams =
                            serde_json::from_value(req.params).unwrap();
                        if params.token.as_deref() != Some(expected_token) {
                            let _ = conn
                                .send_response(RpcResponse::err(
                                    req.id,
                                    RpcError::unauthorized("invalid token"),
                                ))
                                .await;
                            break;
                        }
                        let hello = SessionHelloResult {
                            server_version: "0.1.0-test".into(),
                            protocol_version: PROTOCOL_VERSION.into(),
                            session_id: "tls-sess-1".into(),
                            last_seq: 0,
                        };
                        conn.send_response(RpcResponse::ok(req.id, &hello).unwrap())
                            .await
                            .unwrap();
                    }
                    methods::SESSION_PING => {
                        let res = SessionPingResult {
                            ts: "2026-12-13T00:00:00Z".into(),
                        };
                        conn.send_response(RpcResponse::ok(req.id, &res).unwrap())
                            .await
                            .unwrap();
                    }
                    _ => {
                        conn.send_response(RpcResponse::ok(req.id, &json!({"ok": true})).unwrap())
                            .await
                            .unwrap();
                    }
                }
            }
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let token_path = tmp.path().join("ipc.token");
    std::fs::write(&token_path, format!("{expected_token}\n")).unwrap();
    let xdg = XdgTuiPaths {
        config_dir: tmp.path().join("config"),
        runtime_dir: tmp.path().join("run"),
    };

    // 1. Valid pinned SHA-256 + valid token file -> connects and completes RPCs.
    let mut cfg = TuiConfig::default();
    cfg.connection.endpoint = Some(format!("tls://127.0.0.1:{port}"));
    cfg.connection.tls_pinned_sha256 = vec![fp_hex.clone()];
    cfg.connection.token = Some(TokenSource::File { file: token_path });
    cfg.connection.auto_spawn = false;

    let (client, hello, _events) = tokio::time::timeout(
        Duration::from_secs(5),
        IpcClient::connect_or_spawn(&cfg, &xdg, None, false, "tui-tls-test"),
    )
    .await
    .expect("connect timeout")
    .expect("TLS 1.3 connect with pinned cert and valid token should succeed");
    assert_eq!(hello.session_id, "tls-sess-1");

    let ping: SessionPingResult = client
        .call(methods::SESSION_PING, &json!({}))
        .await
        .expect("session.ping over TLS 1.3 should succeed");
    assert_eq!(ping.ts, "2026-12-13T00:00:00Z");
    drop(client);

    // 2. Wrong pinned SHA-256 fingerprint -> rejected at TLS handshake.
    let mut bad_pin_cfg = cfg.clone();
    bad_pin_cfg.connection.tls_pinned_sha256 = vec!["0".repeat(64)];
    let bad_pin_err =
        match IpcClient::connect_or_spawn(&bad_pin_cfg, &xdg, None, false, "tui-tls-bad").await {
            Ok(_) => panic!("mismatched SHA-256 pin must be rejected"),
            Err(e) => e,
        };
    assert!(
        bad_pin_err.to_string().to_lowercase().contains("tls")
            || bad_pin_err.to_string().to_lowercase().contains("cert")
            || bad_pin_err.to_string().to_lowercase().contains("pin"),
        "expected TLS/cert error, got: {bad_pin_err}"
    );

    // 3. Valid pin + wrong token -> rejected by server auth.
    let bad_token_path = tmp.path().join("bad.token");
    std::fs::write(&bad_token_path, "wrong-token\n").unwrap();
    let mut bad_tok_cfg = cfg;
    bad_tok_cfg.connection.token = Some(TokenSource::File {
        file: bad_token_path,
    });
    let bad_tok_err =
        match IpcClient::connect_or_spawn(&bad_tok_cfg, &xdg, None, false, "tui-tls-bad-tok").await
        {
            Ok(_) => panic!("invalid bearer token must be rejected"),
            Err(e) => e,
        };
    assert!(
        bad_tok_err.to_string().contains("invalid token")
            || bad_tok_err.to_string().contains("-32000"),
        "expected unauthorized error, got: {bad_tok_err}"
    );

    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
}

#[tokio::test]
async fn resync_after_reconnect_fetches_missed_messages_and_deduplicates() {
    let (cert_pem, key_pem, fp_hex) = generate_test_cert();
    let listener = bind_tls("127.0.0.1:0", &IpcTlsServerConfig { cert_pem, key_pem })
        .await
        .expect("bind TLS 1.3 IPC listener");
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (tcp, _, acceptor) = listener.accept_tcp().await.unwrap();
        let mut conn =
            crusty_ipc::TlsIpcListener::handshake(acceptor, tcp, crusty_ipc::DEFAULT_MAX_FRAME_LEN)
                .await
                .unwrap();

        while let Ok(Some(frame)) = conn.read_frame().await {
            let WireFrame::Request(req) = frame else {
                continue;
            };
            match req.method.as_str() {
                methods::SESSION_HELLO => {
                    let hello = SessionHelloResult {
                        server_version: "0.1.0-test".into(),
                        protocol_version: PROTOCOL_VERSION.into(),
                        session_id: "resync-sess-1".into(),
                        last_seq: 42,
                    };
                    conn.send_response(RpcResponse::ok(req.id, &hello).unwrap())
                        .await
                        .unwrap();
                }
                methods::NETWORK_LIST => {
                    let res = NetworkListResult { networks: vec![] };
                    conn.send_response(RpcResponse::ok(req.id, &res).unwrap())
                        .await
                        .unwrap();
                }
                methods::CHANNEL_LIST => {
                    let res = ChannelListResult { channels: vec![] };
                    conn.send_response(RpcResponse::ok(req.id, &res).unwrap())
                        .await
                        .unwrap();
                }
                methods::CHANNEL_NAMES => {
                    let res = ChannelNamesResult {
                        network: "libera".into(),
                        channel: "#rust".into(),
                        members: vec![],
                    };
                    conn.send_response(RpcResponse::ok(req.id, &res).unwrap())
                        .await
                        .unwrap();
                }
                methods::HISTORY_FETCH => {
                    let params: HistoryFetchParams = serde_json::from_value(req.params).unwrap();
                    let messages = if params.target == "#rust" {
                        assert_eq!(params.after_id, Some(10));
                        vec![
                            // Include duplicate id 10 to verify dedup
                            HistoryMessageDto {
                                id: 10,
                                network: "libera".into(),
                                target: "#rust".into(),
                                ts_ms: 1000,
                                msgid: Some("m10".into()),
                                kind: "privmsg".into(),
                                sender_nick: Some("alice".into()),
                                body: "before sleep".into(),
                                tags: Default::default(),
                                is_highlight: false,
                            },
                            HistoryMessageDto {
                                id: 11,
                                network: "libera".into(),
                                target: "#rust".into(),
                                ts_ms: 2000,
                                msgid: Some("m11".into()),
                                kind: "privmsg".into(),
                                sender_nick: Some("bob".into()),
                                body: "missed while asleep".into(),
                                tags: Default::default(),
                                is_highlight: false,
                            },
                        ]
                    } else {
                        assert_eq!(params.after_id, Some(20));
                        vec![HistoryMessageDto {
                            id: 21,
                            network: "libera".into(),
                            target: "#linux".into(),
                            ts_ms: 3000,
                            msgid: Some("m21".into()),
                            kind: "privmsg".into(),
                            sender_nick: Some("carol".into()),
                            body: "ping you while asleep!".into(),
                            tags: Default::default(),
                            is_highlight: true,
                        }]
                    };
                    let res = HistoryFetchResult { messages };
                    conn.send_response(RpcResponse::ok(req.id, &res).unwrap())
                        .await
                        .unwrap();
                }
                _ => {
                    conn.send_response(RpcResponse::ok(req.id, &json!({"ok": true})).unwrap())
                        .await
                        .unwrap();
                }
            }
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let xdg = XdgTuiPaths {
        config_dir: tmp.path().join("config"),
        runtime_dir: tmp.path().join("run"),
    };
    let mut cfg = TuiConfig::default();
    cfg.connection.endpoint = Some(format!("tls://127.0.0.1:{port}"));
    cfg.connection.tls_pinned_sha256 = vec![fp_hex];
    cfg.connection.auto_spawn = false;

    let (client, _hello, _events) =
        IpcClient::connect_or_spawn(&cfg, &xdg, None, false, "tui-resync-test")
            .await
            .unwrap();

    let mut state = AppState::new(LayoutConfig::default());
    let rust_id = BufferId::new("libera", "#rust");
    let linux_id = BufferId::new("libera", "#linux");
    state.ensure_buffer("libera", "#rust");
    state.ensure_buffer("libera", "#linux");

    {
        let buf = state.buffers.get_mut(&rust_id).unwrap();
        buf.history_loaded = true;
        buf.messages.push(DisplayMessage {
            id: Some(10),
            msgid: Some("m10".into()),
            ts_ms: 1000,
            sender: Some("alice".into()),
            kind: "privmsg".into(),
            text: "before sleep".into(),
            is_highlight: false,
            is_echo: false,
        });
    }
    {
        let buf = state.buffers.get_mut(&linux_id).unwrap();
        buf.history_loaded = true;
        buf.messages.push(DisplayMessage {
            id: Some(20),
            msgid: Some("m20".into()),
            ts_ms: 1500,
            sender: Some("dave".into()),
            kind: "privmsg".into(),
            text: "older linux msg".into(),
            is_highlight: false,
            is_echo: false,
        });
    }
    state.select_buffer(rust_id.clone());

    resync_after_reconnect(&client, &mut state).await;

    let rust_buf = state.buffers.get(&rust_id).unwrap();
    assert_eq!(
        rust_buf.messages.len(),
        2,
        "duplicate id 10 must be deduped"
    );
    assert_eq!(rust_buf.messages[1].text, "missed while asleep");
    assert!(!rust_buf.history_exhausted);
    assert_eq!(rust_buf.unread_count, 0);

    let linux_buf = state.buffers.get(&linux_id).unwrap();
    assert_eq!(linux_buf.messages.len(), 2);
    assert_eq!(linux_buf.messages[1].text, "ping you while asleep!");
    assert!(!linux_buf.history_exhausted);
    assert_eq!(linux_buf.unread_count, 1);
    assert!(linux_buf.has_highlight);

    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
}
