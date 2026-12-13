use std::collections::BTreeMap;

use crusty_ipc::{
    in_memory_pair, methods, ChannelMemberDto, ConnectionPhaseDto, DaemonStatusResult,
    EventEnvelope, HistoryFetchResult, HistoryMessageDto, IpcEvent, MessageSendParams,
    NetworkListResult, NetworkSummary, RpcResponse, SessionHelloResult, WireFrame,
    PROTOCOL_VERSION,
};
use crusty_tui::app::handle_action;
use crusty_tui::ctl::{run_ctl, CtlCommand};
use crusty_tui::ui;
use crusty_tui::{
    Action, AppState, BufferId, CommandRegistry, DisplayMessage, FocusedPane, IpcClient,
    LayoutConfig, Theme,
};
use ratatui::backend::TestBackend;
use ratatui::Terminal;

fn render_to_string(state: &AppState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    let theme = Theme::default();
    terminal
        .draw(|frame| ui::draw(frame, state, &theme))
        .unwrap();

    let buf = terminal.backend().buffer();
    let mut lines = Vec::with_capacity(height as usize);
    for y in 0..height {
        let mut row = String::with_capacity(width as usize);
        for x in 0..width {
            row.push_str(buf[(x, y)].symbol());
        }
        lines.push(row.trim_end().to_string());
    }
    lines.join("\n")
}

fn sample_state() -> AppState {
    let mut state = AppState::new(LayoutConfig::default());
    state.apply_network_list(NetworkListResult {
        networks: vec![
            NetworkSummary {
                name: "libera".into(),
                phase: ConnectionPhaseDto::Registered,
                nick: "me".into(),
                server: "irc.libera.chat".into(),
                port: 6697,
                tls: true,
                active_caps: vec!["server-time".into()],
                channels: vec!["#rust".into(), "#linux".into()],
            },
            NetworkSummary {
                name: "oftc".into(),
                phase: ConnectionPhaseDto::Disconnected,
                nick: "me".into(),
                server: "irc.oftc.net".into(),
                port: 6697,
                tls: true,
                active_caps: vec![],
                channels: vec![],
            },
        ],
    });
    state.networks.get_mut("oftc").unwrap().collapsed = true;

    let rust_id = BufferId::new("libera", "#rust");
    state.select_buffer(rust_id.clone());

    {
        let rust_buf = state.buffers.get_mut(&rust_id).unwrap();
        rust_buf.topic = Some("Rust programming language".into());
        rust_buf.modes = "+nt".into();
        rust_buf.members = vec![
            ChannelMemberDto {
                nick: "charlie".into(),
                prefixes: vec![],
                account: None,
                away: Some("AFK".into()),
            },
            ChannelMemberDto {
                nick: "alice".into(),
                prefixes: vec!['@'],
                account: None,
                away: None,
            },
            ChannelMemberDto {
                nick: "bob".into(),
                prefixes: vec!['+'],
                account: None,
                away: None,
            },
        ];
        rust_buf.sort_members();

        // 2026-12-11T18:01:00Z = 1797012060000 ms
        rust_buf.messages.push(DisplayMessage {
            id: Some(1),
            msgid: None,
            ts_ms: 1_797_012_060_000,
            sender: Some("bob".into()),
            kind: "privmsg".into(),
            text: "anyone tried ratatui?".into(),
            is_highlight: false,
            is_echo: false,
        });
        rust_buf.messages.push(DisplayMessage {
            id: Some(2),
            msgid: None,
            ts_ms: 1_797_012_120_000,
            sender: Some("alice".into()),
            kind: "privmsg".into(),
            text: "yes, works great".into(),
            is_highlight: false,
            is_echo: false,
        });
        rust_buf.last_read_index = Some(2);
        rust_buf.messages.push(DisplayMessage {
            id: Some(3),
            msgid: None,
            ts_ms: 1_797_012_240_000,
            sender: Some("charlie".into()),
            kind: "privmsg".into(),
            text: "me: check this out".into(),
            is_highlight: true,
            is_echo: false,
        });
    }

    // Add unread highlight to #linux so buffer tree shows badge
    let linux_id = BufferId::new("libera", "#linux");
    state.buffers.get_mut(&linux_id).unwrap().push_message(
        DisplayMessage {
            id: Some(4),
            msgid: None,
            ts_ms: 1_797_012_300_000,
            sender: Some("dave".into()),
            kind: "privmsg".into(),
            text: "ping me".into(),
            is_highlight: true,
            is_echo: false,
        },
        false,
    );

    state.input.text = "hello #rust".into();
    state.input.cursor = state.input.text.len();
    state
}

