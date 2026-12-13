use std::io;
use std::sync::Once;
use std::time::Duration;

const TRANSIENT_NOTICE_TTL: Duration = Duration::from_secs(3);
const IPC_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
static PANIC_HOOK_ONCE: Once = Once::new();

fn install_terminal_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen);
            prev(info);
        }));
    });
}

use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste, Event, EventStream};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crusty_ipc::{
    methods, ChannelListParams, ChannelListResult, ChannelNamesParams, ChannelNamesResult,
    ChannelPartParams, EventEnvelope, HistoryFetchParams, HistoryFetchResult,
    HistoryMarkReadParams, HistorySearchResult, IpcEvent, MessageSendParams, NetworkListResult,
};
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use serde_json::json;
use tokio::sync::mpsc;

use crate::action::{Action, Keymap};
use crate::client::IpcClient;
use crate::commands::{complete_next, complete_prev, CommandOutcome, CommandRegistry};
use crate::config::TuiConfig;
use crate::error::TuiError;
use crate::state::{AppState, BufferId, BufferKind, FocusedPane};
use crate::theme::Theme;
use crate::ui;

struct HistoryFetchOutcome {
    buffer_id: BufferId,
    limit: usize,
    verbose: bool,
    result: Result<HistoryFetchResult, TuiError>,
}

type HistoryTaskTx = mpsc::UnboundedSender<HistoryFetchOutcome>;

/// Runs the interactive `ratatui` + `crossterm` TUI loop against a connected [`IpcClient`].
pub async fn run_interactive(
    client: IpcClient,
    mut event_rx: mpsc::Receiver<EventEnvelope>,
    config: TuiConfig,
    utc_offset: time::UtcOffset,
) -> Result<(), TuiError> {
    let theme = Theme::from_config(&config.theme);
    let keymap = Keymap::from_config(&config.keybindings);
    let registry = CommandRegistry::with_defaults();
    let mut state = AppState::new(config.layout.clone());
    state.utc_offset = utc_offset;

    let (history_tx, mut history_rx) = mpsc::unbounded_channel::<HistoryFetchOutcome>();

    bootstrap_state(&client, &mut state, Some(&history_tx)).await;

    // Install terminal restore guard & panic hook
    install_terminal_panic_hook();
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
    let _restore = TerminalRestoreGuard;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut term_events = EventStream::new();
    let mut ipc_ping_interval = tokio::time::interval(IPC_KEEPALIVE_INTERVAL);
    ipc_ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate first tick at t=0.
    ipc_ping_interval.tick().await;

    loop {
        terminal.draw(|frame| ui::draw(frame, &state, &theme))?;

        if state.should_quit || state.should_detach {
            let _ = client.call_raw(methods::SESSION_DETACH, json!({})).await;
            break;
        }

        tokio::select! {
            maybe_term = term_events.next() => {
                match maybe_term {
                    Some(Ok(Event::Key(key_ev))) => {
                        if let Some(action) = keymap.resolve(key_ev) {
                            handle_action_inner(action, &mut state, &client, &registry, Some(&history_tx)).await;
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
                    Some(Ok(Event::Resize(w, _))) => {
                        state.last_terminal_width.set(w);
                        state.normalize_focus();
                    }
                    Some(Err(_)) | None => break,
                    _ => {}
                }
            }
            maybe_ipc = event_rx.recv() => {
                match maybe_ipc {
                    Some(env) => {
                        let lagged = matches!(env.event, IpcEvent::StreamLagged { .. });
                        state.apply_event(env);
                        if lagged {
                            bootstrap_state(&client, &mut state, Some(&history_tx)).await;
                        } else if active_buffer_needs_history(&state) {
                            sync_active_buffer(&client, &mut state, Some(&history_tx)).await;
                        }
                    }
                    None => {
                        return Err(TuiError::Ipc(crusty_ipc::IpcError::Io(
                            std::io::Error::new(
                                std::io::ErrorKind::ConnectionReset,
                                "disconnected from crustyd",
                            ),
                        )));
                    }
                }
            }
            maybe_hist = history_rx.recv() => {
                if let Some(outcome) = maybe_hist {
                    apply_history_outcome(&mut state, outcome);
                }
            }
            _ = ipc_ping_interval.tick() => {
                client.call_raw(methods::SESSION_PING, json!({})).await?;
            }
            _ = async {
                match state.status_notice_expires_at {
                    Some(deadline) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {
                state.clear_expired_notice(std::time::Instant::now());
            }
        }
    }

    Ok(())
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
            if let Err(e) = client.call_raw(&method, params).await {
                state.push_local_system_message(format!("Error: {e}"));
            } else if method == methods::NETWORK_MOTD
                && state
                    .active_buffer
                    .as_ref()
                    .is_some_and(|id| !id.is_server())
            {
                state.set_transient_notice(
                    "MOTD requested — see *server* buffer",
                    TRANSIENT_NOTICE_TTL,
                );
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
        Ok(CommandOutcome::Detach) => {
            state.should_detach = true;
        }
        Ok(CommandOutcome::Quit) => {
            state.should_quit = true;
        }
        Ok(CommandOutcome::Search(params)) => {
            match client
                .call::<_, HistorySearchResult>(methods::HISTORY_SEARCH, &params)
                .await
            {
                Ok(res) => {
                    if res.messages.is_empty() {
                        state.push_local_system_message(format!(
                            "Search '{}': no matches",
                            params.query
                        ));
                    } else {
                        state.push_local_system_message(format!(
                            "Search '{}' ({} matches):",
                            params.query,
                            res.messages.len()
                        ));
                        for m in res.messages {
                            state.push_local_system_message(format!(
                                "  {}/{} <{}> {}",
                                m.network,
                                m.target,
                                m.sender_nick.as_deref().unwrap_or("*"),
                                m.body
                            ));
                        }
                    }
                }
                Err(e) => state.push_local_system_message(format!("Search error: {e}")),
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
        dispatch_history_fetch(client, state, id, params, limit, false, history_tx).await;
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
    dispatch_history_fetch(client, state, id, params, limit, verbose, history_tx).await;
}

async fn dispatch_history_fetch(
    client: &IpcClient,
    state: &mut AppState,
    buffer_id: BufferId,
    params: HistoryFetchParams,
    limit: usize,
    verbose: bool,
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
            if let Some(buf) = state.buffers.get_mut(&outcome.buffer_id) {
                buf.prepend_history(hist.messages, outcome.limit);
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

struct TerminalRestoreGuard;

impl Drop for TerminalRestoreGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen);
    }
}
