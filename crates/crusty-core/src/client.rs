use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::io::{split, AsyncRead, AsyncWrite, ReadHalf, WriteHalf};
use tokio::sync::mpsc;

use crate::error::{CoreError, ProtocolError, TransportError};

const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const QUIT_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const OUTBOUND_PROBE_STALE_THRESHOLD: Duration = Duration::from_secs(15);
const WALL_CLOCK_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const SUSPEND_JUMP_THRESHOLD: Duration = Duration::from_secs(10);
use crate::queue::{FloodConfig, Priority, QueuePoll, SendQueue};
use crate::reconnect::{
    KeepaliveAction, KeepaliveConfig, KeepaliveWatchdog, ReconnectPolicy, SuspendDetector,
};
use crate::state::{CoreEvent, IdentityConfig, NetworkState};
use crate::transport::{connect, BoxedStream, IrcFrameReader, IrcFrameWriter, TransportConfig};
use crate::wire::Message;

/// Complete configuration for an IRC network connection.
#[derive(Debug, Clone)]
pub struct ConnectionConfig {
    pub transport: TransportConfig,
    pub identity: IdentityConfig,
    pub flood: FloodConfig,
    pub keepalive: KeepaliveConfig,
    pub reconnect: ReconnectPolicy,
}

/// Outbound command sent into a running [`IrcSession`].
#[derive(Debug, Clone)]
pub enum SessionCommand {
    Send {
        message: Message,
        priority: Priority,
    },
    Quit(Option<String>),
}

/// Async single-connection IRC session driver.
///
/// Generic over any `AsyncRead + AsyncWrite + Unpin` stream so it works identically
/// over TCP, TLS, SOCKS5, or `tokio::io::duplex` in deterministic tests.
pub struct IrcSession<S: AsyncRead + AsyncWrite + Unpin> {
    reader: IrcFrameReader<ReadHalf<S>>,
    writer: IrcFrameWriter<WriteHalf<S>>,
    state: NetworkState,
    queue: SendQueue,
    keepalive: KeepaliveWatchdog,
}

