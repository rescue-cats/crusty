use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use crusty_ipc::{
    ChannelListResult, ChannelMemberDto, ChannelNamesResult, ConnectionPhaseDto, EventEnvelope,
    HistoryMessageDto, IpcEvent, NetworkListResult,
};

use crate::config::LayoutConfig;

const MAX_INPUT_HISTORY: usize = 200;
const MAX_BUFFER_MESSAGES: usize = 5_000;

/// Unique identifier for a chat buffer in `AppState`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BufferId {
    pub network: String,
    /// Canonical lowercase target (`"*server*"` for the network status buffer).
    pub target: String,
}

impl BufferId {
    pub const SERVER_TARGET: &'static str = "*server*";

    #[must_use]
    pub fn server(network: impl Into<String>) -> Self {
        Self {
            network: network.into(),
            target: Self::SERVER_TARGET.to_string(),
        }
    }

    #[must_use]
    pub fn new(network: impl Into<String>, target: impl AsRef<str>) -> Self {
        Self {
            network: network.into(),
            target: target.as_ref().to_ascii_lowercase(),
        }
    }

    #[must_use]
    pub fn is_server(&self) -> bool {
        self.target == Self::SERVER_TARGET
    }
}

/// Category of a buffer in the buffer tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferKind {
    Server,
    Channel,
    Query,
}

/// Which UI pane currently has keyboard focus (`Alt+Left` / `Alt+Right`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FocusedPane {
    BufferTree,
    #[default]
    Chat,
    Nicklist,
}

/// Single rendered line/message inside a buffer's scrollback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayMessage {
    pub id: Option<i64>,
    pub msgid: Option<String>,
    pub ts_ms: i64,
    pub sender: Option<String>,
    pub kind: String,
    pub text: String,
    pub is_highlight: bool,
    pub is_echo: bool,
}

/// State of a single buffer (channel, query/DM, or server status buffer).
#[derive(Debug, Clone)]
pub struct BufferState {
    pub id: BufferId,
    pub display_name: String,
    pub kind: BufferKind,
    pub topic: Option<String>,
    pub modes: String,
    pub members: Vec<ChannelMemberDto>,
    pub messages: Vec<DisplayMessage>,
    pub unread_count: usize,
    pub has_highlight: bool,
    pub last_read_index: Option<usize>,
    pub scroll_offset: usize,
    /// Last rendered maximum scroll offset (in wrapped visual rows), updated by `ui::draw`.
    pub last_max_scroll: Cell<usize>,
    pub selected_nick_index: usize,
    pub history_loaded: bool,
    pub history_exhausted: bool,
    pub loading_history: bool,
    /// Recently active nicks in this buffer (newest first) for tab completion.
    pub recent_nicks: VecDeque<String>,
}

impl BufferState {
    #[must_use]
    pub fn new(id: BufferId, display_name: String, kind: BufferKind) -> Self {
        Self {
            id,
            display_name,
            kind,
            topic: None,
            modes: String::new(),
            members: Vec::new(),
            messages: Vec::new(),
            unread_count: 0,
            has_highlight: false,
            last_read_index: None,
            scroll_offset: 0,
            last_max_scroll: Cell::new(0),
            selected_nick_index: 0,
            history_loaded: false,
            history_exhausted: false,
            loading_history: false,
            recent_nicks: VecDeque::new(),
        }
    }

    pub fn push_message(&mut self, msg: DisplayMessage, is_active: bool) {
        let is_backdated = self
            .messages
            .last()
            .is_some_and(|last| msg.ts_ms.saturating_add(5_000) < last.ts_ms);
        let is_duplicate = self.messages.iter().rev().any(|m| {
            if let (Some(ref a), Some(ref b)) = (&m.msgid, &msg.msgid) {
                if a == b {
                    return true;
                }
            }
            if m.sender == msg.sender && m.kind == msg.kind && m.text == msg.text {
                let dt = (m.ts_ms - msg.ts_ms).abs();
                // 1. Backdated server pre-join replay matching an already-displayed message (±2s).
                if is_backdated && dt <= 2_000 {
                    return true;
                }
                // 2. Live IPC event that raced behind an initial `history.fetch` DB row (`m.id.is_some()`).
                if msg.id.is_none() && m.id.is_some() && dt <= 60_000 {
                    return true;
                }
            }
            false
        });
        if is_duplicate {
            return;
        }
        if let Some(ref nick) = msg.sender {
            self.record_recent_nick(nick);
        }
        if !is_active && !msg.is_echo {
            if self.unread_count == 0 {
                self.last_read_index = Some(self.messages.len());
            }
            self.unread_count += 1;
            if msg.is_highlight {
                self.has_highlight = true;
            }
        }
        self.messages.push(msg);
        // Bound in-memory scrollback when anchored at the bottom to prevent unbounded RAM growth.
        if self.scroll_offset == 0 && self.messages.len() > MAX_BUFFER_MESSAGES {
            let excess = self.messages.len() - MAX_BUFFER_MESSAGES;
            self.messages.drain(0..excess);
            self.last_read_index = self.last_read_index.and_then(|idx| idx.checked_sub(excess));
            self.history_exhausted = false;
        }
    }