#[test]
fn three_pane_layout_and_responsive_nicklist_autohide() {
    let state = sample_state();

    // Wide terminal (110x14 >= nicklist_min_width 100): all 3 panes visible
    let wide = render_to_string(&state, 110, 14);
    assert!(wide.contains("Buffers"));
    assert!(wide.contains("▾ libera"));
    assert!(wide.contains("#linux [1]*"));
    assert!(wide.contains("#rust — Rust programming language"));
    assert!(wide.contains("unread"));
    assert!(wide.contains("Users (3)"));
    assert!(wide.contains("@alice"));
    assert!(wide.contains("+bob"));
    assert!(wide.contains("charlie"));
    assert!(wide.contains("[libera/#rust] [nick: me] [+nt] [connected] [unread: 1]"));
    assert!(wide.contains("> hello #rust"));

    // Verify prefix ordering in nicklist (@alice before +bob before charlie)
    let pos_alice = wide.find("@alice").unwrap();
    let pos_bob = wide.find("+bob").unwrap();
    let pos_charlie = wide.find(" charlie").unwrap();
    assert!(pos_alice < pos_bob && pos_bob < pos_charlie);

    // Narrow terminal (80x14 < nicklist_min_width 100): nicklist auto-hidden
    let narrow = render_to_string(&state, 80, 14);
    assert!(narrow.contains("Buffers"));
    assert!(narrow.contains("#rust — Rust programming language"));
    assert!(!narrow.contains("Users (3)"));

    // Toggle buffer tree off -> only center chat pane remains
    let mut no_tree = state.clone();
    no_tree.layout.show_buffer_tree = false;
    no_tree.layout.show_nicklist = false;
    let chat_only = render_to_string(&no_tree, 80, 14);
    assert!(!chat_only.contains("Buffers"));
    assert!(!chat_only.contains("Users (3)"));
    assert!(chat_only.contains("#rust — Rust programming language"));

    // Inline insta snapshots for deterministic status bar rendering
    insta::assert_snapshot!(
        wide.lines().nth(10).unwrap(),
        @" [libera/#rust] [nick: me] [+nt] [connected] [unread: 1]"
    );
    insta::assert_snapshot!(
        narrow.lines().nth(10).unwrap(),
        @" [libera/#rust] [nick: me] [+nt] [connected] [unread: 1]"
    );
}