impl IrcSession<BoxedStream> {
    /// Connects to an upstream IRC server using [`ConnectionConfig`] and initializes the session.
    pub async fn connect(config: &ConnectionConfig) -> Result<Self, CoreError> {
        let stream = connect(&config.transport).await?;
        Ok(Self::from_stream(stream, config))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> IrcSession<S> {
    /// Wraps an already-connected async stream (e.g., `tokio::io::duplex` in tests).
    #[must_use]
    pub fn from_stream(stream: S, config: &ConnectionConfig) -> Self {
        let (read_half, write_half) = split(stream);
        let now = Instant::now();
        Self {
            reader: IrcFrameReader::new(read_half),
            writer: IrcFrameWriter::new(write_half),
            state: NetworkState::new(config.identity.clone()),
            queue: SendQueue::new(config.flood, now),
            keepalive: KeepaliveWatchdog::new(config.keepalive, now),
        }
    }

    #[must_use]
    pub fn state(&self) -> &NetworkState {
        &self.state
    }

    /// Runs the session loop until clean `QUIT`, remote close, keepalive timeout, or fatal error.
    pub async fn run(
        &mut self,
        mut cmd_rx: mpsc::Receiver<SessionCommand>,
        event_tx: mpsc::Sender<CoreEvent>,
    ) -> Result<(), CoreError> {
        // Kick off initial CAP LS 302 / PASS / NICK / USER handshake.
        let init = self.state.on_connected();
        for ev in init.events {
            let _ = event_tx.send(ev).await;
        }
        for msg in init.outbound {
            self.queue.push(msg, Priority::Control);
        }

        let mut last_wall_activity = SystemTime::now();
        let mut suspend_detector = SuspendDetector::new(SUSPEND_JUMP_THRESHOLD, last_wall_activity);
        let mut wall_check_interval = tokio::time::interval(WALL_CLOCK_CHECK_INTERVAL);
        wall_check_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        wall_check_interval.tick().await;

        loop {
            // Detect OS suspend/resume jumps where monotonic `Instant` froze while wall clock advanced.
            let wall_now = SystemTime::now();
            let suspend_jumped = suspend_detector.check(wall_now);
            let wall_idle_exceeded = wall_now
                .duration_since(last_wall_activity)
                .is_ok_and(|elapsed| elapsed >= self.keepalive.idle_timeout());
            if suspend_jumped || wall_idle_exceeded {
                if let KeepaliveAction::SendPing(token) = self.keepalive.force_ping(Instant::now())
                {
                    self.queue
                        .push(Message::new("PING", vec![token]), Priority::Control);
                }
            }

            // Drain any immediately ready outbound messages first.
            let next_send_sleep = match self.queue.poll_ready(Instant::now()) {
                QueuePoll::Ready(msg) => {
                    tokio::time::timeout(WRITE_TIMEOUT, self.writer.write_message(&msg))
                        .await
                        .map_err(|_| {
                            CoreError::Transport(TransportError::Io(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "IRC socket write timed out",
                            )))
                        })??;
                    continue;
                }
                QueuePoll::Wait(dur) => Some(tokio::time::sleep(dur)),
                QueuePoll::Empty => None,
            };

            let keepalive_deadline = tokio::time::Instant::from_std(self.keepalive.next_deadline());

            tokio::select! {
                read_res = self.reader.read_message() => {
                    match read_res? {
                        Some(msg) => {
                            let is_server_error = msg.command.eq_ignore_ascii_case("ERROR");
                            let now = Instant::now();
                            last_wall_activity = SystemTime::now();
                            self.keepalive.on_activity(now);
                            let utc = current_utc_timestamp();
                            let tr = self.state.handle_message(msg, now, &utc)?;
                            for ev in tr.events {
                                if let CoreEvent::PongReceived(ref tok) = ev {
                                    self.keepalive.on_pong(tok, now);
                                }
                                let _ = event_tx.send(ev).await;
                            }
                            if is_server_error {
                                let _ = event_tx.send(self.state.set_disconnected(true)).await;
                                return Err(ProtocolError::ConnectionClosed.into());
                            }
                            for out in tr.outbound {
                                self.queue.push_auto(out);
                            }
                        }
                        None => {
                            let _ = event_tx.send(self.state.set_disconnected(false)).await;
                            return Err(ProtocolError::ConnectionClosed.into());
                        }
                    }
                }
                maybe_cmd = cmd_rx.recv() => {
                    match maybe_cmd {
                        Some(SessionCommand::Send { message, priority }) => {
                            self.queue.push(message, priority);
                            if priority != Priority::Control {
                                if let KeepaliveAction::SendPing(token) = self
                                    .keepalive
                                    .probe_if_stale(Instant::now(), OUTBOUND_PROBE_STALE_THRESHOLD)
                                {
                                    self.queue
                                        .push(Message::new("PING", vec![token]), Priority::Control);
                                }
                            }
                        }
                        Some(SessionCommand::Quit(reason)) => {
                            let quit_reason = reason.unwrap_or_else(|| "Leaving".into());
                            let quit_msg = Message::new("QUIT", vec![quit_reason]);
                            let _ = tokio::time::timeout(
                                QUIT_WRITE_TIMEOUT,
                                self.writer.write_message(&quit_msg),
                            )
                            .await;
                            let _ =
                                tokio::time::timeout(QUIT_WRITE_TIMEOUT, self.writer.shutdown())
                                    .await;
                            let _ = event_tx.send(self.state.set_disconnected(false)).await;
                            return Ok(());
                        }
                        None => {
                            let _ = event_tx.send(self.state.set_disconnected(false)).await;
                            return Ok(());
                        }
                    }
                }
                _ = async {
                    if let Some(sleep) = next_send_sleep {
                        sleep.await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
                _ = wall_check_interval.tick() => {
                    // Loop top re-evaluates `suspend_detector` and `last_wall_activity`
                    // so OS suspend/resume is detected within WALL_CLOCK_CHECK_INTERVAL.
                }
                _ = tokio::time::sleep_until(keepalive_deadline) => {
                    match self.keepalive.poll(Instant::now()) {
                        KeepaliveAction::None => {}
                        KeepaliveAction::SendPing(token) => {
                            self.queue.push(Message::new("PING", vec![token]), Priority::Control);
                        }
                        KeepaliveAction::TimedOut => {
                            let _ = event_tx.send(self.state.set_disconnected(true)).await;
                            return Err(ProtocolError::KeepaliveTimeout.into());
                        }
                    }
                }
            }
        }
    }
}

fn current_utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("UNIX {secs}")
}
