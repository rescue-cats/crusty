use std::io::{self, Write};
use std::sync::Once;
use std::time::{Duration, Instant, SystemTime};

const TRANSIENT_NOTICE_TTL: Duration = Duration::from_secs(3);
const SEARCH_HIGHLIGHT_TTL: Duration = Duration::from_secs(4);
const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(450);
const IPC_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const IPC_PING_TIMEOUT: Duration = Duration::from_secs(5);
const IPC_RECONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const WALL_CLOCK_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const SUSPEND_JUMP_THRESHOLD: Duration = Duration::from_secs(10);
static PANIC_HOOK_ONCE: Once = Once::new();

fn install_terminal_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = disable_raw_mode();
            let _ = execute!(
                io::stdout(),
                DisableMouseCapture,
                DisableBracketedPaste,
                LeaveAlternateScreen
            );
            prev(info);
        }));
    });
}

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crusty_ipc::{
    methods, ChannelListParams, ChannelListResult, ChannelNamesParams, ChannelNamesResult,
    ChannelPartParams, EventEnvelope, HistoryFetchParams, HistoryFetchResult,
    HistoryMarkReadParams, HistorySearchParams, HistorySearchResult, IgnoreListParams,
    IgnoreListResult, IpcEvent, MessageSendParams, NetworkListResult,
};
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use serde_json::json;
use tokio::sync::mpsc;

use crate::action::{Action, Keymap};
use crate::client::IpcClient;
use crate::commands::{complete_next, complete_prev, CommandOutcome, CommandRegistry};
use crate::config::{TuiConfig, XdgTuiPaths};
use crate::error::TuiError;
use crate::notify::Notifier;
use crate::state::{
    AppState, BufferId, BufferKind, FocusedPane, HighlightedMessage, SearchModalState, SearchScope,
};
use crate::theme::Theme;
use crate::ui;

/// Parameters needed to automatically reconnect the TUI to `crustyd` after an IPC drop.
#[derive(Debug, Clone)]
pub struct ReconnectContext {
    pub xdg: XdgTuiPaths,
    pub endpoint_override: Option<String>,
    pub persist: bool,
    pub client_name: String,
}

/// Exponential backoff state for automatic TUI -> `crustyd` IPC reconnection.
#[derive(Debug, Clone)]
pub struct IpcReconnectBackoff {
    attempt: u32,
    base: Duration,
    max: Duration,
}

impl Default for IpcReconnectBackoff {
    fn default() -> Self {
        Self {
            attempt: 0,
            base: Duration::from_secs(1),
            max: Duration::from_secs(30),
        }
    }
}

impl IpcReconnectBackoff {
    /// Returns the next reconnect delay (`1s, 2s, 4s, 8s, 16s, 30s, ...`) and increments attempt.
    pub fn next_delay(&mut self) -> Duration {
        let shift = self.attempt.min(5);
        let secs = self
            .base
            .as_secs()
            .saturating_mul(1u64 << shift)
            .min(self.max.as_secs());
        self.attempt = self.attempt.saturating_add(1);
        Duration::from_secs(secs)
    }