#[tokio::test]
async fn ipc_client_mock_server_events_actions_and_ctl_round_trip() {
    let (client_conn, mut server_conn) = in_memory_pair(16 * 1024);

    let server_task = tokio::spawn(async move {
        // 1. session.hello
        let Some(WireFrame::Request(hello)) = server_conn.read_frame().await.unwrap() else {
            panic!("expected session.hello");
        };
        assert_eq!(hello.method, methods::SESSION_HELLO);
        server_conn
            .send_response(
                RpcResponse::ok(
                    hello.id,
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

        // Push a live message.received event concurrently
        server_conn
            .send_event(&EventEnvelope {
                seq: 1,
                ts: "2026-12-11T18:05:00Z".into(),
                event: IpcEvent::MessageReceived {
                    network: "libera".into(),
                    target: "#rust".into(),
                    sender: Some("alice".into()),
                    sender_mask: None,
                    account: None,
                    kind: "privmsg".into(),
                    text: "live push message".into(),
                    msgid: Some("m-99".into()),
                    server_time: None,
                    tags: BTreeMap::new(),
                    is_highlight: false,
                    is_echo: false,
                },
            })
            .await
            .unwrap();

        // 2. daemon.status (via crusty ctl status)
        let Some(WireFrame::Request(st_req)) = server_conn.read_frame().await.unwrap() else {
            panic!("expected daemon.status");
        };
        assert_eq!(st_req.method, methods::DAEMON_STATUS);
        server_conn
            .send_response(
                RpcResponse::ok(
                    st_req.id,
                    &DaemonStatusResult {
                        version: "0.1.0".into(),
                        protocol_version: PROTOCOL_VERSION.into(),
                        uptime_secs: 42,
                        connected_networks: 1,
                        active_ipc_sessions: 1,
                        bouncer_enabled: false,
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();

        // 3. message.send (via TUI Action::SubmitInput)
        let Some(WireFrame::Request(send_req)) = server_conn.read_frame().await.unwrap() else {
            panic!("expected message.send");
        };
        assert_eq!(send_req.method, methods::MESSAGE_SEND);
        let send_p: MessageSendParams = serde_json::from_value(send_req.params).unwrap();
        assert_eq!(send_p.network, "libera");
        assert_eq!(send_p.target, "#rust");
        assert_eq!(send_p.text, "hello from tui");
        server_conn
            .send_response(RpcResponse::ok(send_req.id, &serde_json::json!({})).unwrap())
            .await
            .unwrap();

        // 4. history.fetch (via crusty ctl history)
        let Some(WireFrame::Request(hist_req)) = server_conn.read_frame().await.unwrap() else {
            panic!("expected history.fetch");
        };
        assert_eq!(hist_req.method, methods::HISTORY_FETCH);
        server_conn
            .send_response(
                RpcResponse::ok(
                    hist_req.id,
                    &HistoryFetchResult {
                        messages: vec![HistoryMessageDto {
                            id: 7,
                            network: "libera".into(),
                            target: "#rust".into(),
                            ts_ms: 1_797_012_060_000,
                            msgid: None,
                            kind: "privmsg".into(),
                            sender_nick: Some("bob".into()),
                            body: "stored backlog".into(),
                            tags: BTreeMap::new(),
                            is_highlight: false,
                        }],
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();
    });

    let (client, hello, mut event_rx) =
        IpcClient::from_connection(client_conn, "crusty-tui", None, None)
            .await
            .unwrap();
    assert_eq!(hello.session_id, "sess-1");

    // Verify push event arrives and updates AppState
    let mut state = AppState::new(LayoutConfig::default());
    let ev = event_rx.recv().await.unwrap();
    state.apply_event(ev);
    let rust_id = BufferId::new("libera", "#rust");
    assert_eq!(state.buffers[&rust_id].messages.len(), 1);
    assert_eq!(
        state.buffers[&rust_id].messages[0].text,
        "live push message"
    );

    // Verify crusty ctl status (human + json)
    let status_out = run_ctl(&client, CtlCommand::Status, false).await.unwrap();
    assert!(status_out.contains("uptime=42s"));
    assert!(status_out.contains("networks=1"));

    // Verify TUI Action::SubmitInput dispatches message.send RPC
    let registry = CommandRegistry::with_defaults();
    state.select_buffer(rust_id);
    state.input.text = "hello from tui".into();
    state.input.cursor = state.input.text.len();
    handle_action(Action::SubmitInput, &mut state, &client, &registry).await;

    // Verify crusty ctl history
    let hist_out = run_ctl(
        &client,
        CtlCommand::History {
            network: "libera".into(),
            target: "#rust".into(),
            limit: 10,
        },
        false,
    )
    .await
    .unwrap();
    assert!(hist_out.contains("[7] <bob> stored backlog"));

    server_task.await.unwrap();
}

#[tokio::test]
async fn alt_left_right_focus_and_nicklist_enter_opens_query() {
    let (client_conn, mut server_conn) = in_memory_pair(64 * 1024);

    let server_task = tokio::spawn(async move {
        // 1. session.hello
        let Some(WireFrame::Request(req)) = server_conn.read_frame().await.unwrap() else {
            panic!("expected session.hello");
        };
        server_conn
            .send_response(
                RpcResponse::ok(
                    req.id,
                    &SessionHelloResult {
                        server_version: "0.1.0".into(),
                        protocol_version: PROTOCOL_VERSION.into(),
                        session_id: "sess-nav".into(),
                        last_seq: 0,
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();

        // Drain any sync RPCs (history.fetch / history.mark_read) triggered when opening the DM
        while let Ok(Some(WireFrame::Request(r))) = server_conn.read_frame().await {
            let payload = match r.method.as_str() {
                methods::HISTORY_FETCH => serde_json::to_value(HistoryFetchResult {
                    messages: Vec::new(),
                })
                .unwrap(),
                _ => serde_json::json!({"ok": true}),
            };
            let _ = server_conn
                .send_response(RpcResponse::ok(r.id, &payload).unwrap())
                .await;
        }
    });

    let (client, _, _event_rx) = IpcClient::from_connection(client_conn, "crusty-tui", None, None)
        .await
        .unwrap();
    let registry = CommandRegistry::with_defaults();
    let mut state = sample_state();

    // Start in Chat on #rust with sorted members: @alice, +bob, charlie
    assert_eq!(state.focused_pane, FocusedPane::Chat);

    // Alt+Left -> BufferTree, Alt+Right -> Chat, Alt+Right -> Nicklist
    handle_action(Action::FocusLeft, &mut state, &client, &registry).await;
    assert_eq!(state.focused_pane, FocusedPane::BufferTree);
    handle_action(Action::FocusRight, &mut state, &client, &registry).await;
    assert_eq!(state.focused_pane, FocusedPane::Chat);
    handle_action(Action::FocusRight, &mut state, &client, &registry).await;
    assert_eq!(state.focused_pane, FocusedPane::Nicklist);

    // Down twice -> selects "charlie", Up once -> selects "bob"
    handle_action(Action::HistoryNext, &mut state, &client, &registry).await;
    handle_action(Action::HistoryNext, &mut state, &client, &registry).await;
    assert_eq!(
        state.selected_nick(),
        Some(("libera".into(), "charlie".into()))
    );
    handle_action(Action::HistoryPrev, &mut state, &client, &registry).await;
    assert_eq!(state.selected_nick(), Some(("libera".into(), "bob".into())));

    // Enter on nicklist -> opens DM buffer with "bob" and returns focus to Chat
    handle_action(Action::SubmitInput, &mut state, &client, &registry).await;
    assert_eq!(state.active_buffer, Some(BufferId::new("libera", "bob")));
    assert_eq!(state.focused_pane, FocusedPane::Chat);

    // ChannelMode with user prefix (+o nick) must not overwrite status bar channel flags
    state.apply_event(EventEnvelope {
        seq: 10,
        ts: "2026-12-11T21:00:00Z".into(),
        event: IpcEvent::ChannelMode {
            network: "libera".into(),
            channel: "#rust".into(),
            modes: vec!["+o".into(), "bob".into()],
        },
    });
    assert_eq!(
        state.buffers[&BufferId::new("libera", "#rust")].modes,
        "+nt"
    );

    // Ctrl+X + Ctrl+Y works directly from Chat pane (not only BufferTree)
    assert_eq!(state.focused_pane, FocusedPane::Chat);
    handle_action(Action::CloseBufferStart, &mut state, &client, &registry).await;
    assert_eq!(state.pending_close, Some(BufferId::new("libera", "bob")));
    handle_action(Action::CloseBufferConfirm, &mut state, &client, &registry).await;
    assert!(!state.buffers.contains_key(&BufferId::new("libera", "bob")));
    assert_eq!(state.active_buffer, Some(BufferId::server("libera")));

    // Ctrl+X on the server buffer refuses to close
    handle_action(Action::CloseBufferStart, &mut state, &client, &registry).await;
    assert_eq!(state.pending_close, None);
    assert_eq!(
        state.status_notice.as_deref(),
        Some("Cannot close server buffer")
    );

    // Move to BufferTree, then typing `/` + Tab auto-focuses Chat and cycles commands
    handle_action(Action::FocusLeft, &mut state, &client, &registry).await;
    assert_eq!(state.focused_pane, FocusedPane::BufferTree);
    state.input.text.clear();
    state.input.cursor = 0;
    handle_action(Action::InsertChar('/'), &mut state, &client, &registry).await;
    assert_eq!(state.focused_pane, FocusedPane::Chat);
    handle_action(Action::TabComplete, &mut state, &client, &registry).await;
    assert_eq!(state.input.text, "/away ");
    handle_action(Action::TabComplete, &mut state, &client, &registry).await;
    assert_eq!(state.input.text, "/ban ");
    handle_action(Action::TabCompletePrev, &mut state, &client, &registry).await;
    assert_eq!(state.input.text, "/away ");

    // ServerReply routing: WHOIS/AWAY -> active buffer, MOTD -> server buffer, 306/305 toggles away
    state.select_buffer(BufferId::new("libera", "#rust"));
    state.apply_event(EventEnvelope {
        seq: 11,
        ts: "2026-12-11T21:01:00Z".into(),
        event: IpcEvent::ServerReply {
            network: "libera".into(),
            target: None,
            code: "311".into(),
            text: "[whois] alice (~alice@host) — Alice".into(),
        },
    });
    assert!(state.buffers[&BufferId::new("libera", "#rust")]
        .messages
        .iter()
        .any(|m| m.text.contains("[whois] alice")));

    state.apply_event(EventEnvelope {
        seq: 12,
        ts: "2026-12-11T21:02:00Z".into(),
        event: IpcEvent::ServerReply {
            network: "libera".into(),
            target: None,
            code: "306".into(),
            text: "You have been marked as being away".into(),
        },
    });
    assert!(state.networks["libera"].away);

    state.apply_event(EventEnvelope {
        seq: 13,
        ts: "2026-12-11T21:03:00Z".into(),
        event: IpcEvent::ServerReply {
            network: "libera".into(),
            target: None,
            code: "305".into(),
            text: "You are no longer marked as being away".into(),
        },
    });
    assert!(!state.networks["libera"].away);

    state.apply_event(EventEnvelope {
        seq: 14,
        ts: "2026-12-11T21:04:00Z".into(),
        event: IpcEvent::ServerReply {
            network: "libera".into(),
            target: Some("*server*".into()),
            code: "372".into(),
            text: "- Welcome to libera".into(),
        },
    });
    assert!(state.buffers[&BufferId::server("libera")]
        .messages
        .iter()
        .any(|m| m.text == "- Welcome to libera"));

    // /help prints command list in active buffer
    state.input.text = "/help whois".into();
    state.input.cursor = state.input.text.len();
    handle_action(Action::SubmitInput, &mut state, &client, &registry).await;
    assert!(state.buffers[&BufferId::new("libera", "#rust")]
        .messages
        .iter()
        .any(|m| m.text.contains("/whois <nick>")));

    // prepend_history marks history_loaded, deduplicates live messages, and sets exhausted
    let dm_id = BufferId::new("libera", "carol");
    state.ensure_buffer("libera", "carol");
    let dm = state.buffers.get_mut(&dm_id).unwrap();
    assert!(!dm.history_loaded);
    dm.push_message(
        crusty_tui::state::DisplayMessage {
            id: None,
            msgid: None,
            ts_ms: 1_700_000_000_000,
            sender: Some("carol".into()),
            kind: "privmsg".into(),
            text: "hey there".into(),
            is_highlight: false,
            is_echo: false,
        },
        true,
    );
    dm.prepend_history(
        vec![
            crusty_ipc::HistoryMessageDto {
                id: 1,
                network: "libera".into(),
                target: "carol".into(),
                ts_ms: 1_699_999_900_000,
                msgid: None,
                kind: "privmsg".into(),
                sender_nick: Some("carol".into()),
                body: "older msg".into(),
                tags: BTreeMap::new(),
                is_highlight: false,
            },
            crusty_ipc::HistoryMessageDto {
                id: 2,
                network: "libera".into(),
                target: "carol".into(),
                ts_ms: 1_700_000_000_500,
                msgid: None,
                kind: "privmsg".into(),
                sender_nick: Some("carol".into()),
                body: "hey there".into(),
                tags: BTreeMap::new(),
                is_highlight: false,
            },
        ],
        50,
    );
    assert!(dm.history_loaded);
    assert!(dm.history_exhausted);
    assert_eq!(dm.messages.len(), 2);
    assert_eq!(dm.messages[0].text, "older msg");
    assert_eq!(dm.messages[1].text, "hey there");
    assert_eq!(dm.messages[1].id, Some(2));

    drop(client);
    server_task.await.unwrap();
}

#[test]
fn history_loading_and_exhausted_visual_feedback() {
    let mut state = sample_state();
    let id = BufferId::new("libera", "#rust");

    // 1. While loading older history, both chat banner and status bar indicate loading.
    {
        let buf = state.buffers.get_mut(&id).unwrap();
        buf.loading_history = true;
        buf.scroll_offset = 100; // scrolled to top
    }
    let loading_frame = render_to_string(&state, 100, 20);
    assert!(
        loading_frame.contains("Loading older history..."),
        "expected top loading banner:\n{loading_frame}"
    );
    assert!(
        loading_frame.contains("[loading history...]"),
        "expected status bar loading indicator:\n{loading_frame}"
    );

    // 2. Once history is exhausted, top banner indicates beginning of history.
    {
        let buf = state.buffers.get_mut(&id).unwrap();
        buf.loading_history = false;
        buf.history_loaded = true;
        buf.history_exhausted = true;
    }
    let exhausted_frame = render_to_string(&state, 100, 20);
    assert!(
        exhausted_frame.contains("Beginning of history"),
        "expected beginning-of-history banner:\n{exhausted_frame}"
    );
    assert!(
        !exhausted_frame.contains("[loading history...]"),
        "loading indicator should clear once finished:\n{exhausted_frame}"
    );
}

#[tokio::test]
async fn scroll_up_clamps_to_max_scroll_and_fetches_at_top() {
    let (client_stream, server_stream) = tokio::io::duplex(16 * 1024);

    let server_task = tokio::spawn(async move {
        let mut conn = crusty_ipc::IpcConnection::new(server_stream);
        while let Ok(Some(frame)) = conn.read_frame().await {
            if let WireFrame::Request(req) = frame {
                let result = match req.method.as_str() {
                    methods::SESSION_HELLO => serde_json::to_value(SessionHelloResult {
                        server_version: "0.1.0".into(),
                        protocol_version: PROTOCOL_VERSION.into(),
                        session_id: "sess-hist".into(),
                        last_seq: 1,
                    })
                    .unwrap(),
                    methods::HISTORY_FETCH => {
                        serde_json::to_value(crusty_ipc::HistoryFetchResult {
                            messages: vec![crusty_ipc::HistoryMessageDto {
                                id: 10,
                                network: "libera".into(),
                                target: "#rust".into(),
                                ts_ms: 1_700_000_000_000,
                                msgid: None,
                                kind: "privmsg".into(),
                                sender_nick: Some("alice".into()),
                                body: "from sqlite".into(),
                                tags: BTreeMap::new(),
                                is_highlight: false,
                            }],
                        })
                        .unwrap()
                    }
                    _ => serde_json::json!({ "ok": true }),
                };
                conn.send_response(RpcResponse::ok(req.id, &result).unwrap())
                    .await
                    .unwrap();
            }
        }
    });

    let (client, _hello, _ev_rx) = IpcClient::from_connection(
        crusty_ipc::IpcConnection::new(client_stream),
        "test-tui",
        None,
        None,
    )
    .await
    .unwrap();
    let registry = CommandRegistry::with_defaults();
    let mut state = sample_state();
    let id = BufferId::new("libera", "#rust");

    // Simulate a rendered viewport where max_scroll = 8 (much smaller than messages.len())
    {
        let buf = state.buffers.get_mut(&id).unwrap();
        buf.history_loaded = true;
        buf.history_exhausted = false;
        buf.last_max_scroll.set(8);
    }

    // A single PageUp (10) clamps scroll_offset to 8 and immediately triggers history.fetch
    handle_action(Action::ScrollUp(10), &mut state, &client, &registry).await;
    let buf = &state.buffers[&id];
    assert_eq!(buf.scroll_offset, 8);
    assert!(buf.messages.iter().any(|m| m.text == "from sqlite"));
    assert!(buf.history_exhausted);
    assert!(state
        .status_notice
        .as_deref()
        .is_some_and(|s| s.contains("beginning of history")));
    let expires_at = state
        .status_notice_expires_at
        .expect("transient history notice should have an expiration deadline");
    assert!(state.clear_expired_notice(expires_at));
    assert!(state.status_notice.is_none());

    drop(client);
    server_task.await.unwrap();
}

#[test]
fn unread_divider_next_unread_collapse_narrow_focus_and_query_msg() {
    let mut state = sample_state();
    let rust_id = BufferId::new("libera", "#rust");
    let bob_id = BufferId::new("libera", "bob");

    // Incoming message on inactive buffer (bob) sets unread_count + last_read_index
    state.select_buffer(rust_id.clone());
    state.ensure_buffer("libera", "bob");
    state.buffers.get_mut(&bob_id).unwrap().mark_read();
    state.apply_event(EventEnvelope {
        seq: 50,
        ts: "2026-12-12T10:00:00Z".into(),
        event: IpcEvent::MessageReceived {
            network: "libera".into(),
            target: "bob".into(),
            sender: Some("bob".into()),
            sender_mask: None,
            account: None,
            kind: "privmsg".into(),
            text: "ping me!".into(),
            msgid: None,
            server_time: None,
            tags: BTreeMap::new(),
            is_highlight: true,
            is_echo: false,
        },
    });
    assert!(state.buffers[&bob_id].has_highlight);
    assert!(state.buffers[&bob_id].last_read_index.is_some());

    // next_unread_buffer jumps to highlighted buffer and preserves last_read_index for divider
    assert!(state.next_unread_buffer());
    assert_eq!(state.active_buffer.as_ref(), Some(&bob_id));
    assert_eq!(state.buffers[&bob_id].unread_count, 0);
    assert!(state.buffers[&bob_id].last_read_index.is_some());

    // Leaving the buffer clears its last_read_index
    state.select_buffer(rust_id.clone());
    assert!(state.buffers[&bob_id].last_read_index.is_none());

    // Narrow terminal (80 cols < default nicklist_min_width 100) excludes Nicklist from focus
    let _ = render_to_string(&state, 80, 20);
    assert!(!state.visible_panes().contains(&FocusedPane::Nicklist));

    // Toggle collapse network collapses libera and selects its server buffer
    state.toggle_collapse_active_network();
    assert!(state.networks["libera"].collapsed);
    assert_eq!(
        state.active_buffer.as_ref(),
        Some(&BufferId::server("libera"))
    );

    // /query <nick> <msg> parses initial_message, and /topic is rejected in DM
    let reg = CommandRegistry::with_defaults();
    state.select_buffer(bob_id);
    assert!(reg.parse_input("/topic new", &state).is_err());
    match reg.parse_input("/query alice hello there", &state).unwrap() {
        crusty_tui::commands::CommandOutcome::OpenQuery {
            target,
            initial_message,
            ..
        } => {
            assert_eq!(target, "alice");
            assert_eq!(initial_message.as_deref(), Some("hello there"));
        }
        other => panic!("expected OpenQuery, got {other:?}"),
    }
}

#[test]
fn prepend_history_deduplicates_topic_part_kick_and_msgid() {
    let mut state = AppState::new(LayoutConfig::default());
    state.ensure_buffer("libera", "#rust");
    let rust_id = BufferId::new("libera", "#rust");
    state.select_buffer(rust_id.clone());

    // Simulate live join + topic + part + msgid privmsg arriving before initial history.fetch completes.
    state.apply_event(EventEnvelope {
        seq: 1,
        ts: "2026-12-12T12:00:00Z".into(),
        event: IpcEvent::ChannelTopic {
            network: "libera".into(),
            channel: "#rust".into(),
            topic: Some("Welcome to Rust".into()),
            set_by: None,
        },
    });
    state.apply_event(EventEnvelope {
        seq: 2,
        ts: "2026-12-12T12:00:01Z".into(),
        event: IpcEvent::ChannelParted {
            network: "libera".into(),
            channel: "#rust".into(),
            nick: "bob".into(),
            sender_mask: None,
            account: None,
            reason: Some("brb".into()),
            is_self: false,
        },
    });
    state.apply_event(EventEnvelope {
        seq: 3,
        ts: "2026-12-12T12:00:02Z".into(),
        event: IpcEvent::MessageReceived {
            network: "libera".into(),
            target: "#rust".into(),
            sender: Some("alice".into()),
            sender_mask: None,
            account: None,
            kind: "privmsg".into(),
            text: "hello!".into(),
            msgid: Some("msg-abc".into()),
            server_time: Some("2026-12-12T12:00:02Z".into()),
            tags: BTreeMap::new(),
            is_highlight: false,
            is_echo: false,
        },
    });

    let ts_base = 1_797_076_800_000_i64; // 2026-12-12T12:00:00Z
    let buf = state.buffers.get_mut(&rust_id).unwrap();
    buf.prepend_history(
        vec![
            crusty_ipc::HistoryMessageDto {
                id: 10,
                network: "libera".into(),
                target: "#rust".into(),
                ts_ms: ts_base,
                msgid: None,
                kind: "topic".into(),
                sender_nick: None,
                body: "Welcome to Rust".into(),
                tags: BTreeMap::new(),
                is_highlight: false,
            },
            crusty_ipc::HistoryMessageDto {
                id: 11,
                network: "libera".into(),
                target: "#rust".into(),
                ts_ms: ts_base + 1_000,
                msgid: None,
                kind: "part".into(),
                sender_nick: Some("bob".into()),
                body: "brb".into(),
                tags: BTreeMap::new(),
                is_highlight: false,
            },
            crusty_ipc::HistoryMessageDto {
                id: 12,
                network: "libera".into(),
                target: "#rust".into(),
                ts_ms: ts_base + 2_000,
                msgid: Some("msg-abc".into()),
                kind: "privmsg".into(),
                sender_nick: Some("alice".into()),
                body: "hello!".into(),
                tags: BTreeMap::new(),
                is_highlight: false,
            },
        ],
        50,
    );

    assert_eq!(
        buf.messages.len(),
        3,
        "topic, part, and msgid privmsg must not be duplicated"
    );
    assert_eq!(buf.messages[0].id, Some(10));
    assert_eq!(buf.messages[1].id, Some(11));
    assert_eq!(buf.messages[2].id, Some(12));
}

#[test]
fn reconnect_replay_and_raced_history_fetch_never_duplicate_or_reorder() {
    let mut state = AppState::new(LayoutConfig::default());
    let id = BufferId::new("brasirc", "#brasil");

    // 23:41:52 live join + topic arrive first
    let ts_join = 1_797_118_912_000_i64; // 23:41:52Z
    let ts_replay_notice = ts_join + 1_000; // 23:41:53Z
    let ts_old_1 = ts_join - 1_546_000; // 23:16:06Z
    let ts_old_2 = ts_join - 1_508_000; // 23:16:44Z

    state.apply_event(EventEnvelope {
        seq: 1,
        ts: "2026-12-12T23:41:52Z".into(),
        event: IpcEvent::ChannelJoined {
            network: "brasirc".into(),
            channel: "#brasil".into(),
            nick: "catz".into(),
            sender_mask: None,
            account: None,
            is_self: true,
        },
    });
    state.apply_event(EventEnvelope {
        seq: 2,
        ts: "2026-12-12T23:41:52Z".into(),
        event: IpcEvent::ChannelTopic {
            network: "brasirc".into(),
            channel: "#brasil".into(),
            topic: Some("Seja Bem-Vindo".into()),
            set_by: None,
        },
    });

    // Raced history.fetch returns older DB rows (including a pre-existing duplicate),
    // join, topic, AND the 23:41:53 server replay notice before event_rx delivers it live.
    let buf = state.buffers.get_mut(&id).unwrap();
    buf.prepend_history(
        vec![
            crusty_ipc::HistoryMessageDto {
                id: 1,
                network: "brasirc".into(),
                target: "#brasil".into(),
                ts_ms: ts_old_1,
                msgid: None,
                kind: "privmsg".into(),
                sender_nick: Some("Palomino".into()),
                body: "De quanto a tua hd".into(),
                tags: BTreeMap::new(),
                is_highlight: false,
            },
            crusty_ipc::HistoryMessageDto {
                id: 2,
                network: "brasirc".into(),
                target: "#brasil".into(),
                ts_ms: ts_old_2,
                msgid: None,
                kind: "privmsg".into(),
                sender_nick: Some("hcarpediem".into()),
                body: "3 tb".into(),
                tags: BTreeMap::new(),
                is_highlight: false,
            },
            crusty_ipc::HistoryMessageDto {
                id: 3,
                network: "brasirc".into(),
                target: "#brasil".into(),
                ts_ms: ts_old_2,
                msgid: None,
                kind: "privmsg".into(),
                sender_nick: Some("hcarpediem".into()),
                body: "3 tb".into(),
                tags: BTreeMap::new(),
                is_highlight: false,
            },
            crusty_ipc::HistoryMessageDto {
                id: 4,
                network: "brasirc".into(),
                target: "#brasil".into(),
                ts_ms: ts_join,
                msgid: None,
                kind: "join".into(),
                sender_nick: Some("catz".into()),
                body: "catz joined #brasil".into(),
                tags: BTreeMap::new(),
                is_highlight: false,
            },
            crusty_ipc::HistoryMessageDto {
                id: 5,
                network: "brasirc".into(),
                target: "#brasil".into(),
                ts_ms: ts_join,
                msgid: None,
                kind: "topic".into(),
                sender_nick: None,
                body: "Seja Bem-Vindo".into(),
                tags: BTreeMap::new(),
                is_highlight: false,
            },
            crusty_ipc::HistoryMessageDto {
                id: 6,
                network: "brasirc".into(),
                target: "#brasil".into(),
                ts_ms: ts_replay_notice,
                msgid: None,
                kind: "notice".into(),
                sender_nick: None,
                body: "Replaying up to 10 lines of pre-join history".into(),
                tags: BTreeMap::new(),
                is_highlight: false,
            },
        ],
        50,
    );

    // Now the raced live replay notice + server-time backdated replays arrive via event_rx
    state.apply_event(EventEnvelope {
        seq: 3,
        ts: "2026-12-12T23:41:53Z".into(),
        event: IpcEvent::MessageReceived {
            network: "brasirc".into(),
            target: "#brasil".into(),
            sender: None,
            sender_mask: None,
            account: None,
            kind: "notice".into(),
            text: "Replaying up to 10 lines of pre-join history".into(),
            msgid: None,
            server_time: Some("2026-12-12T23:41:53Z".into()),
            tags: BTreeMap::new(),
            is_highlight: false,
            is_echo: false,
        },
    });
    state.apply_event(EventEnvelope {
        seq: 4,
        ts: "2026-12-12T23:41:53Z".into(),
        event: IpcEvent::MessageReceived {
            network: "brasirc".into(),
            target: "#brasil".into(),
            sender: Some("Palomino".into()),
            sender_mask: None,
            account: None,
            kind: "privmsg".into(),
            text: "De quanto a tua hd".into(),
            msgid: None,
            server_time: Some("2026-12-12T23:16:06Z".into()),
            tags: BTreeMap::new(),
            is_highlight: false,
            is_echo: false,
        },
    });
    state.apply_event(EventEnvelope {
        seq: 5,
        ts: "2026-12-12T23:41:53Z".into(),
        event: IpcEvent::MessageReceived {
            network: "brasirc".into(),
            target: "#brasil".into(),
            sender: Some("hcarpediem".into()),
            sender_mask: None,
            account: None,
            kind: "privmsg".into(),
            text: "3 tb".into(),
            msgid: None,
            server_time: Some("2026-12-12T23:16:44Z".into()),
            tags: BTreeMap::new(),
            is_highlight: false,
            is_echo: false,
        },
    });

    let texts: Vec<&str> = state.buffers[&id]
        .messages
        .iter()
        .map(|m| m.text.as_str())
        .collect();
    assert_eq!(
        texts,
        vec![
            "De quanto a tua hd",
            "3 tb",
            "catz joined #brasil",
            "Topic: Seja Bem-Vindo",
            "Replaying up to 10 lines of pre-join history",
        ]
    );
}

#[test]
fn reconnecting_phase_surfaces_notice_in_active_channel_and_clears_on_reconnect() {
    let mut state = AppState::new(LayoutConfig::default());
    state.ensure_network("brasirc").phase = ConnectionPhaseDto::Registered;
    let id = BufferId::new("brasirc", "#brasil");
    state.ensure_buffer("brasirc", "#brasil");
    state.select_buffer(id.clone());

    state.apply_event(EventEnvelope {
        seq: 1,
        ts: "2026-12-12T23:41:00Z".into(),
        event: IpcEvent::NetworkStateChanged {
            network: "brasirc".into(),
            phase: ConnectionPhaseDto::Reconnecting,
            nick: "catz".into(),
        },
    });
    assert!(state
        .status_notice
        .as_deref()
        .is_some_and(|n| n.contains("reconnecting")));
    assert!(state.buffers[&id]
        .messages
        .iter()
        .any(|m| m.text.contains("Connection lost")));

    state.apply_event(EventEnvelope {
        seq: 2,
        ts: "2026-12-12T23:41:05Z".into(),
        event: IpcEvent::NetworkStateChanged {
            network: "brasirc".into(),
            phase: ConnectionPhaseDto::Registered,
            nick: "catz".into(),
        },
    });
    assert!(state.status_notice.is_none());
    assert!(state.buffers[&id]
        .messages
        .iter()
        .any(|m| m.text.contains("Reconnected")));
}