    pub fn prepend_history(&mut self, rows: Vec<HistoryMessageDto>, requested: usize) {
        self.history_loaded = true;
        if rows.len() < requested {
            self.history_exhausted = true;
        }
        if rows.is_empty() {
            self.loading_history = false;
            return;
        }
        let first_live_ts = self.messages.first().map(|m| m.ts_ms);
        let mut older: Vec<DisplayMessage> = Vec::with_capacity(rows.len());
        let mut newer: Vec<DisplayMessage> = Vec::new();
        for r in rows {
            let formatted_text = format_history_row(&self.display_name, &r);
            if let Some(existing) = self.messages.iter_mut().find(|m| {
                m.id == Some(r.id)
                    || (r.msgid.is_some() && m.msgid == r.msgid)
                    || (m.sender == r.sender_nick
                        && m.kind == r.kind
                        && m.text == formatted_text
                        && ((m.id.is_none() && (m.ts_ms - r.ts_ms).abs() <= 60_000)
                            || (m.ts_ms - r.ts_ms).abs() <= 2_000))
            }) {
                if existing.id.is_none() {
                    existing.id = Some(r.id);
                }
                if existing.msgid.is_none() {
                    existing.msgid = r.msgid;
                }
                continue;
            }
            let already_queued = older.iter().chain(newer.iter()).any(|m| {
                m.id == Some(r.id)
                    || (r.msgid.is_some() && m.msgid == r.msgid)
                    || (m.sender == r.sender_nick
                        && m.kind == r.kind
                        && m.text == formatted_text
                        && (m.ts_ms - r.ts_ms).abs() <= 2_000)
            });
            if already_queued {
                continue;
            }
            let display = DisplayMessage {
                id: Some(r.id),
                msgid: r.msgid,
                ts_ms: r.ts_ms,
                sender: r.sender_nick,
                kind: r.kind,
                text: formatted_text,
                is_highlight: r.is_highlight,
                is_echo: false,
            };
            if first_live_ts.is_some_and(|live_ts| display.ts_ms > live_ts) {
                newer.push(display);
            } else {
                older.push(display);
            }
        }
        let added_older = older.len();
        if added_older > 0 {
            older.extend(std::mem::take(&mut self.messages));
            self.messages = older;
            if let Some(idx) = self.last_read_index {
                self.last_read_index = Some(idx + added_older);
            }
        }
        for msg in newer {
            let pos = self
                .messages
                .iter()
                .position(|m| m.ts_ms > msg.ts_ms)
                .unwrap_or(self.messages.len());
            self.messages.insert(pos, msg);
            if let Some(idx) = self.last_read_index {
                if pos <= idx {
                    self.last_read_index = Some(idx + 1);
                }
            }
        }
        self.loading_history = false;
    }

    /// Merges newer catch-up history rows fetched after an IPC reconnect (`after_id` / `after_ts_ms`).
    ///
    /// Deduplicates against existing messages without altering `history_exhausted`, and updates
    /// unread/highlight indicators when `is_active` is `false`.
    pub fn merge_catchup_history(&mut self, rows: Vec<HistoryMessageDto>, is_active: bool) {
        self.history_loaded = true;
        self.loading_history = false;
        if rows.is_empty() {
            return;
        }
        let mut added = 0usize;
        let mut any_highlight = false;
        for r in rows {
            let formatted_text = format_history_row(&self.display_name, &r);
            if let Some(existing) = self.messages.iter_mut().find(|m| {
                m.id == Some(r.id)
                    || (r.msgid.is_some() && m.msgid == r.msgid)
                    || (m.sender == r.sender_nick
                        && m.kind == r.kind
                        && m.text == formatted_text
                        && ((m.id.is_none() && (m.ts_ms - r.ts_ms).abs() <= 60_000)
                            || (m.ts_ms - r.ts_ms).abs() <= 2_000))
            }) {
                if existing.id.is_none() {
                    existing.id = Some(r.id);
                }
                if existing.msgid.is_none() {
                    existing.msgid = r.msgid;
                }
                continue;
            }
            if r.is_highlight {
                any_highlight = true;
            }
            let display = DisplayMessage {
                id: Some(r.id),
                msgid: r.msgid,
                ts_ms: r.ts_ms,
                sender: r.sender_nick,
                kind: r.kind,
                text: formatted_text,
                is_highlight: r.is_highlight,
                is_echo: false,
            };
            let pos = self
                .messages
                .iter()
                .position(|m| m.ts_ms > display.ts_ms)
                .unwrap_or(self.messages.len());
            self.messages.insert(pos, display);
            if let Some(idx) = self.last_read_index {
                if pos <= idx {
                    self.last_read_index = Some(idx + 1);
                }
            }
            added += 1;
        }
        if added > 0 {
            if is_active {
                self.mark_read();
            } else {
                self.unread_count = self.unread_count.saturating_add(added);
                if any_highlight {
                    self.has_highlight = true;
                }
            }
        }
    }

    pub fn sort_members(&mut self) {
        self.members.sort_by(|a, b| {
            let ra = best_prefix_rank(&a.prefixes);
            let rb = best_prefix_rank(&b.prefixes);
            ra.cmp(&rb).then_with(|| {
                a.nick
                    .to_ascii_lowercase()
                    .cmp(&b.nick.to_ascii_lowercase())
            })
        });
        self.clamp_selected_nick();
    }

    pub fn clamp_selected_nick(&mut self) {
        if self.members.is_empty() {
            self.selected_nick_index = 0;
        } else if self.selected_nick_index >= self.members.len() {
            self.selected_nick_index = self.members.len() - 1;
        }
    }

    pub fn mark_read(&mut self) {
        self.unread_count = 0;
        self.has_highlight = false;
        self.last_read_index = None;
    }

    /// Clears unread/highlight badges when entering a buffer while keeping `last_read_index`
    /// visible so the `──── unread ────` divider renders until the user leaves or interacts.
    pub fn clear_unread_badges(&mut self) {
        self.unread_count = 0;
        self.has_highlight = false;
    }

    fn record_recent_nick(&mut self, nick: &str) {
        self.recent_nicks.retain(|n| !n.eq_ignore_ascii_case(nick));
        self.recent_nicks.push_front(nick.to_string());
        if self.recent_nicks.len() > 64 {
            self.recent_nicks.pop_back();
        }
    }
}

fn best_prefix_rank(prefixes: &[char]) -> u8 {
    prefixes
        .iter()
        .map(|c| match c {
            '~' => 0,
            '&' => 1,
            '@' => 2,
            '%' => 3,
            '+' => 4,
            _ => 5,
        })
        .min()
        .unwrap_or(6)
}

/// Summary of an IRC network displayed in the buffer tree and status bar.
#[derive(Debug, Clone)]
pub struct NetworkView {
    pub name: String,
    pub phase: ConnectionPhaseDto,
    pub nick: String,
    pub server: String,
    pub port: u16,
    pub tls: bool,
    pub away: bool,
    pub collapsed: bool,
}