    #[must_use]
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

enum HistoryFetchMode {
    Older,
    Catchup,
}

struct HistoryFetchOutcome {
    buffer_id: BufferId,
    limit: usize,
    verbose: bool,
    mode: HistoryFetchMode,
    result: Result<HistoryFetchResult, TuiError>,
}

type HistoryTaskTx = mpsc::UnboundedSender<HistoryFetchOutcome>;

/// Runs the interactive `ratatui` + `crossterm` TUI loop against a connected [`IpcClient`].
///
/// When `reconnect` is `Some(...)`, IPC disconnects or failed keepalive pings (e.g. after
/// laptop suspend/resume or Wi-Fi drops) keep the TUI open, reconnect with exponential
/// backoff, and resync missed messages automatically.
pub async fn run_interactive(
    client: IpcClient,
    event_rx: mpsc::Receiver<EventEnvelope>,
    config: TuiConfig,
    utc_offset: time::UtcOffset,
    reconnect: Option<ReconnectContext>,
) -> Result<(), TuiError> {
    let theme = Theme::from_config(&config.theme);
    let keymap = Keymap::from_config(&config.keybindings);
    let registry = CommandRegistry::with_defaults();
    let mut state = AppState::new(config.layout.clone());
    state.utc_offset = utc_offset;

    let (history_tx, mut history_rx) = mpsc::unbounded_channel::<HistoryFetchOutcome>();

    bootstrap_state(&client, &mut state, Some(&history_tx)).await;

    let mut client = Some(client);
    let mut event_rx = Some(event_rx);
    let mut backoff = IpcReconnectBackoff::default();
    let mut reconnect_deadline: Option<Instant> = None;
    let mut notifier = Notifier::new(config.notifications.clone());
    let mut last_click: Option<(Instant, u16, u16)> = None;

    // Install terminal restore guard & panic hook
    install_terminal_panic_hook();
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
    if state.layout.mouse {
        execute!(stdout, EnableMouseCapture)?;
    }
    let _restore = TerminalRestoreGuard;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut term_events = EventStream::new();
    let mut ipc_ping_interval = tokio::time::interval(IPC_KEEPALIVE_INTERVAL);
    ipc_ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate first tick at t=0.
    ipc_ping_interval.tick().await;

    let mut wall_check_interval = tokio::time::interval(WALL_CLOCK_CHECK_INTERVAL);
    wall_check_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    wall_check_interval.tick().await;
    let mut last_wall_tick = SystemTime::now();

    loop {
        let osc8 = state.layout.hyperlinks;
        let mut osc8_urls = Vec::new();
        terminal.draw(|frame| {
            osc8_urls = ui::draw_with_osc8(frame, &state, &theme, osc8);
        })?;
        if !osc8_urls.is_empty() {
            let mut stdout = io::stdout();
            let _ = ui::write_osc8_overlay(&mut stdout, &osc8_urls);
        }

        if state.should_quit || state.should_detach {
            if let Some(ref c) = client {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    c.call_raw(methods::SESSION_DETACH, json!({})),
                )
                .await;
            }
            break;
        }

        tokio::select! {
            maybe_term = term_events.next() => {
                match maybe_term {
                    Some(Ok(Event::Key(key_ev))) => {
                        if state.search_modal.is_some() {
                            handle_search_modal_key(
                                key_ev,
                                &mut state,
                                client.as_ref(),
                                Some(&history_tx),
                            )
                            .await;
                        } else if let Some(action) = keymap.resolve(key_ev) {
                            if let Some(ref c) = client {
                                handle_action_inner(action, &mut state, c, &registry, Some(&history_tx)).await;
                            } else {
                                handle_offline_action(action, &mut state);
                            }
                        }
                    }
                    Some(Ok(Event::Paste(pasted))) => {
                        state.focused_pane = FocusedPane::Chat;
                        for ch in pasted.chars() {
                            if ch == '\r' {
                                continue;
                            }
                            let mapped = if ch == '\n' { ' ' } else { ch };
                            state.input.insert_char(mapped);
                        }
                    }
                    Some(Ok(Event::Mouse(mouse_ev))) if state.layout.mouse => {
                        handle_mouse_event(
                            mouse_ev,
                            &mut state,
                            client.as_ref(),
                            &registry,
                            Some(&history_tx),
                            &mut last_click,
                        )
                        .await;
                    }
                    Some(Ok(Event::Resize(w, _))) => {
                        state.last_terminal_width.set(w);
                        state.normalize_focus();
                    }
                    Some(Err(_)) | None => break,
                    _ => {}
                }
            }
            maybe_ipc = async {
                match event_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending::<Option<EventEnvelope>>().await,
                }
            } => {
                match maybe_ipc {
                    Some(env) => {
                        let lagged = matches!(env.event, IpcEvent::StreamLagged { .. });
                        maybe_emit_notification(&mut notifier, &env.event);
                        state.apply_event(env);
                        if let Some(ref c) = client {
                            if lagged {
                                resync_after_reconnect_inner(c, &mut state, Some(&history_tx)).await;
                            } else if active_buffer_needs_history(&state) {
                                sync_active_buffer(c, &mut state, Some(&history_tx)).await;
                            }
                        }
                    }
                    None => {
                        if reconnect.is_none() {
                            return Err(TuiError::Ipc(crusty_ipc::IpcError::Io(
                                std::io::Error::new(
                                    std::io::ErrorKind::ConnectionReset,
                                    "disconnected from crustyd",
                                ),
                            )));
                        }
                        client = None;
                        event_rx = None;
                        let delay = backoff.next_delay();
                        reconnect_deadline = Some(Instant::now() + delay);
                        state.set_persistent_notice(format!(
                            "Disconnected from crustyd; reconnecting in {}s...",
                            delay.as_secs()
                        ));
                    }
                }
            }
            maybe_hist = history_rx.recv() => {
                if let Some(outcome) = maybe_hist {
                    apply_history_outcome(&mut state, outcome);
                }
            }
            _ = wall_check_interval.tick() => {
                let wall_now = SystemTime::now();
                let jumped = wall_now
                    .duration_since(last_wall_tick)
                    .is_ok_and(|elapsed| elapsed >= SUSPEND_JUMP_THRESHOLD);
                last_wall_tick = wall_now;

                if jumped {
                    if let Some(ref c) = client {
                        let ping_ok = matches!(
                            tokio::time::timeout(
                                IPC_PING_TIMEOUT,
                                c.call_raw(methods::SESSION_PING, json!({})),
                            )
                            .await,
                            Ok(Ok(_))
                        );
                        if !ping_ok {
                            if reconnect.is_none() {
                                return Err(TuiError::Ipc(crusty_ipc::IpcError::Io(
                                    std::io::Error::new(
                                        std::io::ErrorKind::TimedOut,
                                        "crustyd IPC keepalive timed out after resume",
                                    ),
                                )));
                            }
                            client = None;
                            event_rx = None;
                            let delay = backoff.next_delay();
                            reconnect_deadline = Some(Instant::now() + delay);
                            state.set_persistent_notice(format!(
                                "Connection to crustyd lost after resume; reconnecting in {}s...",
                                delay.as_secs()
                            ));
                        }
                    } else if reconnect.is_some() {
                        // Already disconnected before suspend: retry immediately on resume.
                        reconnect_deadline = Some(Instant::now());
                    }
                }
            }
            _ = ipc_ping_interval.tick(), if client.is_some() => {
                if let Some(ref c) = client {
                    let ping_res = tokio::time::timeout(
                        IPC_PING_TIMEOUT,
                        c.call_raw(methods::SESSION_PING, json!({})),
                    )
                    .await;
                    let failed = !matches!(ping_res, Ok(Ok(_)));
                    if failed {
                        if reconnect.is_none() {
                            return Err(TuiError::Ipc(crusty_ipc::IpcError::Io(
                                std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    "crustyd IPC keepalive failed",
                                ),
                            )));
                        }
                        client = None;
                        event_rx = None;
                        let delay = backoff.next_delay();
                        reconnect_deadline = Some(Instant::now() + delay);
                        state.set_persistent_notice(format!(
                            "Lost connection to crustyd; reconnecting in {}s...",
                            delay.as_secs()
                        ));
                    }
                }
            }
            _ = async {
                match reconnect_deadline {
                    Some(deadline) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {
                reconnect_deadline = None;
                if let Some(ref rc) = reconnect {
                    let attempt = backoff.attempt().max(1);
                    state.set_persistent_notice(format!(
                        "Reconnecting to crustyd (attempt {attempt})..."
                    ));
                    let _ = terminal.draw(|frame| ui::draw(frame, &state, &theme));

                    let connect_res = tokio::time::timeout(
                        IPC_RECONNECT_TIMEOUT,
                        IpcClient::connect_or_spawn(
                            &config,
                            &rc.xdg,
                            rc.endpoint_override.as_deref(),
                            rc.persist,
                            &rc.client_name,
                        ),
                    )
                    .await;

                    match connect_res {
                        Ok(Ok((new_client, _hello, new_event_rx))) => {
                            backoff.reset();
                            resync_after_reconnect_inner(
                                &new_client,
                                &mut state,
                                Some(&history_tx),
                            )
                            .await;
                            client = Some(new_client);
                            event_rx = Some(new_event_rx);
                            state.set_transient_notice(
                                "Reconnected to crustyd",
                                TRANSIENT_NOTICE_TTL,
                            );
                        }
                        Ok(Err(e)) => {
                            let delay = backoff.next_delay();
                            reconnect_deadline = Some(Instant::now() + delay);
                            state.set_persistent_notice(format!(
                                "Reconnect failed ({e}); retrying in {}s...",
                                delay.as_secs()
                            ));
                        }
                        Err(_) => {
                            let delay = backoff.next_delay();
                            reconnect_deadline = Some(Instant::now() + delay);
                            state.set_persistent_notice(format!(
                                "Reconnect timed out; retrying in {}s...",
                                delay.as_secs()
                            ));
                        }
                    }
                }
            }
            _ = async {
                let next_expiry = match (
                    state.status_notice_expires_at,
                    state.highlighted_message.as_ref().map(|h| h.expires_at),
                ) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                match next_expiry {
                    Some(deadline) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {
                let now = Instant::now();
                state.clear_expired_notice(now);
                state.clear_expired_highlight(now);
            }
        }
    }

    Ok(())
}

/// Handles local UI actions while disconnected from `crustyd` so navigation and quitting
/// remain responsive during automatic reconnection.
fn handle_offline_action(action: Action, state: &mut AppState) {
    match action {
        Action::NextBuffer => state.next_buffer(),
        Action::PrevBuffer => state.prev_buffer(),
        Action::NextUnread => {
            if !state.next_unread_buffer() {
                state.set_transient_notice("No unread buffers", TRANSIENT_NOTICE_TTL);
            }
        }
        Action::ToggleCollapseNetwork => state.toggle_collapse_active_network(),
        Action::FocusLeft => state.focus_left(),
        Action::FocusRight => state.focus_right(),
        Action::FocusChat => state.focused_pane = FocusedPane::Chat,
        Action::ToggleBufferTree => {
            state.layout.show_buffer_tree = !state.layout.show_buffer_tree;
            state.normalize_focus();
        }
        Action::ToggleNicklist => {
            state.layout.show_nicklist = !state.layout.show_nicklist;
            state.normalize_focus();
        }
        Action::ScrollUp(n) => {
            if let Some(buf) = state.current_buffer_mut() {
                let max_scroll = buf.last_max_scroll.get();
                let next_offset = buf.scroll_offset.saturating_add(n);
                buf.scroll_offset = if max_scroll > 0 {
                    next_offset.min(max_scroll)
                } else {
                    next_offset
                };
            }
        }
        Action::ScrollDown(n) => {
            if let Some(buf) = state.current_buffer_mut() {
                buf.scroll_offset = buf.scroll_offset.saturating_sub(n);
            }
        }
        Action::ScrollToBottom => {
            if let Some(buf) = state.current_buffer_mut() {
                buf.scroll_offset = 0;
            }
        }
        Action::InsertChar(c) => {
            state.focused_pane = FocusedPane::Chat;
            state.input.insert_char(c);
        }
        Action::InsertNewline => {
            state.focused_pane = FocusedPane::Chat;
            state.input.insert_char('\n');
        }
        Action::Backspace => {
            state.focused_pane = FocusedPane::Chat;
            state.input.backspace();
        }
        Action::Delete => {
            state.focused_pane = FocusedPane::Chat;
            state.input.delete();
        }
        Action::CursorLeft => state.input.move_left(),
        Action::CursorRight => state.input.move_right(),
        Action::CursorHome => state.input.move_home(),
        Action::CursorEnd => state.input.move_end(),
        Action::KillToEnd => state.input.kill_to_end(),
        Action::DeleteWordBack => state.input.delete_word_back(),
        Action::HistoryPrev => match state.focused_pane {
            FocusedPane::Nicklist => state.nicklist_up(),
            FocusedPane::BufferTree => state.prev_buffer(),
            FocusedPane::Chat => state.input.history_prev(),
        },
        Action::HistoryNext => match state.focused_pane {
            FocusedPane::Nicklist => state.nicklist_down(),
            FocusedPane::BufferTree => state.next_buffer(),
            FocusedPane::Chat => state.input.history_next(),
        },
        Action::Detach => state.should_detach = true,
        Action::Quit => state.should_quit = true,
        Action::SubmitInput => {
            if let Some(line) = state.input.take_submit() {
                let trimmed = line.trim();
                if trimmed == "/quit" {
                    state.should_quit = true;
                } else if trimmed == "/detach" {
                    state.should_detach = true;
                } else if trimmed == "/mouse" || trimmed.starts_with("/mouse ") {
                    let arg = trimmed
                        .strip_prefix("/mouse")
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    let next = match arg.as_str() {
                        "" => !state.layout.mouse,
                        "on" | "true" | "1" => true,
                        "off" | "false" | "0" => false,
                        _ => {
                            state.push_local_system_message("usage: /mouse [on|off]");
                            return;
                        }
                    };
                    set_mouse_capture(state, next);
                } else {
                    state.push_local_system_message(
                        "Disconnected from crustyd; waiting to reconnect...",
                    );
                }
            }
        }
        _ => {
            state.set_transient_notice(
                "Disconnected from crustyd; reconnecting...",
                TRANSIENT_NOTICE_TTL,
            );
        }
    }
}

/// Applies a single [`Action`] to [`AppState`] and dispatches any required IPC calls.
pub async fn handle_action(
    action: Action,
    state: &mut AppState,
    client: &IpcClient,
    registry: &CommandRegistry,
) {
    handle_action_inner(action, state, client, registry, None).await;
}

async fn handle_action_inner(
    action: Action,
    state: &mut AppState,
    client: &IpcClient,
    registry: &CommandRegistry,
    history_tx: Option<&HistoryTaskTx>,
) {
    // Any action other than CloseBufferConfirm cancels a pending Ctrl+X close confirmation.
    if !matches!(
        action,
        Action::CloseBufferConfirm | Action::CloseBufferStart
    ) && state.pending_close.take().is_some()
    {
        state.clear_notice();
    }

    match action {
        Action::NextBuffer => {
            state.next_buffer();
            sync_active_buffer(client, state, history_tx).await;
        }
        Action::PrevBuffer => {
            state.prev_buffer();
            sync_active_buffer(client, state, history_tx).await;
        }
        Action::NextUnread => {
            if state.next_unread_buffer() {
                sync_active_buffer(client, state, history_tx).await;
            } else {
                state.set_transient_notice("No unread buffers", TRANSIENT_NOTICE_TTL);
            }
        }
        Action::ToggleCollapseNetwork => {
            state.toggle_collapse_active_network();
            sync_active_buffer(client, state, history_tx).await;
        }
        Action::FocusLeft => {
            state.focus_left();
        }
        Action::FocusRight => {
            state.focus_right();
        }
        Action::FocusChat => {
            state.focused_pane = FocusedPane::Chat;
        }
        Action::ToggleBufferTree => {
            state.layout.show_buffer_tree = !state.layout.show_buffer_tree;
            state.normalize_focus();
        }
        Action::ToggleNicklist => {
            state.layout.show_nicklist = !state.layout.show_nicklist;
            state.normalize_focus();
        }
        Action::ScrollUp(n) => {
            let mut should_fetch = false;
            let mut hit_exhausted = false;
            let mut already_loading = false;
            if let Some(buf) = state.current_buffer_mut() {
                let max_scroll = buf.last_max_scroll.get();
                let next_offset = buf.scroll_offset.saturating_add(n);
                buf.scroll_offset = if max_scroll > 0 {
                    next_offset.min(max_scroll)
                } else {
                    next_offset
                };
                let near_top = max_scroll == 0 || buf.scroll_offset >= max_scroll.saturating_sub(5);
                if near_top && buf.kind != BufferKind::Server {
                    if buf.history_exhausted {
                        hit_exhausted = true;
                    } else if buf.loading_history {
                        already_loading = true;
                    } else {
                        should_fetch = true;
                    }
                }
            }
            if hit_exhausted {
                state.set_transient_notice("Beginning of history reached", TRANSIENT_NOTICE_TTL);
            } else if already_loading {
                state.set_persistent_notice("Loading older history...");
            } else if should_fetch {
                let limit = state.layout.history_page_size.max(1);
                load_older_history(client, state, limit, true, history_tx).await;
            }
        }
        Action::ScrollDown(n) => {
            if let Some(buf) = state.current_buffer_mut() {
                buf.scroll_offset = buf.scroll_offset.saturating_sub(n);
            }
        }
        Action::ScrollToBottom => {
            if let Some(buf) = state.current_buffer_mut() {
                buf.scroll_offset = 0;
            }
        }
        Action::LoadOlderHistory => {
            let limit = state.layout.history_page_size.max(1);
            load_older_history(client, state, limit, true, history_tx).await;
        }
        Action::InsertChar(c) => {
            state.focused_pane = FocusedPane::Chat;
            state.input.insert_char(c);
        }
        Action::InsertNewline => {
            state.focused_pane = FocusedPane::Chat;
            state.input.insert_char('\n');
        }
        Action::Backspace => {
            state.focused_pane = FocusedPane::Chat;
            state.input.backspace();
        }
        Action::Delete => {
            state.focused_pane = FocusedPane::Chat;
            state.input.delete();
        }
        Action::CursorLeft => state.input.move_left(),
        Action::CursorRight => state.input.move_right(),
        Action::CursorHome => state.input.move_home(),
        Action::CursorEnd => state.input.move_end(),
        Action::KillToEnd => state.input.kill_to_end(),
        Action::DeleteWordBack => state.input.delete_word_back(),
        Action::HistoryPrev => match state.focused_pane {
            FocusedPane::Nicklist => state.nicklist_up(),
            FocusedPane::BufferTree => {
                state.prev_buffer();
                sync_active_buffer(client, state, history_tx).await;
            }
            FocusedPane::Chat => state.input.history_prev(),
        },
        Action::HistoryNext => match state.focused_pane {
            FocusedPane::Nicklist => state.nicklist_down(),
            FocusedPane::BufferTree => {
                state.next_buffer();
                sync_active_buffer(client, state, history_tx).await;
            }
            FocusedPane::Chat => state.input.history_next(),
        },
        Action::TabComplete => {
            state.focused_pane = FocusedPane::Chat;
            complete_next(state, registry);
        }
        Action::TabCompletePrev => {
            state.focused_pane = FocusedPane::Chat;
            complete_prev(state, registry);
        }
        Action::SubmitInput => match state.focused_pane {
            FocusedPane::Nicklist => {
                if let Some((network, nick)) = state.selected_nick() {
                    state.ensure_buffer(&network, &nick);
                    state.select_buffer(BufferId::new(&network, &nick));
                    state.focused_pane = FocusedPane::Chat;
                    sync_active_buffer(client, state, history_tx).await;
                }
            }
            FocusedPane::BufferTree => {
                if state
                    .active_buffer
                    .as_ref()
                    .is_some_and(BufferId::is_server)
                {
                    state.toggle_collapse_active_network();
                } else {
                    state.focused_pane = FocusedPane::Chat;
                }
            }
            FocusedPane::Chat => {
                if let Some(line) = state.input.take_submit() {
                    if let Some(buf) = state.current_buffer_mut() {
                        buf.mark_read();
                    }
                    execute_input_line(&line, state, client, registry, history_tx).await;
                }
            }
        },
        Action::RunCommand(cmd) => {
            execute_input_line(&cmd, state, client, registry, history_tx).await;
        }
        Action::MarkRead => {
            if let Some(buf) = state.current_buffer_mut() {
                buf.mark_read();
            }
            mark_active_read(client, state).await;
        }
        Action::CloseBufferStart => {
            let Some(buf) = state.current_buffer() else {
                return;
            };
            match buf.kind {
                BufferKind::Server => {
                    state.pending_close = None;
                    state.set_transient_notice("Cannot close server buffer", TRANSIENT_NOTICE_TTL);
                }
                BufferKind::Channel | BufferKind::Query => {
                    let id = buf.id.clone();
                    let label = buf.display_name.clone();
                    state.pending_close = Some(id);
                    state.set_persistent_notice(format!(
                        "Close {label}? Press Ctrl+Y to confirm (any other key to cancel)"
                    ));
                }
            }
        }
        Action::CloseBufferConfirm => {
            let Some(id) = state.pending_close.take() else {
                return;
            };
            state.clear_notice();
            let Some((kind, display_name)) = state
                .buffers
                .get(&id)
                .map(|b| (b.kind, b.display_name.clone()))
            else {
                return;
            };
            match kind {
                BufferKind::Channel => {
                    let params = serde_json::to_value(ChannelPartParams {
                        network: id.network.clone(),
                        channel: display_name,
                        reason: None,
                    })
                    .unwrap();
                    if let Err(e) = client.call_raw(methods::CHANNEL_PART, params).await {
                        // If already disconnected, still remove the stale channel buffer locally.
                        state.buffers.remove(&id);
                        if state.active_buffer.as_ref() == Some(&id) {
                            state.select_buffer(BufferId::server(&id.network));
                        }
                        state.status_notice = Some(format!("Closed locally ({e})"));
                    }
                }
                BufferKind::Query => {
                    state.buffers.remove(&id);
                    if state.active_buffer.as_ref() == Some(&id) {
                        state.select_buffer(BufferId::server(&id.network));
                    }
                }
                BufferKind::Server => {}
            }
        }
        Action::Detach => {
            state.should_detach = true;
        }
        Action::Quit => {
            state.should_quit = true;
        }
    }
}

async fn execute_input_line(
    line: &str,
    state: &mut AppState,
    client: &IpcClient,
    registry: &CommandRegistry,
    history_tx: Option<&HistoryTaskTx>,
) {
    match registry.parse_input(line, state) {
        Ok(CommandOutcome::Rpc { method, params }) => {
            match client.call_raw(&method, params.clone()).await {
                Err(e) => {
                    state.push_local_system_message(format!("Error: {e}"));
                }
                Ok(resp) => {
                    if method == methods::NETWORK_MOTD
                        && state
                            .active_buffer
                            .as_ref()
                            .is_some_and(|id| !id.is_server())
                    {
                        state.set_transient_notice(
                            "MOTD requested — see *server* buffer",
                            TRANSIENT_NOTICE_TTL,
                        );
                    } else if method == methods::IGNORE_ADD {
                        let pat = params
                            .get("pattern")
                            .and_then(|v| v.as_str())
                            .unwrap_or("?");
                        state.push_local_system_message(format!("Ignored '{pat}'."));
                    } else if method == methods::IGNORE_REMOVE {
                        let pat = params
                            .get("pattern")
                            .and_then(|v| v.as_str())
                            .unwrap_or("?");
                        let removed = resp
                            .get("removed")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        if removed {
                            state.push_local_system_message(format!("Unignored '{pat}'."));
                        } else {
                            state.push_local_system_message(format!(
                                "No ignore rule matching '{pat}'."
                            ));
                        }
                    }
                }
            }
        }
        Ok(CommandOutcome::OpenQuery {
            network,
            target,
            initial_message,
        }) => {
            state.ensure_buffer(&network, &target);
            state.select_buffer(BufferId::new(&network, &target));
            sync_active_buffer(client, state, history_tx).await;
            if let Some(text) = initial_message {
                if let Ok(params) = serde_json::to_value(MessageSendParams {
                    network,
                    target,
                    text,
                }) {
                    if let Err(e) = client.call_raw(methods::MESSAGE_SEND, params).await {
                        state.push_local_system_message(format!("Error: {e}"));
                    }
                }
            }
        }
        Ok(CommandOutcome::ClearBuffer) => {
            if let Some(buf) = state.current_buffer_mut() {
                buf.messages.clear();
                buf.scroll_offset = 0;
                buf.history_exhausted = false;
            }
        }
        Ok(CommandOutcome::ToggleMouse(explicit)) => {
            let next = explicit.unwrap_or(!state.layout.mouse);
            set_mouse_capture(state, next);
        }
        Ok(CommandOutcome::Detach) => {
            state.should_detach = true;
        }
        Ok(CommandOutcome::Quit) => {
            state.should_quit = true;
        }
        Ok(CommandOutcome::OpenSearch { initial_query }) => {
            let networks: Vec<String> = state.networks.keys().cloned().collect();
            let q = initial_query.unwrap_or_default();
            state.search_modal = Some(SearchModalState::new(q.clone(), networks));
            if !q.trim().is_empty() {
                execute_modal_search(client, state).await;
            }
        }
        Ok(CommandOutcome::IgnoreList { network }) => {
            match client
                .call::<_, IgnoreListResult>(
                    methods::IGNORE_LIST,
                    &IgnoreListParams {
                        network: Some(network.clone()),
                    },
                )
                .await
            {
                Ok(res) => {
                    if res.rules.is_empty() {
                        state.push_local_system_message(format!(
                            "No active ignore rules on {network}."
                        ));
                    } else {
                        let list = res
                            .rules
                            .iter()
                            .map(|r| r.pattern.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        state.push_local_system_message(format!(
                            "Ignore rules on {network} ({}): {list}",
                            res.rules.len()
                        ));
                    }
                }
                Err(e) => state.push_local_system_message(format!("Ignore list error: {e}")),
            }
        }
        Ok(CommandOutcome::LoadHistory(count)) => {
            let limit = count.unwrap_or_else(|| state.layout.history_page_size.max(1));
            load_older_history(client, state, limit, true, history_tx).await;
        }
        Ok(CommandOutcome::Help(topic)) => match topic {
            Some(cmd) => {
                if let Some(spec) = registry.get(&cmd) {
                    state.push_local_system_message(format!(
                        "{} — {}",
                        spec.usage, spec.description
                    ));
                } else {
                    state.push_local_system_message(format!(
                        "Unknown command '/{cmd}'. Type /help for a list of commands."
                    ));
                }
            }
            None => {
                state.push_local_system_message("Available commands:");
                for spec in registry.specs() {
                    state.push_local_system_message(format!(
                        "  {:<32} {}",
                        spec.usage, spec.description
                    ));
                }
            }
        },
        Err(e) => state.push_local_system_message(format!("{e}")),
    }
}

async fn bootstrap_state(
    client: &IpcClient,
    state: &mut AppState,
    history_tx: Option<&HistoryTaskTx>,
) {
    if let Ok(list) = client
        .call::<_, NetworkListResult>(methods::NETWORK_LIST, &json!({}))
        .await
    {
        state.apply_network_list(list);
    }
    if let Ok(chans) = client
        .call::<_, ChannelListResult>(methods::CHANNEL_LIST, &ChannelListParams { network: None })
        .await
    {
        state.apply_channel_list(chans);
    }
    sync_active_buffer(client, state, history_tx).await;
}

/// Refreshes daemon network/channel state after an IPC reconnect or stream lag, and fetches
/// missed messages (`after_id` / `after_ts_ms`) for all open non-server buffers.
pub async fn resync_after_reconnect(client: &IpcClient, state: &mut AppState) {
    resync_after_reconnect_inner(client, state, None).await;
}

async fn resync_after_reconnect_inner(
    client: &IpcClient,
    state: &mut AppState,
    history_tx: Option<&HistoryTaskTx>,
) {
    bootstrap_state(client, state, history_tx).await;

    let limit = state.layout.history_page_size.max(1);
    let catchup_targets: Vec<(BufferId, Option<i64>, Option<i64>)> = state
        .buffers
        .iter()
        .filter(|(id, buf)| !id.is_server() && buf.history_loaded && !buf.loading_history)
        .map(|(id, buf)| {
            let after_id = buf.messages.iter().rev().find_map(|m| m.id);
            let after_ts_ms = if after_id.is_none() {
                buf.messages.last().map(|m| m.ts_ms)
            } else {
                None
            };
            (id.clone(), after_id, after_ts_ms)
        })
        .collect();

    for (id, after_id, after_ts_ms) in catchup_targets {
        let params = HistoryFetchParams {
            network: id.network.clone(),
            target: id.target.clone(),
            before_id: None,
            after_id,
            before_ts_ms: None,
            after_ts_ms,
            limit,
        };
        dispatch_history_fetch(
            client,
            state,
            id,
            params,
            limit,
            false,
            HistoryFetchMode::Catchup,
            history_tx,
        )
        .await;
    }
}

fn active_buffer_needs_history(state: &AppState) -> bool {
    let Some(id) = state.active_buffer.as_ref() else {
        return false;
    };
    if id.is_server() {
        return false;
    }
    state
        .buffers
        .get(id)
        .is_some_and(|b| !b.history_loaded && !b.history_exhausted && !b.loading_history)
}

async fn sync_active_buffer(
    client: &IpcClient,
    state: &mut AppState,
    history_tx: Option<&HistoryTaskTx>,
) {
    let Some(id) = state.active_buffer.clone() else {
        return;
    };
    if id.is_server() {
        return;
    }

    // Fetch names for channels
    if id.target.starts_with('#') || id.target.starts_with('&') {
        if let Ok(names) = client
            .call::<_, ChannelNamesResult>(
                methods::CHANNEL_NAMES,
                &ChannelNamesParams {
                    network: id.network.clone(),
                    channel: id.target.clone(),
                },
            )
            .await
        {
            state.apply_channel_names(names);
        }
    }

    // Fetch initial history page once when opening/reopening a buffer
    let needs_history = state
        .buffers
        .get(&id)
        .is_some_and(|b| !b.history_loaded && !b.history_exhausted && !b.loading_history);
    if needs_history {
        let limit = state.layout.history_page_size.max(1);
        if let Some(buf) = state.buffers.get_mut(&id) {
            buf.loading_history = true;
        }
        let params = HistoryFetchParams {
            network: id.network.clone(),
            target: id.target.clone(),
            before_id: None,
            after_id: None,
            before_ts_ms: None,
            after_ts_ms: None,
            limit,
        };
        dispatch_history_fetch(
            client,
            state,
            id,
            params,
            limit,
            false,
            HistoryFetchMode::Older,
            history_tx,
        )
        .await;
    }

    mark_active_read(client, state).await;
}

async fn load_older_history(
    client: &IpcClient,
    state: &mut AppState,
    limit: usize,
    verbose: bool,
    history_tx: Option<&HistoryTaskTx>,
) {
    let Some(id) = state.active_buffer.clone() else {
        return;
    };
    if id.is_server() {
        if verbose {
            state.push_local_system_message("History is only available in channel and DM buffers.");
        }
        return;
    }
    let (before_id, before_ts_ms) = match state.buffers.get_mut(&id) {
        Some(buf) => {
            if buf.history_exhausted {
                if verbose {
                    state
                        .set_transient_notice("Beginning of history reached", TRANSIENT_NOTICE_TTL);
                }
                return;
            }
            if buf.loading_history {
                if verbose {
                    state.set_persistent_notice("Loading older history...");
                }
                return;
            }
            buf.loading_history = true;
            let bid = buf.messages.iter().find_map(|m| m.id);
            let bts = if bid.is_none() {
                buf.messages.first().map(|m| m.ts_ms)
            } else {
                None
            };
            (bid, bts)
        }
        None => return,
    };

    if verbose {
        state.set_persistent_notice("Loading older history...");
    }

    let params = HistoryFetchParams {
        network: id.network.clone(),
        target: id.target.clone(),
        before_id,
        after_id: None,
        before_ts_ms,
        after_ts_ms: None,
        limit,
    };
    dispatch_history_fetch(
        client,
        state,
        id,
        params,
        limit,
        verbose,
        HistoryFetchMode::Older,
        history_tx,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_history_fetch(
    client: &IpcClient,
    state: &mut AppState,
    buffer_id: BufferId,
    params: HistoryFetchParams,
    limit: usize,
    verbose: bool,
    mode: HistoryFetchMode,
    history_tx: Option<&HistoryTaskTx>,
) {
    if let Some(tx) = history_tx {
        let client = client.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            let result = client
                .call::<_, HistoryFetchResult>(methods::HISTORY_FETCH, &params)
                .await;
            let _ = tx.send(HistoryFetchOutcome {
                buffer_id,
                limit,
                verbose,
                mode,
                result,
            });
        });
    } else {
        let result = client
            .call::<_, HistoryFetchResult>(methods::HISTORY_FETCH, &params)
            .await;
        apply_history_outcome(
            state,
            HistoryFetchOutcome {
                buffer_id,
                limit,
                verbose,
                mode,
                result,
            },
        );
    }
}

fn apply_history_outcome(state: &mut AppState, outcome: HistoryFetchOutcome) {
    match outcome.result {
        Ok(hist) => {
            let fetched = hist.messages.len();
            let exhausted = fetched < outcome.limit;
            let is_active = state.active_buffer.as_ref() == Some(&outcome.buffer_id);
            if let Some(buf) = state.buffers.get_mut(&outcome.buffer_id) {
                match outcome.mode {
                    HistoryFetchMode::Older => {
                        buf.prepend_history(hist.messages, outcome.limit);
                    }
                    HistoryFetchMode::Catchup => {
                        buf.merge_catchup_history(hist.messages, is_active);
                    }
                }
            }
            if outcome.verbose {
                if fetched == 0 {
                    state
                        .set_transient_notice("Beginning of history reached", TRANSIENT_NOTICE_TTL);
                } else if exhausted {
                    state.set_transient_notice(
                        format!("Loaded {fetched} older message(s) (beginning of history)"),
                        TRANSIENT_NOTICE_TTL,
                    );
                } else {
                    state.set_transient_notice(
                        format!("Loaded {fetched} older message(s)"),
                        TRANSIENT_NOTICE_TTL,
                    );
                }
            } else if state.status_notice.as_deref() == Some("Loading older history...") {
                state.clear_notice();
            }
        }
        Err(e) => {
            if let Some(buf) = state.buffers.get_mut(&outcome.buffer_id) {
                buf.loading_history = false;
            }
            state.set_transient_notice(format!("History error: {e}"), TRANSIENT_NOTICE_TTL);
        }
    }
}

async fn mark_active_read(client: &IpcClient, state: &mut AppState) {
    let Some(id) = state.active_buffer.clone() else {
        return;
    };
    if id.is_server() {
        return;
    }
    let (last_ts, last_id) = match state.buffers.get_mut(&id) {
        Some(buf) => {
            buf.clear_unread_badges();
            let ts = buf.messages.last().map(|m| m.ts_ms).unwrap_or(0);
            let mid = buf.messages.iter().rev().find_map(|m| m.id);
            (ts, mid)
        }
        None => return,
    };
    let _ = client
        .call_raw(
            methods::HISTORY_MARK_READ,
            serde_json::to_value(HistoryMarkReadParams {
                network: id.network,
                target: id.target,
                last_read_ts_ms: last_ts,
                last_read_msg_id: last_id,
            })
            .unwrap(),
        )
        .await;
}

fn set_mouse_capture(state: &mut AppState, enabled: bool) {
    state.layout.mouse = enabled;
    let mut stdout = io::stdout();
    if enabled {
        let _ = execute!(stdout, EnableMouseCapture);
        state.set_transient_notice("Mouse capture enabled", TRANSIENT_NOTICE_TTL);
    } else {
        let _ = execute!(stdout, DisableMouseCapture);
        state.set_transient_notice(
            "Mouse capture disabled (native text selection active)",
            TRANSIENT_NOTICE_TTL,
        );
    }
}

fn maybe_emit_notification(notifier: &mut Notifier, event: &IpcEvent) {
    let IpcEvent::MessageReceived {
        network,
        target,
        sender,
        text,
        is_highlight,
        is_echo,
        ..
    } = event
    else {
        return;
    };
    if *is_echo {
        return;
    }
    let is_dm = !target.starts_with('#') && !target.starts_with('&');
    if !*is_highlight && !is_dm {
        return;
    }
    let buffer_id = BufferId::new(network, target);
    let title = if is_dm {
        sender.as_deref().unwrap_or(target.as_str())
    } else {
        target.as_str()
    };
    let body = match sender.as_deref() {
        Some(nick) if !is_dm => format!("<{nick}> {text}"),
        _ => text.clone(),
    };
    if let Some(seq) = notifier.maybe_notify(&buffer_id, title, &body, Instant::now()) {
        let mut stdout = io::stdout();
        let _ = stdout.write_all(seq.as_bytes());
        let _ = stdout.flush();
    }
}

fn point_in_rect(col: u16, row: u16, rect: (u16, u16, u16, u16)) -> bool {
    let (x, y, w, h) = rect;
    col >= x && col < x.saturating_add(w) && row >= y && row < y.saturating_add(h)
}

async fn execute_modal_search(client: &IpcClient, state: &mut AppState) {
    let Some((query, scope)) = state
        .search_modal
        .as_ref()
        .map(|m| (m.query.trim().to_string(), m.scope.clone()))
    else {
        return;
    };
    if query.is_empty() {
        if let Some(ref mut modal) = state.search_modal {
            modal.results.clear();
            modal.selected = 0;
            modal.error = None;
            modal.last_executed_query = None;
        }
        return;
    }

    let search_res: Result<Vec<crusty_ipc::HistoryMessageDto>, TuiError> = match scope {
        SearchScope::Global => client
            .call::<_, HistorySearchResult>(
                methods::HISTORY_SEARCH,
                &HistorySearchParams {
                    query: query.clone(),
                    network: None,
                    target: None,
                    sender_nick: None,
                    limit: 50,
                },
            )
            .await
            .map(|r| r.messages),
        SearchScope::Networks(nets) => {
            let mut combined = Vec::new();
            for net in nets {
                match client
                    .call::<_, HistorySearchResult>(
                        methods::HISTORY_SEARCH,
                        &HistorySearchParams {
                            query: query.clone(),
                            network: Some(net),
                            target: None,
                            sender_nick: None,
                            limit: 50,
                        },
                    )
                    .await
                {
                    Ok(res) => combined.extend(res.messages),
                    Err(e) => {
                        if let Some(ref mut modal) = state.search_modal {
                            modal.error = Some(e.to_string());
                            modal.last_executed_query = Some(query);
                        }
                        return;
                    }
                }
            }
            combined.sort_by(|a, b| b.ts_ms.cmp(&a.ts_ms).then_with(|| b.id.cmp(&a.id)));
            combined.truncate(50);
            Ok(combined)
        }
    };

    if let Some(ref mut modal) = state.search_modal {
        modal.last_executed_query = Some(query);
        modal.selected = 0;
        match search_res {
            Ok(msgs) => {
                modal.results = msgs;
                modal.error = None;
            }
            Err(e) => {
                modal.results.clear();
                modal.error = Some(e.to_string());
            }
        }
    }
}

async fn jump_to_search_result(
    msg: crusty_ipc::HistoryMessageDto,
    state: &mut AppState,
    client: Option<&IpcClient>,
    history_tx: Option<&HistoryTaskTx>,
) {
    let id = BufferId::new(&msg.network, &msg.target);
    state.ensure_buffer(&msg.network, &msg.target);
    state.select_buffer(id.clone());
    state.focused_pane = FocusedPane::Chat;

    let highlight = HighlightedMessage {
        buffer_id: id.clone(),
        msg_id: Some(msg.id),
        ts_ms: msg.ts_ms,
        body: msg.body.clone(),
        expires_at: Instant::now() + SEARCH_HIGHLIGHT_TTL,
    };
    state.highlighted_message = Some(highlight.clone());

    let already_loaded = state
        .buffers
        .get(&id)
        .is_some_and(|b| b.messages.iter().any(|m| highlight.matches(&id, m)));

    if !already_loaded {
        if let Some(c) = client {
            // Fetch a window of history containing the target message ID so it is visible.
            let params = HistoryFetchParams {
                network: msg.network.clone(),
                target: msg.target.clone(),
                before_id: Some(msg.id.saturating_add(25)),
                after_id: None,
                before_ts_ms: None,
                after_ts_ms: None,
                limit: 50,
            };
            if let Ok(hist) = c
                .call::<_, HistoryFetchResult>(methods::HISTORY_FETCH, &params)
                .await
            {
                if let Some(buf) = state.buffers.get_mut(&id) {
                    buf.merge_catchup_history(hist.messages, true);
                }
            }
        }
    }

    // Scroll the target buffer so the highlighted message is brought into view.
    if let Some(buf) = state.buffers.get_mut(&id) {
        if let Some(pos) = buf.messages.iter().position(|m| highlight.matches(&id, m)) {
            let from_bottom = buf.messages.len().saturating_sub(pos + 1);
            buf.scroll_offset = from_bottom;
        }
    }

    if let Some(c) = client {
        sync_active_buffer(c, state, history_tx).await;
    }
}

async fn handle_search_modal_key(
    key_ev: KeyEvent,
    state: &mut AppState,
    client: Option<&IpcClient>,
    history_tx: Option<&HistoryTaskTx>,
) {
    match (key_ev.code, key_ev.modifiers) {
        (KeyCode::Esc, _) => {
            state.search_modal = None;
        }
        (KeyCode::Tab, _) => {
            if let Some(ref mut modal) = state.search_modal {
                modal.cycle_scope();
                modal.last_executed_query = None;
            }
            if let Some(c) = client {
                if state
                    .search_modal
                    .as_ref()
                    .is_some_and(|m| !m.query.trim().is_empty())
                {
                    execute_modal_search(c, state).await;
                }
            }
        }
        (KeyCode::Up, _) | (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
            if let Some(ref mut modal) = state.search_modal {
                modal.selected = modal.selected.saturating_sub(1);
            }
        }
        (KeyCode::Down, _) | (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
            if let Some(ref mut modal) = state.search_modal {
                if !modal.results.is_empty() {
                    modal.selected = (modal.selected + 1).min(modal.results.len() - 1);
                }
            }
        }
        (KeyCode::Backspace, _) => {
            if let Some(ref mut modal) = state.search_modal {
                modal.query.pop();
            }
        }
        (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            if let Some(ref mut modal) = state.search_modal {
                modal.query.push(ch);
            }
        }
        (KeyCode::Enter, _) => {
            let needs_search = state.search_modal.as_ref().is_some_and(|m| {
                let q = m.query.trim();
                !q.is_empty() && m.last_executed_query.as_deref() != Some(q)
            });
            if needs_search {
                if let Some(c) = client {
                    execute_modal_search(c, state).await;
                }
                return;
            }
            let chosen = state
                .search_modal
                .take()
                .and_then(|m| m.results.into_iter().nth(m.selected));
            if let Some(msg) = chosen {
                jump_to_search_result(msg, state, client, history_tx).await;
            }
        }
        _ => {}
    }
}

async fn handle_mouse_event(
    mouse_ev: MouseEvent,
    state: &mut AppState,
    client: Option<&IpcClient>,
    registry: &CommandRegistry,
    history_tx: Option<&HistoryTaskTx>,
    last_click: &mut Option<(Instant, u16, u16)>,
) {
    if let Some(ref mut modal) = state.search_modal {
        match mouse_ev.kind {
            MouseEventKind::ScrollUp => {
                modal.selected = modal.selected.saturating_sub(1);
            }
            MouseEventKind::ScrollDown => {
                if !modal.results.is_empty() {
                    modal.selected = (modal.selected + 1).min(modal.results.len() - 1);
                }
            }
            _ => {}
        }
        return;
    }

    let areas = state.last_areas.get();
    let col = mouse_ev.column;
    let row = mouse_ev.row;

    match mouse_ev.kind {
        MouseEventKind::ScrollUp => {
            if areas
                .buffer_tree
                .is_some_and(|r| point_in_rect(col, row, r))
            {
                if let Some(c) = client {
                    handle_action_inner(Action::PrevBuffer, state, c, registry, history_tx).await;
                } else {
                    handle_offline_action(Action::PrevBuffer, state);
                }
            } else if areas.nicklist.is_some_and(|r| point_in_rect(col, row, r)) {
                state.nicklist_up();
            } else if areas.chat.is_some_and(|r| point_in_rect(col, row, r)) {
                if let Some(c) = client {
                    handle_action_inner(Action::ScrollUp(3), state, c, registry, history_tx).await;
                } else {
                    handle_offline_action(Action::ScrollUp(3), state);
                }
            }
        }
        MouseEventKind::ScrollDown => {
            if areas
                .buffer_tree
                .is_some_and(|r| point_in_rect(col, row, r))
            {
                if let Some(c) = client {
                    handle_action_inner(Action::NextBuffer, state, c, registry, history_tx).await;
                } else {
                    handle_offline_action(Action::NextBuffer, state);
                }
            } else if areas.nicklist.is_some_and(|r| point_in_rect(col, row, r)) {
                state.nicklist_down();
            } else if areas.chat.is_some_and(|r| point_in_rect(col, row, r)) {
                if let Some(c) = client {
                    handle_action_inner(Action::ScrollDown(3), state, c, registry, history_tx)
                        .await;
                } else {
                    handle_offline_action(Action::ScrollDown(3), state);
                }
            }
        }
        MouseEventKind::Down(MouseButton::Left) => {
            let now = Instant::now();
            let is_double_click = last_click.is_some_and(|(prev_t, prev_col, prev_row)| {
                now.saturating_duration_since(prev_t) <= DOUBLE_CLICK_WINDOW
                    && row == prev_row
                    && col.abs_diff(prev_col) <= 2
            });
            *last_click = if is_double_click {
                None
            } else {
                Some((now, col, row))
            };

            if let Some(r) = areas.buffer_tree.filter(|&r| point_in_rect(col, row, r)) {
                state.focused_pane = FocusedPane::BufferTree;
                // Inner rows start 1 cell below top border
                let inner_y = r.1.saturating_add(1);
                let inner_bottom = r.1.saturating_add(r.3.saturating_sub(1));
                if row >= inner_y && row < inner_bottom {
                    let idx = usize::from(row - inner_y);
                    let visible = state.visible_buffer_tree_ids();
                    if let Some(clicked_id) = visible.get(idx).cloned() {
                        if state.active_buffer.as_ref() == Some(&clicked_id)
                            && clicked_id.is_server()
                        {
                            state.toggle_collapse_active_network();
                        } else {
                            state.select_buffer(clicked_id);
                        }
                        if let Some(c) = client {
                            sync_active_buffer(c, state, history_tx).await;
                        }
                    }
                }
            } else if let Some(r) = areas.nicklist.filter(|&r| point_in_rect(col, row, r)) {
                state.focused_pane = FocusedPane::Nicklist;
                let inner_y = r.1.saturating_add(1);
                let inner_bottom = r.1.saturating_add(r.3.saturating_sub(1));
                if row >= inner_y && row < inner_bottom {
                    let idx = usize::from(row - inner_y);
                    let mut double_clicked_target: Option<(String, String)> = None;
                    if let Some(buf) = state.current_buffer_mut() {
                        if idx < buf.members.len() {
                            buf.selected_nick_index = idx;
                            if is_double_click {
                                double_clicked_target =
                                    Some((buf.id.network.clone(), buf.members[idx].nick.clone()));
                            }
                        }
                    }
                    if let Some((network, nick)) = double_clicked_target {
                        state.ensure_buffer(&network, &nick);
                        state.select_buffer(BufferId::new(&network, &nick));
                        state.focused_pane = FocusedPane::Chat;
                        if let Some(c) = client {
                            sync_active_buffer(c, state, history_tx).await;
                        }
                    }
                }
            } else if areas.chat.is_some_and(|r| point_in_rect(col, row, r)) {
                state.focused_pane = FocusedPane::Chat;
                if is_double_click {
                    let hit_nick = state
                        .last_chat_nick_hits
                        .borrow()
                        .iter()
                        .find(|h| h.row == row && col >= h.col_start && col <= h.col_end)
                        .map(|h| h.nick.clone());
                    if let (Some(nick), Some(network)) = (
                        hit_nick,
                        state.active_buffer.as_ref().map(|id| id.network.clone()),
                    ) {
                        state.ensure_buffer(&network, &nick);
                        state.select_buffer(BufferId::new(&network, &nick));
                        if let Some(c) = client {
                            sync_active_buffer(c, state, history_tx).await;
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

struct TerminalRestoreGuard;

impl Drop for TerminalRestoreGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LayoutConfig;

    #[test]
    fn ipc_reconnect_backoff_grows_caps_and_resets() {
        let mut bo = IpcReconnectBackoff::default();
        assert_eq!(bo.next_delay(), Duration::from_secs(1));
        assert_eq!(bo.next_delay(), Duration::from_secs(2));
        assert_eq!(bo.next_delay(), Duration::from_secs(4));
        assert_eq!(bo.next_delay(), Duration::from_secs(8));
        assert_eq!(bo.next_delay(), Duration::from_secs(16));
        assert_eq!(bo.next_delay(), Duration::from_secs(30));
        assert_eq!(bo.next_delay(), Duration::from_secs(30));
        assert_eq!(bo.attempt(), 7);

        bo.reset();
        assert_eq!(bo.attempt(), 0);
        assert_eq!(bo.next_delay(), Duration::from_secs(1));
    }

    #[test]
    fn offline_actions_allow_navigation_and_quit_while_disconnected() {
        let mut state = AppState::new(LayoutConfig::default());
        state.ensure_buffer("libera", "#rust");
        state.ensure_buffer("libera", "#linux");
        state.select_buffer(BufferId::new("libera", "#rust"));

        handle_offline_action(Action::NextBuffer, &mut state);
        assert_ne!(state.active_buffer, Some(BufferId::new("libera", "#rust")));

        handle_offline_action(Action::Quit, &mut state);
        assert!(state.should_quit);
    }

    #[test]
    fn search_modal_cycles_global_and_network_scopes() {
        let mut modal = SearchModalState::new(String::new(), vec!["libera".into(), "oftc".into()]);
        assert_eq!(modal.scope, SearchScope::Global);
        modal.cycle_scope();
        assert_eq!(modal.scope, SearchScope::Networks(vec!["libera".into()]));
        modal.cycle_scope();
        assert_eq!(modal.scope, SearchScope::Networks(vec!["oftc".into()]));
        modal.cycle_scope();
        assert_eq!(modal.scope, SearchScope::Global);
    }

    #[test]
    fn disconnect_and_reconnect_preserves_open_channels_queries_and_messages() {
        use crusty_ipc::ConnectionPhaseDto;

        let mut state = AppState::new(LayoutConfig::default());
        state.ensure_network("libera");
        state.ensure_buffer("libera", "#rust");
        state.ensure_buffer("libera", "alice");
        let ch_id = BufferId::new("libera", "#rust");
        let dm_id = BufferId::new("libera", "alice");

        state
            .buffers
            .get_mut(&ch_id)
            .unwrap()
            .messages
            .push(crate::DisplayMessage {
                id: Some(1),
                msgid: None,
                ts_ms: 1000,
                sender: Some("bob".into()),
                kind: "privmsg".into(),
                text: "keep me".into(),
                is_highlight: false,
                is_echo: false,
            });
        state
            .buffers
            .get_mut(&dm_id)
            .unwrap()
            .messages
            .push(crate::DisplayMessage {
                id: Some(2),
                msgid: None,
                ts_ms: 2000,
                sender: Some("alice".into()),
                kind: "privmsg".into(),
                text: "private message".into(),
                is_highlight: false,
                is_echo: false,
            });

        // Simulate disconnect + server PART during disconnect + reconnect
        state.apply_event(EventEnvelope {
            seq: 1,
            ts: "2026-12-13T00:00:00Z".into(),
            event: IpcEvent::NetworkStateChanged {
                network: "libera".into(),
                phase: ConnectionPhaseDto::Disconnected,
                nick: "me".into(),
            },
        });
        state.apply_event(EventEnvelope {
            seq: 2,
            ts: "2026-12-13T00:00:01Z".into(),
            event: IpcEvent::ChannelParted {
                network: "libera".into(),
                channel: "#rust".into(),
                nick: "me".into(),
                sender_mask: None,
                account: None,
                reason: None,
                is_self: true,
            },
        });
        state.apply_event(EventEnvelope {
            seq: 3,
            ts: "2026-12-13T00:00:02Z".into(),
            event: IpcEvent::NetworkStateChanged {
                network: "libera".into(),
                phase: ConnectionPhaseDto::Registered,
                nick: "me".into(),
            },
        });

        assert!(state.buffers.contains_key(&ch_id));
        assert!(state.buffers.contains_key(&dm_id));
        assert!(state
            .buffers
            .get(&ch_id)
            .unwrap()
            .messages
            .iter()
            .any(|m| m.text == "keep me"));
        assert!(state
            .buffers
            .get(&dm_id)
            .unwrap()
            .messages
            .iter()
            .any(|m| m.text == "private message"));
    }
}
