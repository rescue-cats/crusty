use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use crusty_core::{
    AuthError, ConnectionConfig, CoreError, CoreEvent, CtcpConfig, FloodConfig, IdentityConfig,
    IrcFrameReader, IrcFrameWriter, IrcSession, KeepaliveConfig, Message, Priority, ProtocolError,
    ReconnectPolicy, SaslConfig, SessionCommand, TlsConfig, TlsVerifyMode, TransportConfig,
    TransportError,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::RootCertStore;
use sha2::{Digest, Sha256};
use tokio::io::{split, AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;

fn test_config(nick: &str, sasl: Option<SaslConfig>) -> ConnectionConfig {
    let mut identity = IdentityConfig::new(nick);
    identity.sasl = sasl;
    identity.ctcp = CtcpConfig {
        reply_enabled: true,
        version_reply: "crusty-mock-test".into(),
        rate_window: Duration::from_secs(10),
        max_replies_per_window: 3,
    };
    ConnectionConfig {
        transport: TransportConfig {
            host: "127.0.0.1".into(),
            port: 6667,
            tls: None,
            socks5: None,
        },
        identity,
        flood: FloodConfig {
            burst: 10,
            refill_interval: Duration::from_millis(50),
        },
        keepalive: KeepaliveConfig {
            idle_timeout: Duration::from_secs(30),
            pong_timeout: Duration::from_secs(10),
        },
        reconnect: ReconnectPolicy::default(),
    }
}

async fn run_mock_ircv3_server<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    expected_plain_b64: Option<&str>,
    fail_sasl: bool,
) {
    let (r, w) = split(stream);
    let mut reader = IrcFrameReader::new(r);
    let mut writer = IrcFrameWriter::new(w);

    let mut nick = String::from("user");
    let mut cap_ended = false;
    let mut registered = false;

    while let Ok(Some(msg)) = reader.read_message().await {
        match msg.command.as_str() {
            "CAP" => match msg.params.first().map(String::as_str) {
                Some("LS") => {
                    writer
                        .write_message(&Message::parse_str(
                            ":mock.irc CAP * LS :sasl=PLAIN,EXTERNAL multi-prefix echo-message server-time msgid batch draft/read-marker\r\n",
                        ).unwrap())
                        .await
                        .unwrap();
                }
                Some("REQ") => {
                    let req = msg.params.get(1).cloned().unwrap_or_default();
                    writer
                        .write_message(&Message::new("CAP", vec!["*".into(), "ACK".into(), req]))
                        .await
                        .unwrap();
                }
                Some("END") => {
                    cap_ended = true;
                    if !registered {
                        registered = true;
                        send_welcome(&mut writer, &nick).await;
                    }
                }
                _ => {}
            },
            "AUTHENTICATE" => match msg.params.first().map(String::as_str) {
                Some("PLAIN") | Some("EXTERNAL") => {
                    writer
                        .write_message(&Message::new("AUTHENTICATE", vec!["+".into()]))
                        .await
                        .unwrap();
                }
                Some(payload) => {
                    if fail_sasl {
                        writer
                            .write_message(&Message::new(
                                "904",
                                vec![nick.clone(), "SASL authentication failed".into()],
                            ))
                            .await
                            .unwrap();
                        return;
                    }
                    if let Some(expected) = expected_plain_b64 {
                        assert_eq!(payload, expected);
                    }
                    writer
                        .write_message(&Message::new(
                            "900",
                            vec![
                                nick.clone(),
                                format!("{nick}!u@h"),
                                "alice_acct".into(),
                                "You are now logged in".into(),
                            ],
                        ))
                        .await
                        .unwrap();
                    writer
                        .write_message(&Message::new(
                            "903",
                            vec![nick.clone(), "SASL authentication successful".into()],
                        ))
                        .await
                        .unwrap();
                }
                None => {}
            },
            "NICK" => {
                if let Some(n) = msg.params.first() {
                    nick = n.clone();
                }
            }
            "JOIN" => {
                let chan = msg.params[0].clone();
                writer
                    .write_message(
                        &Message::parse_str(&format!(":{nick}!u@h JOIN {chan}\r\n")).unwrap(),
                    )
                    .await
                    .unwrap();
                writer
                    .write_message(
                        &Message::parse_str(&format!(
                            ":mock.irc 353 {nick} = {chan} :@{nick} +bob\r\n"
                        ))
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                writer
                    .write_message(
                        &Message::parse_str(&format!(
                            ":mock.irc 366 {nick} {chan} :End of /NAMES\r\n"
                        ))
                        .unwrap(),
                    )
                    .await
                    .unwrap();
            }
            "PRIVMSG" => {
                let target = &msg.params[0];
                let text = &msg.params[1];
                // Echo back with IRCv3 tags (`echo-message`, `msgid`, `server-time`)
                writer
                    .write_message(
                        &Message::parse_str(&format!(
                            "@time=2026-12-11T19:00:00.000Z;msgid=m1 :{nick}!u@h PRIVMSG {target} :{text}\r\n"
                        ))
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                // Trigger a CTCP VERSION from bob and a BATCH + MARKREAD
                writer
                    .write_message(
                        &Message::parse_str(&format!(
                            ":bob!b@h PRIVMSG {nick} :\x01VERSION\x01\r\n"
                        ))
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                writer
                    .write_message(
                        &Message::parse_str(&format!(
                            ":mock.irc BATCH +hist1 chathistory {target}\r\n"
                        ))
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                writer
                    .write_message(
                        &Message::parse_str(&format!(
                            "@batch=hist1 :bob!b@h PRIVMSG {target} :older message\r\n"
                        ))
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                writer
                    .write_message(&Message::parse_str(":mock.irc BATCH -hist1\r\n").unwrap())
                    .await
                    .unwrap();
                writer
                    .write_message(
                        &Message::parse_str(&format!(
                            ":mock.irc MARKREAD {target} timestamp=2026-12-11T19:00:00.000Z\r\n"
                        ))
                        .unwrap(),
                    )
                    .await
                    .unwrap();
            }
            "NOTICE" => {
                // Verify CTCP VERSION reply came back from client
                if msg.params.first().map(String::as_str) == Some("bob") {
                    assert_eq!(msg.params[1], "\x01VERSION crusty-mock-test\x01");
                }
            }
            "QUIT" => {
                return;
            }
            _ => {
                let _ = cap_ended;
            }
        }
    }
}

async fn send_welcome<W: AsyncWrite + Unpin>(writer: &mut IrcFrameWriter<W>, nick: &str) {
    writer
        .write_message(
            &Message::parse_str(&format!(
                ":mock.irc 001 {nick} :Welcome to MockNet {nick}!u@h\r\n"
            ))
            .unwrap(),
        )
        .await
        .unwrap();
    writer
        .write_message(
            &Message::parse_str(&format!(
                ":mock.irc 005 {nick} NETWORK=MockNet CHANTYPES=# PREFIX=(ov)@+ CASEMAPPING=ascii :are supported\r\n"
            ))
            .unwrap(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn full_ircv3_sasl_plain_batch_ctcp_flow_over_duplex() {
    let (client_stream, server_stream) = tokio::io::duplex(8192);
    let expected_b64 = BASE64.encode(b"\0alice\0hunter2");

    let server = tokio::spawn(async move {
        run_mock_ircv3_server(server_stream, Some(&expected_b64), false).await;
    });

    let cfg = test_config(
        "alice",
        Some(SaslConfig::Plain {
            authcid: "alice".into(),
            authzid: None,
            password: "hunter2".into(),
        }),
    );

    let mut session = IrcSession::from_stream(client_stream, &cfg);
    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    let (ev_tx, mut ev_rx) = mpsc::channel(64);

    let driver = tokio::spawn(async move { session.run(cmd_rx, ev_tx).await });

    let mut saw_registered = false;
    let mut saw_echo = false;
    let mut saw_batch = false;
    let mut saw_markread = false;

    while let Some(ev) = ev_rx.recv().await {
        match ev {
            CoreEvent::Registered { nick, .. } => {
                assert_eq!(nick, "alice");
                saw_registered = true;
                cmd_tx
                    .send(SessionCommand::Send {
                        message: Message::new("JOIN", vec!["#rust".into()]),
                        priority: Priority::Interactive,
                    })
                    .await
                    .unwrap();
            }
            CoreEvent::ChannelJoined {
                channel, is_self, ..
            } if is_self => {
                assert_eq!(channel, "#rust");
                cmd_tx
                    .send(SessionCommand::Send {
                        message: Message::new("PRIVMSG", vec!["#rust".into(), "hello!".into()]),
                        priority: Priority::Interactive,
                    })
                    .await
                    .unwrap();
            }
            CoreEvent::Privmsg {
                tags, target, text, ..
            } => {
                if target == "#rust" && text == "hello!" && tags.get("msgid") == Some("m1") {
                    saw_echo = true;
                }
            }
            CoreEvent::BatchCompleted(batch) => {
                assert_eq!(batch.batch_type, "chathistory");
                assert_eq!(batch.messages.len(), 1);
                saw_batch = true;
            }
            CoreEvent::ReadMarkerUpdated { target, timestamp } => {
                assert_eq!(target, "#rust");
                assert_eq!(
                    timestamp.as_deref(),
                    Some("timestamp=2026-12-11T19:00:00.000Z")
                );
                saw_markread = true;
                cmd_tx
                    .send(SessionCommand::Quit(Some("bye".into())))
                    .await
                    .unwrap();
            }
            _ => {}
        }
    }

    driver.await.unwrap().expect("clean quit");
    server.await.unwrap();
    assert!(saw_registered && saw_echo && saw_batch && saw_markread);
}

#[tokio::test]
async fn sasl_904_returns_fatal_auth_error() {
    let (client_stream, server_stream) = tokio::io::duplex(4096);
    let server = tokio::spawn(async move {
        run_mock_ircv3_server(server_stream, None, true).await;
    });

    let cfg = test_config(
        "alice",
        Some(SaslConfig::Plain {
            authcid: "alice".into(),
            authzid: None,
            password: "wrong".into(),
        }),
    );

    let mut session = IrcSession::from_stream(client_stream, &cfg);
    let (_cmd_tx, cmd_rx) = mpsc::channel(4);
    let (ev_tx, _ev_rx) = mpsc::channel(16);

    let err = session.run(cmd_rx, ev_tx).await.unwrap_err();
    assert!(err.is_fatal_auth());
    assert!(matches!(
        err,
        CoreError::Auth(AuthError::SaslFailed { numeric: 904, .. })
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn keepalive_timeout_disconnects_unresponsive_server() {
    let (client_stream, _server_stream) = tokio::io::duplex(4096);
    let mut cfg = test_config("alice", None);
    cfg.keepalive = KeepaliveConfig {
        idle_timeout: Duration::from_millis(40),
        pong_timeout: Duration::from_millis(40),
    };

    let mut session = IrcSession::from_stream(client_stream, &cfg);
    let (_cmd_tx, cmd_rx) = mpsc::channel(4);
    let (ev_tx, _ev_rx) = mpsc::channel(16);

    let err = session.run(cmd_rx, ev_tx).await.unwrap_err();
    assert!(matches!(
        err,
        CoreError::Protocol(ProtocolError::KeepaliveTimeout)
    ));
}

#[tokio::test]
async fn tls_pinned_fingerprint_and_mtls_sasl_external() {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    // Generate ephemeral CA + server cert + client cert using rcgen
    let mut ca_params = rcgen::CertificateParams::default();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();

    let server_params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    let server_key = rcgen::KeyPair::generate().unwrap();
    let server_cert = server_params
        .signed_by(&server_key, &ca_cert, &ca_key)
        .unwrap();

    let client_params = rcgen::CertificateParams::new(vec!["alice".to_string()]).unwrap();
    let client_key = rcgen::KeyPair::generate().unwrap();
    let client_cert = client_params
        .signed_by(&client_key, &ca_cert, &ca_key)
        .unwrap();

    let server_der = CertificateDer::from(server_cert.der().to_vec());
    let server_pin: [u8; 32] = Sha256::digest(server_der.as_ref()).into();

    let mut client_roots = RootCertStore::empty();
    client_roots
        .add(CertificateDer::from(ca_cert.der().to_vec()))
        .unwrap();
    let client_verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(client_roots), provider.clone())
            .build()
            .unwrap();

    let server_tls_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(client_verifier)
        .with_single_cert(
            vec![server_der],
            PrivateKeyDer::try_from(server_key.serialize_der()).unwrap(),
        )
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(server_tls_cfg));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // 1. Wrong pin must fail TLS handshake
    let bad_acceptor = acceptor.clone();
    let bad_srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let _ = bad_acceptor.accept(tcp).await;
    });

    let mut bad_cfg = test_config("alice", Some(SaslConfig::External { authzid: None }));
    bad_cfg.transport = TransportConfig {
        host: "127.0.0.1".into(),
        port: addr.port(),
        tls: Some(TlsConfig {
            verify_mode: TlsVerifyMode::PinnedSha256(vec![[0u8; 32]]),
            client_cert_pem: Some(client_cert.pem().into_bytes()),
            client_key_pem: Some(client_key.serialize_pem().into_bytes()),
        }),
        socks5: None,
    };
    let bad_err = IrcSession::connect(&bad_cfg)
        .await
        .err()
        .expect("bad pin must fail");
    assert!(matches!(
        bad_err,
        CoreError::Transport(TransportError::TlsVerify(_))
    ));
    bad_srv.await.unwrap();

    // 2. Correct pin + mTLS client cert + SASL EXTERNAL succeeds
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let good_srv = tokio::spawn(async move {
        let (tcp, _) = listener2.accept().await.unwrap();
        let tls = acceptor.accept(tcp).await.expect("mTLS accept");
        run_mock_ircv3_server(tls, None, false).await;
    });

    let mut good_cfg = test_config("alice", Some(SaslConfig::External { authzid: None }));
    good_cfg.transport = TransportConfig {
        host: "127.0.0.1".into(),
        port: addr2.port(),
        tls: Some(TlsConfig {
            verify_mode: TlsVerifyMode::PinnedSha256(vec![server_pin]),
            client_cert_pem: Some(client_cert.pem().into_bytes()),
            client_key_pem: Some(client_key.serialize_pem().into_bytes()),
        }),
        socks5: None,
    };

    let mut session = IrcSession::connect(&good_cfg)
        .await
        .expect("pinned mTLS connect");
    let (cmd_tx, cmd_rx) = mpsc::channel(8);
    let (ev_tx, mut ev_rx) = mpsc::channel(32);

    let driver = tokio::spawn(async move { session.run(cmd_rx, ev_tx).await });

    let mut registered = false;
    while let Some(ev) = ev_rx.recv().await {
        if let CoreEvent::Registered { nick, .. } = ev {
            assert_eq!(nick, "alice");
            registered = true;
            cmd_tx.send(SessionCommand::Quit(None)).await.unwrap();
            break;
        }
    }

    driver.await.unwrap().expect("clean quit");
    good_srv.await.unwrap();
    assert!(registered);
}