/// Active Tab-completion cycle state so repeated `Tab` presses cycle through all matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabCompletionState {
    pub prefix_start: usize,
    pub candidates: Vec<String>,
    pub index: usize,
    pub suffix_after: String,
    pub last_completed_text: String,
    pub last_completed_cursor: usize,
}

/// Editable input bar state with history navigation and Tab-completion cycling.
#[derive(Debug, Clone, Default)]
pub struct InputState {
    pub text: String,
    /// Cursor byte offset into `text` (always on a UTF-8 char boundary).
    pub cursor: usize,
    pub history: Vec<String>,
    pub history_pos: Option<usize>,
    pub draft_before_history: String,
    pub tab_completion: Option<TabCompletionState>,
}

impl InputState {
    pub fn insert_char(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.history_pos = None;
        self.tab_completion = None;
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.prev_char_boundary(self.cursor);
        self.text.drain(prev..self.cursor);
        self.cursor = prev;
        self.history_pos = None;
        self.tab_completion = None;
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        let next = self.next_char_boundary(self.cursor);
        self.text.drain(self.cursor..next);
        self.history_pos = None;
        self.tab_completion = None;
    }

    pub fn move_left(&mut self) {
        if self.cursor > 0 {
            self.cursor = self.prev_char_boundary(self.cursor);
        }
        self.tab_completion = None;
    }

    pub fn move_right(&mut self) {
        if self.cursor < self.text.len() {
            self.cursor = self.next_char_boundary(self.cursor);
        }
        self.tab_completion = None;
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
        self.tab_completion = None;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.text.len();
        self.tab_completion = None;
    }

    pub fn kill_to_end(&mut self) {
        self.text.truncate(self.cursor);
        self.tab_completion = None;
    }

    pub fn delete_word_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let before = &self.text[..self.cursor];
        let trimmed_len = before.trim_end().len();
        let word_start = before[..trimmed_len]
            .rfind(char::is_whitespace)
            .and_then(|i| before[i..].chars().next().map(|c| i + c.len_utf8()))
            .unwrap_or(0);
        self.text.drain(word_start..self.cursor);
        self.cursor = word_start;
        self.tab_completion = None;
    }

    pub fn take_submit(&mut self) -> Option<String> {
        let line = self.text.trim_end_matches(['\r', '\n']).to_string();
        self.text.clear();
        self.cursor = 0;
        self.history_pos = None;
        self.tab_completion = None;
        if line.is_empty() {
            return None;
        }
        if self.history.last() != Some(&line) {
            self.history.push(line.clone());
            if self.history.len() > MAX_INPUT_HISTORY {
                self.history.remove(0);
            }
        }
        Some(line)
    }

    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_pos = match self.history_pos {
            None => {
                self.draft_before_history = self.text.clone();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_pos = Some(next_pos);
        self.text = self.history[next_pos].clone();
        self.cursor = self.text.len();
        self.tab_completion = None;
    }

    pub fn history_next(&mut self) {
        let Some(pos) = self.history_pos else {
            return;
        };
        if pos + 1 >= self.history.len() {
            self.history_pos = None;
            self.text = std::mem::take(&mut self.draft_before_history);
        } else {
            let next_pos = pos + 1;
            self.history_pos = Some(next_pos);
            self.text = self.history[next_pos].clone();
        }
        self.cursor = self.text.len();
        self.tab_completion = None;
    }

    fn prev_char_boundary(&self, idx: usize) -> usize {
        let mut i = idx.saturating_sub(1);
        while i > 0 && !self.text.is_char_boundary(i) {
            i -= 1;
        }
        i
    }

    fn next_char_boundary(&self, idx: usize) -> usize {
        let mut i = (idx + 1).min(self.text.len());
        while i < self.text.len() && !self.text.is_char_boundary(i) {
            i += 1;
        }
        i
    }
}

/// Last rendered pane rectangles `(x, y, width, height)` for mouse hit-testing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PaneAreas {
    pub buffer_tree: Option<(u16, u16, u16, u16)>,
    pub chat: Option<(u16, u16, u16, u16)>,
    pub nicklist: Option<(u16, u16, u16, u16)>,
}

/// Screen bounding box of a rendered sender nick in the chat pane (for double-click DM).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatNickHit {
    pub row: u16,
    pub col_start: u16,
    pub col_end: u16,
    pub nick: String,
}

/// Network scope for the interactive `/search` modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchScope {
    /// Search across all networks' history.
    Global,
    /// Search only within the selected network names.
    Networks(Vec<String>),
}

/// State for the interactive FTS5 `/search` popup modal.
#[derive(Debug, Clone)]
pub struct SearchModalState {
    pub query: String,
    pub last_executed_query: Option<String>,
    pub available_networks: Vec<String>,
    pub scope: SearchScope,
    /// Cursor index in the scope bar (`0` = Global, `1..=N` = specific network).
    pub scope_cursor: usize,
    pub results: Vec<HistoryMessageDto>,
    pub selected: usize,
    pub error: Option<String>,
}

impl SearchModalState {
    #[must_use]
    pub fn new(initial_query: String, available_networks: Vec<String>) -> Self {
        Self {
            query: initial_query,
            last_executed_query: None,
            available_networks,
            scope: SearchScope::Global,
            scope_cursor: 0,
            results: Vec::new(),
            selected: 0,
            error: None,
        }
    }

    /// Cycles the scope bar: `Global -> [net_0] -> [net_1] -> ... -> Global`.
    pub fn cycle_scope(&mut self) {
        let total = 1 + self.available_networks.len();
        self.scope_cursor = (self.scope_cursor + 1) % total;
        if self.scope_cursor == 0 {
            self.scope = SearchScope::Global;
        } else if let Some(net) = self.available_networks.get(self.scope_cursor - 1) {
            self.scope = SearchScope::Networks(vec![net.clone()]);
        }
    }

    /// Toggles inclusion of the currently focused network in multi-network scope mode.
    pub fn toggle_network_at_cursor(&mut self) {
        if self.scope_cursor == 0 {
            self.scope = SearchScope::Global;
            return;
        }
        let Some(net) = self.available_networks.get(self.scope_cursor - 1).cloned() else {
            return;
        };
        match &mut self.scope {
            SearchScope::Global => {
                self.scope = SearchScope::Networks(vec![net]);
            }
            SearchScope::Networks(list) => {
                if let Some(pos) = list.iter().position(|n| n == &net) {
                    list.remove(pos);
                    if list.is_empty() {
                        self.scope = SearchScope::Global;
                        self.scope_cursor = 0;
                    }
                } else {
                    list.push(net);
                }
            }
        }
    }
}

