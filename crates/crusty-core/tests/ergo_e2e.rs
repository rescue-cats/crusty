use std::time::Duration;

use crusty_core::{
    ConnectionConfig, CoreEvent, FloodConfig, IdentityConfig, IrcSession, KeepaliveConfig, Message,
    Priority, ReconnectPolicy, SessionCommand, TransportConfig,
};
use tokio::sync::mpsc;

/// Live E2E test against Dockerized Ergo IRCd (`ghcr.io/ergochat/ergo:stable`).
///
/// Marked `#[ignore]` so it only runs in the dedicated `e2e` Docker/CI job
/// (`ERGO_ADDR=127.0.0.1:6667` or `ERGO_ADDR=crusty-ergo:6667`).
#[tokio::test]
#[ignore = "requires live Dockerized Ergo IRCd (set ERGO_ADDR)"]
async fn ergo_live_registration_join_echo_and_chathistory() {
    let addr = std::env::var("ERGO_ADDR").unwrap_or_else(|_| "127.0.0.1:6667".into());
    let (host, port_str) = addr.rsplit_once(':').expect("ERGO_ADDR must be host:port");
    let port: u16 = port_str.parse().expect("valid port");

    let cfg = ConnectionConfig {
        transport: TransportConfig {
            host: host.to_string(),
            port,
            tls: None,
            socks5: None,
        },
        identity: IdentityConfig::new("crustye2e"),
        flood: FloodConfig {
            burst: 10,
            refill_interval: Duration::from_millis(50),
        },
        keepalive: KeepaliveConfig {
            idle_timeout: Duration::from_secs(30),
            pong_timeout: Duration::from_secs(10),
        },
        reconnect: ReconnectPolicy::default(),
    };

    // Wait briefly if Ergo container is still finishing startup.
    let mut session = None;
    for attempt in 0..15 {
        match IrcSession::connect(&cfg).await {
            Ok(s) => {
                session = Some(s);
                break;
            }
            Err(_) if attempt < 14 => {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => panic!("failed to connect to Ergo at {addr}: {e}"),
        }
    }
    let mut session = session.expect("connected");

    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    let (ev_tx, mut ev_rx) = mpsc::channel(64);

    let driver = tokio::spawn(async move { session.run(cmd_rx, ev_tx).await });

    let mut saw_registered = false;
    let mut saw_isupport = false;
    let mut saw_echo = false;
    let mut saw_chathistory_batch = false;

    let result = tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                CoreEvent::Registered { nick, .. } => {
                    assert_eq!(nick, "crustye2e");
                    saw_registered = true;
                    cmd_tx
                        .send(SessionCommand::Send {
                            message: Message::new("JOIN", vec!["#crusty-e2e".into()]),
                            priority: Priority::Interactive,
                        })
                        .await
                        .unwrap();
                }
                CoreEvent::ISupportUpdated => {
                    saw_isupport = true;
                }
                CoreEvent::ChannelJoined {
                    channel, is_self, ..
                } if is_self => {
                    assert_eq!(channel, "#crusty-e2e");
                    cmd_tx
                        .send(SessionCommand::Send {
                            message: Message::new(
                                "PRIVMSG",
                                vec!["#crusty-e2e".into(), "hello ergo from crusty-core".into()],
                            ),
                            priority: Priority::Interactive,
                        })
                        .await
                        .unwrap();
                }
                CoreEvent::Privmsg { target, text, .. } => {
                    if target == "#crusty-e2e" && text == "hello ergo from crusty-core" {
                        saw_echo = true;
                        cmd_tx
                            .send(SessionCommand::Send {
                                message: Message::new(
                                    "CHATHISTORY",
                                    vec![
                                        "LATEST".into(),
                                        "#crusty-e2e".into(),
                                        "*".into(),
                                        "10".into(),
                                    ],
                                ),
                                priority: Priority::Background,
                            })
                            .await
                            .unwrap();
                    }
                }
                CoreEvent::BatchCompleted(batch) if batch.batch_type == "chathistory" => {
                    saw_chathistory_batch = true;
                    cmd_tx
                        .send(SessionCommand::Quit(Some("e2e complete".into())))
                        .await
                        .unwrap();
                    break;
                }
                _ => {}
            }
        }
    })
    .await;

    assert!(result.is_ok(), "Ergo E2E timed out");
    driver.await.unwrap().expect("clean quit from Ergo");
    assert!(saw_registered, "expected Registered event");
    assert!(saw_isupport, "expected ISupportUpdated event");
    assert!(saw_echo, "expected echo-message PRIVMSG");
    assert!(saw_chathistory_batch, "expected chathistory BATCH");
}