/// Temporary visual highlight on a message jumped to from `/search`.
#[derive(Debug, Clone)]
pub struct HighlightedMessage {
    pub buffer_id: BufferId,
    pub msg_id: Option<i64>,
    pub ts_ms: i64,
    pub body: String,
    pub expires_at: Instant,
}

impl HighlightedMessage {
    #[must_use]
    pub fn matches(&self, buffer_id: &BufferId, msg: &DisplayMessage) -> bool {
        if &self.buffer_id != buffer_id {
            return false;
        }
        if let (Some(a), Some(b)) = (self.msg_id, msg.id) {
            return a == b;
        }
        (msg.ts_ms - self.ts_ms).abs() <= 2_000 && msg.text == self.body
    }
}

/// Complete, pure, I/O-free state for the `crusty` TUI.
#[derive(Debug, Clone)]
pub struct AppState {
    pub layout: LayoutConfig,
    pub utc_offset: time::UtcOffset,
    pub networks: BTreeMap<String, NetworkView>,
    pub buffers: BTreeMap<BufferId, BufferState>,
    pub active_buffer: Option<BufferId>,
    pub focused_pane: FocusedPane,
    pub pending_close: Option<BufferId>,
    pub search_modal: Option<SearchModalState>,
    pub highlighted_message: Option<HighlightedMessage>,
    pub input: InputState,
    pub status_notice: Option<String>,
    /// Optional auto-clear deadline for transient status notices.
    pub status_notice_expires_at: Option<Instant>,
    /// Last rendered terminal width (used by `visible_panes` to avoid focusing hidden panes).
    pub last_terminal_width: Cell<u16>,
    /// Last rendered pane bounds (used for mouse wheel & click hit-testing).
    pub last_areas: Cell<PaneAreas>,
    /// Last rendered sender nick hitboxes in the chat pane (used for double-click DM).
    pub last_chat_nick_hits: RefCell<Vec<ChatNickHit>>,
    pub last_seq: u64,
    pub should_quit: bool,
    pub should_detach: bool,
}

impl AppState {
    #[must_use]
    pub fn new(layout: LayoutConfig) -> Self {
        Self {
            layout,
            utc_offset: time::UtcOffset::UTC,
            networks: BTreeMap::new(),
            buffers: BTreeMap::new(),
            active_buffer: None,
            focused_pane: FocusedPane::Chat,
            pending_close: None,
            search_modal: None,
            highlighted_message: None,
            input: InputState::default(),
            status_notice: None,
            status_notice_expires_at: None,
            last_terminal_width: Cell::new(120),
            last_areas: Cell::new(PaneAreas::default()),
            last_chat_nick_hits: RefCell::new(Vec::new()),
            last_seq: 0,
            should_quit: false,
            should_detach: false,
        }
    }

    /// Returns the ordered list of visible buffer tree rows matching `ui::render_buffer_tree`.
    #[must_use]
    pub fn visible_buffer_tree_ids(&self) -> Vec<BufferId> {
        let mut out = Vec::new();
        for (net_name, net) in &self.networks {
            out.push(BufferId::server(net_name));
            if !net.collapsed {
                for id in self.buffers.keys() {
                    if &id.network == net_name && !id.is_server() {
                        out.push(id.clone());
                    }
                }
            }
        }
        out
    }

    /// Ensures a network and its server status buffer exist.
    pub fn ensure_network(&mut self, name: &str) -> &mut NetworkView {
        let server_id = BufferId::server(name);
        self.buffers.entry(server_id.clone()).or_insert_with(|| {
            BufferState::new(server_id.clone(), name.to_string(), BufferKind::Server)
        });
        if self.active_buffer.is_none() {
            self.active_buffer = Some(server_id);
        }
        self.networks
            .entry(name.to_string())
            .or_insert_with(|| NetworkView {
                name: name.to_string(),
                phase: ConnectionPhaseDto::Disconnected,
                nick: String::new(),
                server: String::new(),
                port: 6697,
                tls: true,
                away: false,
                collapsed: false,
            })
    }

    /// Ensures a channel or query buffer exists and returns a mutable reference.
    pub fn ensure_buffer(&mut self, network: &str, target: &str) -> &mut BufferState {
        self.ensure_network(network);
        let id = BufferId::new(network, target);
        let kind = if target.starts_with('#') || target.starts_with('&') {
            BufferKind::Channel
        } else {
            BufferKind::Query
        };
        let buf = self
            .buffers
            .entry(id.clone())
            .or_insert_with(|| BufferState::new(id.clone(), target.to_string(), kind));
        if self.active_buffer.is_none() {
            self.active_buffer = Some(id);
        }
        buf
    }

    /// Applies an initial `network.list` RPC snapshot.
    pub fn apply_network_list(&mut self, list: NetworkListResult) {
        for net in list.networks {
            {
                let view = self.ensure_network(&net.name);
                view.phase = net.phase;
                view.nick = net.nick;
                view.server = net.server;
                view.port = net.port;
                view.tls = net.tls;
            }
            for ch in net.channels {
                self.ensure_buffer(&net.name, &ch);
            }
        }
    }

    /// Applies an initial `channel.list` RPC snapshot.
    pub fn apply_channel_list(&mut self, list: ChannelListResult) {
        for ch in list.channels {
            let buf = self.ensure_buffer(&ch.network, &ch.name);
            buf.topic = ch.topic;
            buf.modes = ch.modes;
        }
    }

    /// Applies a `channel.names` RPC snapshot.
    pub fn apply_channel_names(&mut self, names: ChannelNamesResult) {
        let buf = self.ensure_buffer(&names.network, &names.channel);
        buf.members = names.members;
        buf.sort_members();
    }

    /// Applies a live `crusty-ipc` push event to `AppState`.
    pub fn apply_event(&mut self, env: EventEnvelope) {
        self.last_seq = env.seq;
        let ts_ms = parse_rfc3339_ms(&env.ts).unwrap_or(0);

        match env.event {
            IpcEvent::NetworkStateChanged {
                network,
                phase,
                nick,
            } => {
                let prev_phase = {
                    let view = self.ensure_network(&network);
                    let prev = view.phase;
                    view.phase = phase;
                    if !nick.is_empty() {
                        view.nick = nick;
                    }
                    prev
                };
                match phase {
                    ConnectionPhaseDto::Disconnected | ConnectionPhaseDto::Reconnecting => {
                        if let Some(net) = self.networks.get_mut(&network) {
                            net.away = false;
                        }
                        for (id, buf) in &mut self.buffers {
                            if id.network == network {
                                buf.members.clear();
                                buf.selected_nick_index = 0;
                            }
                        }
                        if prev_phase != phase {
                            let notice_text = if phase == ConnectionPhaseDto::Reconnecting {
                                format!("Connection lost on {network}; reconnecting...")
                            } else {
                                format!("Disconnected from {network}")
                            };
                            if phase == ConnectionPhaseDto::Reconnecting {
                                self.set_persistent_notice(notice_text.clone());
                            }
                            let server_id = BufferId::server(&network);
                            let active_on_net = self
                                .active_buffer
                                .as_ref()
                                .filter(|id| id.network == network && !id.is_server())
                                .cloned();
                            for target_id in std::iter::once(server_id).chain(active_on_net) {
                                let is_active = self.active_buffer.as_ref() == Some(&target_id);
                                if let Some(buf) = self.buffers.get_mut(&target_id) {
                                    buf.push_message(
                                        DisplayMessage {
                                            id: None,
                                            msgid: None,
                                            ts_ms,
                                            sender: None,
                                            kind: "system".into(),
                                            text: notice_text.clone(),
                                            is_highlight: false,
                                            is_echo: true,
                                        },
                                        is_active,
                                    );
                                }
                            }
                        }
                    }
                    ConnectionPhaseDto::Registered
                        if prev_phase == ConnectionPhaseDto::Reconnecting =>
                    {
                        if self
                            .status_notice
                            .as_deref()
                            .is_some_and(|n| n.starts_with("Connection lost on "))
                        {
                            self.clear_notice();
                        }
                        let msg_text = format!("Reconnected to {network}");
                        let server_id = BufferId::server(&network);
                        let active_on_net = self
                            .active_buffer
                            .as_ref()
                            .filter(|id| id.network == network && !id.is_server())
                            .cloned();
                        for target_id in std::iter::once(server_id).chain(active_on_net) {
                            let is_active = self.active_buffer.as_ref() == Some(&target_id);
                            if let Some(buf) = self.buffers.get_mut(&target_id) {
                                buf.push_message(
                                    DisplayMessage {
                                        id: None,
                                        msgid: None,
                                        ts_ms,
                                        sender: None,
                                        kind: "system".into(),
                                        text: msg_text.clone(),
                                        is_highlight: false,
                                        is_echo: true,
                                    },
                                    is_active,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            IpcEvent::ChannelJoined {
                network,
                channel,
                nick,
                account,
                is_self,
                ..
            } => {
                let id = BufferId::new(&network, &channel);
                let is_active = self.active_buffer.as_ref() == Some(&id);
                let buf = self.ensure_buffer(&network, &channel);
                if !buf
                    .members
                    .iter()
                    .any(|m| m.nick.eq_ignore_ascii_case(&nick))
                {
                    buf.members.push(ChannelMemberDto {
                        nick: nick.clone(),
                        prefixes: Vec::new(),
                        account,
                        away: None,
                    });
                    buf.sort_members();
                }
                buf.push_message(
                    DisplayMessage {
                        id: None,
                        msgid: None,
                        ts_ms,
                        sender: Some(nick.clone()),
                        kind: "join".into(),
                        text: format!("{nick} joined {channel}"),
                        is_highlight: false,
                        is_echo: is_self,
                    },
                    is_active,
                );
                if is_self {
                    self.active_buffer = Some(id);
                }
            }
            IpcEvent::ChannelParted {
                network,
                channel,
                nick,
                reason,
                is_self,
                ..
            } => {
                let id = BufferId::new(&network, &channel);
                if is_self {
                    // Only remove the buffer on an explicit part while registered; preserve
                    // open buffers if the server emits PART during disconnect/reconnect.
                    let is_registered = self
                        .networks
                        .get(&network)
                        .is_some_and(|n| n.phase == ConnectionPhaseDto::Registered);
                    if is_registered {
                        self.buffers.remove(&id);
                        if self.active_buffer.as_ref() == Some(&id) {
                            self.active_buffer = Some(BufferId::server(&network));
                        }
                    }
                } else if let Some(buf) = self.buffers.get_mut(&id) {
                    buf.members.retain(|m| !m.nick.eq_ignore_ascii_case(&nick));
                    buf.clamp_selected_nick();
                    let is_active = self.active_buffer.as_ref() == Some(&id);
                    let suffix = reason
                        .as_deref()
                        .filter(|r| !r.is_empty())
                        .map(|r| format!(" ({r})"))
                        .unwrap_or_default();
                    buf.push_message(
                        DisplayMessage {
                            id: None,
                            msgid: None,
                            ts_ms,
                            sender: Some(nick.clone()),
                            kind: "part".into(),
                            text: format!("{nick} left {channel}{suffix}"),
                            is_highlight: false,
                            is_echo: false,
                        },
                        is_active,
                    );
                }
            }
            IpcEvent::ChannelKicked {
                network,
                channel,
                nick,
                by,
                reason,
                is_self,
                ..
            } => {
                let id = BufferId::new(&network, &channel);
                let is_active = self.active_buffer.as_ref() == Some(&id);
                if let Some(buf) = self.buffers.get_mut(&id) {
                    buf.members.retain(|m| !m.nick.eq_ignore_ascii_case(&nick));
                    buf.clamp_selected_nick();
                    buf.push_message(
                        DisplayMessage {
                            id: None,
                            msgid: None,
                            ts_ms,
                            sender: by.clone(),
                            kind: "kick".into(),
                            text: format!(
                                "{nick} was kicked by {} ({})",
                                by.as_deref().unwrap_or("server"),
                                reason.as_deref().unwrap_or("")
                            ),
                            is_highlight: is_self,
                            is_echo: false,
                        },
                        is_active,
                    );
                }
            }
            IpcEvent::ChannelTopic {
                network,
                channel,
                topic,
                set_by,
            } => {
                let id = BufferId::new(&network, &channel);
                let is_active = self.active_buffer.as_ref() == Some(&id);
                let buf = self.ensure_buffer(&network, &channel);
                buf.topic = topic.clone();
                buf.push_message(
                    DisplayMessage {
                        id: None,
                        msgid: None,
                        ts_ms,
                        sender: set_by,
                        kind: "topic".into(),
                        text: format!("Topic: {}", topic.as_deref().unwrap_or("(cleared)")),
                        is_highlight: false,
                        is_echo: false,
                    },
                    is_active,
                );
            }
            IpcEvent::ChannelMode {
                network,
                channel,
                modes,
            } => {
                let id = BufferId::new(&network, &channel);
                let is_active = self.active_buffer.as_ref() == Some(&id);
                let buf = self.ensure_buffer(&network, &channel);
                apply_channel_mode_flags(&mut buf.modes, &modes);
                if !modes.is_empty() {
                    buf.push_message(
                        DisplayMessage {
                            id: None,
                            msgid: None,
                            ts_ms,
                            sender: None,
                            kind: "system".into(),
                            text: format!("Mode {channel}: {}", modes.join(" ")),
                            is_highlight: false,
                            is_echo: false,
                        },
                        is_active,
                    );
                }
            }
            IpcEvent::ChannelNamesUpdated {
                network,
                channel,
                members,
            } => {
                let buf = self.ensure_buffer(&network, &channel);
                buf.members = members;
                buf.sort_members();
            }
            IpcEvent::MessageReceived {
                network,
                target,
                sender,
                kind,
                text,
                msgid,
                server_time,
                is_highlight,
                is_echo,
                ..
            } => {
                let msg_ts = server_time
                    .as_deref()
                    .and_then(parse_rfc3339_ms)
                    .unwrap_or(ts_ms);
                let id = BufferId::new(&network, &target);
                let is_active = self.active_buffer.as_ref() == Some(&id);
                let buf = self.ensure_buffer(&network, &target);
                buf.push_message(
                    DisplayMessage {
                        id: None,
                        msgid,
                        ts_ms: msg_ts,
                        sender,
                        kind,
                        text,
                        is_highlight,
                        is_echo,
                    },
                    is_active,
                );
            }
            IpcEvent::UserNick {
                network,
                old_nick,
                new_nick,
                is_self,
            } => {
                if is_self {
                    if let Some(net) = self.networks.get_mut(&network) {
                        net.nick = new_nick.clone();
                    }
                    let target_id = self
                        .active_buffer
                        .as_ref()
                        .filter(|id| id.network == network)
                        .cloned()
                        .unwrap_or_else(|| BufferId::server(&network));
                    let is_active = self.active_buffer.as_ref() == Some(&target_id);
                    if let Some(buf) = self.buffers.get_mut(&target_id) {
                        buf.push_message(
                            DisplayMessage {
                                id: None,
                                msgid: None,
                                ts_ms,
                                sender: None,
                                kind: "system".into(),
                                text: format!("You are now known as {new_nick}"),
                                is_highlight: false,
                                is_echo: true,
                            },
                            is_active,
                        );
                    }
                }
                for (id, buf) in &mut self.buffers {
                    if id.network == network {
                        let mut changed = false;
                        for m in &mut buf.members {
                            if m.nick.eq_ignore_ascii_case(&old_nick) {
                                m.nick = new_nick.clone();
                                changed = true;
                            }
                        }
                        if changed {
                            buf.sort_members();
                        }
                    }
                }
            }
            IpcEvent::UserQuit {
                network,
                nick,
                reason,
            } => {
                let suffix = reason
                    .as_deref()
                    .filter(|r| !r.is_empty())
                    .map(|r| format!(" ({r})"))
                    .unwrap_or_default();
                let active = self.active_buffer.clone();
                for (id, buf) in &mut self.buffers {
                    if id.network == network {
                        let before = buf.members.len();
                        buf.members.retain(|m| !m.nick.eq_ignore_ascii_case(&nick));
                        if buf.members.len() < before {
                            buf.clamp_selected_nick();
                            let is_active = active.as_ref() == Some(id);
                            buf.push_message(
                                DisplayMessage {
                                    id: None,
                                    msgid: None,
                                    ts_ms,
                                    sender: Some(nick.clone()),
                                    kind: "quit".into(),
                                    text: format!("{nick} quit{suffix}"),
                                    is_highlight: false,
                                    is_echo: false,
                                },
                                is_active,
                            );
                        }
                    }
                }
            }
            IpcEvent::UserAway {
                network,
                nick,
                message,
            } => {
                for (id, buf) in &mut self.buffers {
                    if id.network == network {
                        for m in &mut buf.members {
                            if m.nick.eq_ignore_ascii_case(&nick) {
                                m.away = message.clone();
                            }
                        }
                    }
                }
            }
            IpcEvent::UserAccount {
                network,
                nick,
                account,
            } => {
                for (id, buf) in &mut self.buffers {
                    if id.network == network {
                        for m in &mut buf.members {
                            if m.nick.eq_ignore_ascii_case(&nick) {
                                m.account = account.clone();
                            }
                        }
                    }
                }
            }
            IpcEvent::ReadMarkerUpdated {
                network, target, ..
            } => {
                let id = BufferId::new(&network, &target);
                if let Some(buf) = self.buffers.get_mut(&id) {
                    buf.mark_read();
                }
            }
            IpcEvent::ServerReply {
                network,
                target,
                code,
                text,
            } => {
                self.ensure_network(&network);
                if code == "306" {
                    if let Some(net) = self.networks.get_mut(&network) {
                        net.away = true;
                    }
                } else if code == "305" {
                    if let Some(net) = self.networks.get_mut(&network) {
                        net.away = false;
                    }
                }
                let target_id = match target.as_deref() {
                    Some(BufferId::SERVER_TARGET) => BufferId::server(&network),
                    Some(ch) => {
                        let candidate = BufferId::new(&network, ch);
                        if self.buffers.contains_key(&candidate) {
                            candidate
                        } else {
                            self.active_buffer
                                .as_ref()
                                .filter(|id| id.network == network)
                                .cloned()
                                .unwrap_or_else(|| BufferId::server(&network))
                        }
                    }
                    None => self
                        .active_buffer
                        .as_ref()
                        .filter(|id| id.network == network)
                        .cloned()
                        .unwrap_or_else(|| BufferId::server(&network)),
                };
                let is_active = self.active_buffer.as_ref() == Some(&target_id);
                if let Some(buf) = self.buffers.get_mut(&target_id) {
                    buf.push_message(
                        DisplayMessage {
                            id: None,
                            msgid: None,
                            ts_ms,
                            sender: None,
                            kind: "system".into(),
                            text,
                            is_highlight: false,
                            is_echo: true,
                        },
                        is_active,
                    );
                }
            }
            IpcEvent::StreamLagged { dropped_count } => {
                self.status_notice = Some(format!(
                    "Event stream lagged ({dropped_count} events dropped); resyncing..."
                ));
            }
        }
    }

    /// Returns the ordered list of visible buffer IDs (server buffer followed by channels/queries per network).
    #[must_use]
    pub fn ordered_buffers(&self) -> Vec<BufferId> {
        let mut out = Vec::new();
        for (net_name, net) in &self.networks {
            let server_id = BufferId::server(net_name);
            if self.buffers.contains_key(&server_id) {
                out.push(server_id);
            }
            if !net.collapsed {
                for id in self.buffers.keys() {
                    if &id.network == net_name && !id.is_server() {
                        out.push(id.clone());
                    }
                }
            }
        }
        out
    }

    #[must_use]
    pub fn current_buffer(&self) -> Option<&BufferState> {
        self.active_buffer
            .as_ref()
            .and_then(|id| self.buffers.get(id))
    }

    pub fn current_buffer_mut(&mut self) -> Option<&mut BufferState> {
        let id = self.active_buffer.clone()?;
        self.buffers.get_mut(&id)
    }

    pub fn next_buffer(&mut self) {
        let list = self.ordered_buffers();
        if list.is_empty() {
            return;
        }
        let idx = self
            .active_buffer
            .as_ref()
            .and_then(|cur| list.iter().position(|id| id == cur))
            .map(|i| (i + 1) % list.len())
            .unwrap_or(0);
        self.select_buffer(list[idx].clone());
    }

    pub fn prev_buffer(&mut self) {
        let list = self.ordered_buffers();
        if list.is_empty() {
            return;
        }
        let idx = self
            .active_buffer
            .as_ref()
            .and_then(|cur| list.iter().position(|id| id == cur))
            .map(|i| if i == 0 { list.len() - 1 } else { i - 1 })
            .unwrap_or(0);
        self.select_buffer(list[idx].clone());
    }

    pub fn select_buffer(&mut self, id: BufferId) {
        if let Some(prev_id) = self.active_buffer.clone() {
            if prev_id != id {
                if let Some(prev_buf) = self.buffers.get_mut(&prev_id) {
                    prev_buf.mark_read();
                }
            }
        }
        self.active_buffer = Some(id.clone());
        if let Some(buf) = self.buffers.get_mut(&id) {
            buf.clear_unread_badges();
        }
        if self.status_notice_expires_at.is_some() {
            self.clear_notice();
        }
        self.normalize_focus();
    }

    /// Jumps to the next buffer with highlights (highest priority) or unread messages.
    pub fn next_unread_buffer(&mut self) -> bool {
        let list = self.ordered_buffers();
        if list.is_empty() {
            return false;
        }
        let start = self
            .active_buffer
            .as_ref()
            .and_then(|cur| list.iter().position(|id| id == cur))
            .map(|i| (i + 1) % list.len())
            .unwrap_or(0);

        let mut rotated = (0..list.len()).map(|offset| &list[(start + offset) % list.len()]);
        if let Some(target) = rotated
            .clone()
            .find(|id| self.buffers.get(*id).is_some_and(|b| b.has_highlight))
            .or_else(|| {
                rotated.find(|id| self.buffers.get(*id).is_some_and(|b| b.unread_count > 0))
            })
            .cloned()
        {
            self.select_buffer(target);
            return true;
        }
        false
    }

    /// Toggles collapsed state for the active buffer's network in the buffer tree.
    pub fn toggle_collapse_active_network(&mut self) {
        let Some(net_name) = self.active_buffer.as_ref().map(|id| id.network.clone()) else {
            return;
        };
        if let Some(net) = self.networks.get_mut(&net_name) {
            net.collapsed = !net.collapsed;
            if net.collapsed {
                self.select_buffer(BufferId::server(&net_name));
            }
        }
    }

    /// Sets a transient status bar notice that auto-clears after `ttl`.
    pub fn set_transient_notice(&mut self, notice: impl Into<String>, ttl: Duration) {
        self.status_notice = Some(notice.into());
        self.status_notice_expires_at = Some(Instant::now() + ttl);
    }

    /// Sets a persistent status bar notice (cleared explicitly).
    pub fn set_persistent_notice(&mut self, notice: impl Into<String>) {
        self.status_notice = Some(notice.into());
        self.status_notice_expires_at = None;
    }

    /// Clears the current status bar notice and any pending expiration timer.
    pub fn clear_notice(&mut self) {
        self.status_notice = None;
        self.status_notice_expires_at = None;
    }

    /// Clears the status bar notice if its expiration deadline has passed.
    pub fn clear_expired_notice(&mut self, now: Instant) -> bool {
        if let Some(deadline) = self.status_notice_expires_at {
            if now >= deadline {
                self.clear_notice();
                return true;
            }
        }
        false
    }

    /// Clears the temporary search-jump highlight if its expiration deadline has passed.
    pub fn clear_expired_highlight(&mut self, now: Instant) -> bool {
        if self
            .highlighted_message
            .as_ref()
            .is_some_and(|h| now >= h.expires_at)
        {
            self.highlighted_message = None;
            return true;
        }
        false
    }

    /// Returns the ordered list of currently navigable panes (`BufferTree`, `Chat`, `Nicklist`).
    #[must_use]
    pub fn visible_panes(&self) -> Vec<FocusedPane> {
        let term_w = self.last_terminal_width.get();
        let mut panes = Vec::with_capacity(3);
        if self.layout.show_buffer_tree && term_w >= 40 {
            panes.push(FocusedPane::BufferTree);
        }
        panes.push(FocusedPane::Chat);
        if self.layout.show_nicklist
            && term_w >= self.layout.nicklist_min_width
            && self
                .current_buffer()
                .is_some_and(|b| b.kind == BufferKind::Channel)
        {
            panes.push(FocusedPane::Nicklist);
        }
        panes
    }

    /// Moves focus one pane to the left (`Alt+Left`).
    pub fn focus_left(&mut self) {
        let panes = self.visible_panes();
        let idx = panes
            .iter()
            .position(|&p| p == self.focused_pane)
            .unwrap_or_else(|| {
                panes
                    .iter()
                    .position(|&p| p == FocusedPane::Chat)
                    .unwrap_or(0)
            });
        if idx > 0 {
            self.focused_pane = panes[idx - 1];
        }
    }

    /// Moves focus one pane to the right (`Alt+Right`).
    pub fn focus_right(&mut self) {
        let panes = self.visible_panes();
        let idx = panes
            .iter()
            .position(|&p| p == self.focused_pane)
            .unwrap_or_else(|| {
                panes
                    .iter()
                    .position(|&p| p == FocusedPane::Chat)
                    .unwrap_or(0)
            });
        if idx + 1 < panes.len() {
            self.focused_pane = panes[idx + 1];
            if self.focused_pane == FocusedPane::Nicklist {
                if let Some(buf) = self.current_buffer_mut() {
                    buf.clamp_selected_nick();
                }
            }
        }
    }

    /// Ensures `focused_pane` refers to a currently visible pane (falls back to `Chat`).
    pub fn normalize_focus(&mut self) {
        if !self.visible_panes().contains(&self.focused_pane) {
            self.focused_pane = FocusedPane::Chat;
        }
    }

    /// Moves nicklist selection up by one row in the active channel buffer.
    pub fn nicklist_up(&mut self) {
        if let Some(buf) = self.current_buffer_mut() {
            buf.clamp_selected_nick();
            buf.selected_nick_index = buf.selected_nick_index.saturating_sub(1);
        }
    }

    /// Moves nicklist selection down by one row in the active channel buffer.
    pub fn nicklist_down(&mut self) {
        if let Some(buf) = self.current_buffer_mut() {
            if !buf.members.is_empty() && buf.selected_nick_index + 1 < buf.members.len() {
                buf.selected_nick_index += 1;
            }
        }
    }

    /// Returns `(network, nick)` for the currently highlighted member in the active channel.
    #[must_use]
    pub fn selected_nick(&self) -> Option<(String, String)> {
        let buf = self.current_buffer()?;
        let member = buf.members.get(buf.selected_nick_index)?;
        Some((buf.id.network.clone(), member.nick.clone()))
    }

    pub fn push_local_system_message(&mut self, text: impl Into<String>) {
        let now_ms = (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
        let msg = DisplayMessage {
            id: None,
            msgid: None,
            ts_ms: now_ms,
            sender: None,
            kind: "system".into(),
            text: text.into(),
            is_highlight: false,
            is_echo: true,
        };
        if let Some(buf) = self.current_buffer_mut() {
            buf.push_message(msg, true);
        } else {
            self.set_persistent_notice(msg.text);
        }
    }

    /// Total unread count across all buffers.
    #[must_use]
    pub fn total_unread(&self) -> usize {
        self.buffers.values().map(|b| b.unread_count).sum()
    }
}

fn apply_channel_mode_flags(current: &mut String, modes: &[String]) {
    let Some(spec) = modes.first() else {
        return;
    };
    let mut flags: std::collections::BTreeSet<char> = current
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .collect();
    let mut adding = true;
    for ch in spec.chars() {
        match ch {
            '+' => adding = true,
            '-' => adding = false,
            // Ignore member-prefix modes (q/a/o/h/v) and list/parameter modes (b/e/I/k/l)
            // so nicks and masks never pollute the status bar channel mode flags.
            'q' | 'a' | 'o' | 'h' | 'v' | 'b' | 'e' | 'I' | 'k' | 'l' => {}
            m if m.is_ascii_alphabetic() => {
                if adding {
                    flags.insert(m);
                } else {
                    flags.remove(&m);
                }
            }
            _ => {}
        }
    }
    if flags.is_empty() {
        current.clear();
    } else {
        let mut s = String::with_capacity(flags.len() + 1);
        s.push('+');
        for f in flags {
            s.push(f);
        }
        *current = s;
    }
}

fn format_history_row(channel_display: &str, row: &HistoryMessageDto) -> String {
    match row.kind.as_str() {
        "topic" => {
            if row.body.starts_with("Topic: ") {
                row.body.clone()
            } else if row.body.is_empty() {
                "Topic: (cleared)".into()
            } else {
                format!("Topic: {}", row.body)
            }
        }
        "part" => {
            if row.body.contains(" left ") {
                row.body.clone()
            } else {
                let nick = row.sender_nick.as_deref().unwrap_or("someone");
                let suffix = if row.body.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", row.body)
                };
                format!("{nick} left {channel_display}{suffix}")
            }
        }
        "kick" => {
            if row.body.contains(" was kicked by ") {
                row.body.clone()
            } else if let Some((kicked, reason)) = row.body.split_once(": ") {
                format!(
                    "{kicked} was kicked by {} ({reason})",
                    row.sender_nick.as_deref().unwrap_or("server")
                )
            } else {
                row.body.clone()
            }
        }
        _ => row.body.clone(),
    }
}

fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let dt = time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()?;
    Some((dt.unix_timestamp_nanos() / 1_000_000) as i64)
}
