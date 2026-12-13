use std::io::Write;

use crossterm::cursor::{MoveTo, RestorePosition, SavePosition};
use crossterm::queue;
use crossterm::style::{
    Attribute, Color as CtColor, Print, ResetColor, SetAttribute, SetBackgroundColor,
    SetForegroundColor,
};
use crusty_ipc::ConnectionPhaseDto;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::format::{find_url_ranges, parse_irc_text, style_urls};
use crate::state::{
    AppState, BufferId, BufferKind, BufferState, ChatNickHit, DisplayMessage, FocusedPane,
    HighlightedMessage, PaneAreas, SearchModalState, SearchScope,
};
use crate::theme::Theme;

/// A rendered chat URL segment ready for post-flush OSC-8 hyperlink overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedUrl {
    pub x: u16,
    pub y: u16,
    pub url: String,
    pub style: Style,
}

/// Pure Ratatui renderer (`fn draw(frame, &AppState, &Theme)`) per `docs/tui.md`.
pub fn draw(frame: &mut Frame<'_>, state: &AppState, theme: &Theme) {
    let _ = draw_with_osc8(frame, state, theme, false);
}

/// Renders the 3-pane TUI while keeping every `ratatui::buffer::Cell` symbol pure text
/// (so `Buffer::diff` width calculations are never corrupted by escape sequences).
///
/// When `enable_osc8` is `true` and no modal is open, returns the visible chat URLs so
/// the caller can emit OSC-8 hyperlinks via [`write_osc8_overlay`] after `terminal.draw`.
pub fn draw_with_osc8(
    frame: &mut Frame<'_>,
    state: &AppState,
    theme: &Theme,
    enable_osc8: bool,
) -> Vec<RenderedUrl> {
    let area = frame.area();
    if area.height < 4 || area.width < 10 {
        return Vec::new();
    }
    state.last_terminal_width.set(area.width);
    if theme.bg != ratatui::style::Color::Reset {
        frame.render_widget(Block::default().style(Style::default().bg(theme.bg)), area);
    }

    // Vertical split: main 3-pane area | 1-row status bar | 3-row input box
    let v_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(3),
        ])
        .split(area);

    let main_area = v_chunks[0];
    let status_area = v_chunks[1];
    let input_area = v_chunks[2];

    let show_tree = state.layout.show_buffer_tree && area.width >= 40;
    let show_nicks = state.layout.show_nicklist
        && area.width >= state.layout.nicklist_min_width
        && state
            .current_buffer()
            .is_some_and(|b| b.kind == BufferKind::Channel);

    let mut h_constraints = Vec::with_capacity(3);
    if show_tree {
        h_constraints.push(Constraint::Length(state.layout.buffer_tree_width));
    }
    h_constraints.push(Constraint::Min(20));
    if show_nicks {
        h_constraints.push(Constraint::Length(state.layout.nicklist_width));
    }

    let h_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(h_constraints)
        .split(main_area);

    let mut areas = PaneAreas::default();
    let mut idx = 0;
    if show_tree {
        let tree_area = h_chunks[idx];
        areas.buffer_tree = Some((tree_area.x, tree_area.y, tree_area.width, tree_area.height));
        render_buffer_tree(frame, tree_area, state, theme);
        idx += 1;
    }
    let chat_area = h_chunks[idx];
    areas.chat = Some((chat_area.x, chat_area.y, chat_area.width, chat_area.height));
    idx += 1;
    let msg_inner = render_chat_pane(frame, chat_area, state, theme);

    if show_nicks {
        let nick_area = h_chunks[idx];
        areas.nicklist = Some((nick_area.x, nick_area.y, nick_area.width, nick_area.height));
        render_nicklist(frame, nick_area, state, theme);
    }
    state.last_areas.set(areas);

    render_status_bar(frame, status_area, state, theme);
    render_input_bar(frame, input_area, state, theme);

    let urls = if enable_osc8 && state.search_modal.is_none() {
        msg_inner
            .map(|inner| collect_rendered_urls(frame.buffer_mut(), inner))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    if let Some(ref modal) = state.search_modal {
        render_search_modal(
            frame,
            area,
            modal,
            state.utc_offset,
            &state.layout.timestamp_format,
            theme,
        );
    }

    urls
}

fn render_search_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    modal: &SearchModalState,
    utc_offset: time::UtcOffset,
    ts_format: &str,
    theme: &Theme,
) {
    let popup_w = ((u32::from(area.width) * 84) / 100)
        .max(44)
        .min(u32::from(area.width.saturating_sub(2))) as u16;
    let popup_h = ((u32::from(area.height) * 76) / 100)
        .max(10)
        .min(u32::from(area.height.saturating_sub(2))) as u16;
    let popup = Rect {
        x: area.x + area.width.saturating_sub(popup_w) / 2,
        y: area.y + area.height.saturating_sub(popup_h) / 2,
        width: popup_w,
        height: popup_h,
    };

    frame.render_widget(Clear, popup);

    let title = if modal.last_executed_query.is_some() {
        format!(" History Search ({} matches) ", modal.results.len())
    } else {
        " History Search ".to_string()
    };
    let outer_block = Block::default()
        .title(title)
        .title_bottom(" Type query · Enter search/jump · Tab scope · ↑/↓ select · Esc close ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border_focused))
        .style(Style::default().bg(theme.bg).fg(theme.fg));
    let inner = outer_block.inner(popup);
    frame.render_widget(outer_block, popup);

    if inner.height < 4 || inner.width < 10 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

    // 1. Query input line
    let query_line = Line::from(vec![
        Span::styled(
            "Query: ",
            Style::default()
                .fg(theme.border_focused)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(modal.query.clone(), Style::default().fg(theme.fg)),
        Span::styled(
            "█",
            Style::default()
                .fg(theme.border_focused)
                .add_modifier(Modifier::SLOW_BLINK),
        ),
    ]);
    frame.render_widget(Paragraph::new(query_line), chunks[0]);

    // 2. Scope selector line: [All Networks]  [net1]  [net2] ...
    let mut scope_spans = vec![Span::styled(
        "Scope: ",
        Style::default()
            .fg(theme.system_fg)
            .add_modifier(Modifier::BOLD),
    )];
    let is_global = matches!(modal.scope, SearchScope::Global);
    let global_style = if is_global {
        Style::default()
            .bg(theme.active_buffer_bg)
            .fg(theme.active_buffer_fg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.system_fg)
    };
    scope_spans.push(Span::styled(" All Networks ", global_style));

    for net in &modal.available_networks {
        scope_spans.push(Span::raw(" "));
        let selected_net = match &modal.scope {
            SearchScope::Global => false,
            SearchScope::Networks(list) => list.iter().any(|n| n == net),
        };
        let net_style = if selected_net {
            Style::default()
                .bg(theme.active_buffer_bg)
                .fg(theme.active_buffer_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.system_fg)
        };
        scope_spans.push(Span::styled(format!(" {net} "), net_style));
    }
    frame.render_widget(Paragraph::new(Line::from(scope_spans)), chunks[1]);

    // 3. Divider
    let sep = "─".repeat(usize::from(chunks[2].width));
    frame.render_widget(
        Paragraph::new(Span::styled(sep, Style::default().fg(theme.border))),
        chunks[2],
    );

    // 4. Results area
    if let Some(ref err) = modal.error {
        let p = Paragraph::new(format!("Search error: {err}"))
            .style(Style::default().fg(theme.highlight));
        frame.render_widget(p, chunks[3]);
        return;
    }

    if modal.last_executed_query.is_none() {
        let p = Paragraph::new(
            "Type a search query and press Enter. Press Tab to switch between All Networks and specific networks.",
        )
        .style(Style::default().fg(theme.system_fg))
        .wrap(Wrap { trim: true });
        frame.render_widget(p, chunks[3]);
        return;
    }

    if modal.results.is_empty() {
        let p = Paragraph::new("No matches found.").style(Style::default().fg(theme.system_fg));
        frame.render_widget(p, chunks[3]);
        return;
    }

    let items: Vec<ListItem<'_>> = modal
        .results
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let ts = format_ts_ms(m.ts_ms, ts_format, utc_offset);
            let sender = m.sender_nick.as_deref().unwrap_or("*");
            let text = format!("{ts} [{}/{}] <{sender}> {}", m.network, m.target, m.body);
            let style = if i == modal.selected {
                Style::default()
                    .bg(theme.active_buffer_bg)
                    .fg(theme.active_buffer_fg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.fg)
            };
            ListItem::new(Line::from(Span::styled(text, style)))
        })
        .collect();

    let list = List::new(items);
    let mut list_state = ListState::default();
    list_state.select(Some(
        modal.selected.min(modal.results.len().saturating_sub(1)),
    ));
    frame.render_stateful_widget(list, chunks[3], &mut list_state);
}

fn render_buffer_tree(frame: &mut Frame<'_>, area: Rect, state: &AppState, theme: &Theme) {
    let mut items = Vec::new();
    let mut selected_row: Option<usize> = None;

    for (net_name, net) in &state.networks {
        let arrow = if net.collapsed { "▸" } else { "▾" };
        let server_id = BufferId::server(net_name);
        let is_active = state.active_buffer.as_ref() == Some(&server_id);
        if is_active {
            selected_row = Some(items.len());
        }
        let style = if is_active {
            Style::default()
                .bg(theme.active_buffer_bg)
                .fg(theme.active_buffer_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.fg).add_modifier(Modifier::BOLD)
        };
        items.push(ListItem::new(Line::from(Span::styled(
            format!("{arrow} {net_name}"),
            style,
        ))));

        if !net.collapsed {
            for (id, buf) in &state.buffers {
                if &id.network != net_name || id.is_server() {
                    continue;
                }
                let is_cur = state.active_buffer.as_ref() == Some(id);
                if is_cur {
                    selected_row = Some(items.len());
                }
                let prefix = match buf.kind {
                    BufferKind::Query => "@",
                    BufferKind::Channel | BufferKind::Server => "",
                };
                let badge = if buf.has_highlight {
                    format!(" [{}]*", buf.unread_count.max(1))
                } else if buf.unread_count > 0 {
                    format!(" [{}]", buf.unread_count)
                } else {
                    String::new()
                };

                let row_style = if is_cur {
                    Style::default()
                        .bg(theme.active_buffer_bg)
                        .fg(theme.active_buffer_fg)
                        .add_modifier(Modifier::BOLD)
                } else if buf.has_highlight {
                    Style::default()
                        .fg(theme.highlight)
                        .add_modifier(Modifier::BOLD)
                } else if buf.unread_count > 0 {
                    Style::default().fg(theme.fg).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.fg)
                };

                items.push(ListItem::new(Line::from(Span::styled(
                    format!("  {prefix}{}{badge}", buf.display_name),
                    row_style,
                ))));
            }
        }
    }

    let border_color = if state.focused_pane == FocusedPane::BufferTree {
        theme.border_focused
    } else {
        theme.border
    };
    let block = Block::default()
        .title(" Buffers ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color));
    let list = List::new(items).block(block);
    let mut list_state = ListState::default();
    list_state.select(selected_row);
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_chat_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    theme: &Theme,
) -> Option<Rect> {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(1)])
        .split(area);

    let topic_area = chunks[0];
    let msg_area = chunks[1];

    let chat_border = if state.focused_pane == FocusedPane::Chat {
        theme.border_focused
    } else {
        theme.border
    };

    let Some(buf) = state.current_buffer() else {
        let empty = Paragraph::new("No active buffer. Waiting for crustyd...")
            .style(Style::default().fg(theme.system_fg))
            .block(
                Block::default()
                    .title(" Crusty ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(chat_border)),
            );
        frame.render_widget(empty, area);
        return None;
    };

    // Topic header
    let topic_style = Style::default().fg(theme.fg);
    let mut topic_spans = vec![Span::styled(buf.display_name.clone(), topic_style)];
    if let Some(t) = buf.topic.as_deref().filter(|t| !t.is_empty()) {
        topic_spans.push(Span::styled(" — ", topic_style));
        topic_spans.extend(style_urls(parse_irc_text(t, topic_style)));
    }
    let topic_widget = Paragraph::new(Line::from(topic_spans))
        .style(topic_style)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(chat_border)),
        );
    frame.render_widget(topic_widget, topic_area);

    // Message viewport
    let inner_height = msg_area.height.saturating_sub(2) as usize;
    let inner_width = msg_area.width.saturating_sub(2) as usize;
    let lines = build_message_lines(
        buf,
        &state.layout.timestamp_format,
        state.utc_offset,
        theme,
        msg_area.width,
        state.highlighted_message.as_ref(),
    );
    let total_lines: usize = lines
        .iter()
        .map(|l| wrapped_line_rows(l, inner_width))
        .sum();
    let max_scroll = total_lines.saturating_sub(inner_height);
    buf.last_max_scroll.set(max_scroll);
    let offset_from_bottom = buf.scroll_offset.min(max_scroll);
    let scroll_top = max_scroll.saturating_sub(offset_from_bottom);

    let messages_widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((scroll_top.min(usize::from(u16::MAX)) as u16, 0))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(chat_border)),
        );
    frame.render_widget(messages_widget, msg_area);
    if msg_area.width > 2 && msg_area.height > 2 {
        let inner = Rect {
            x: msg_area.x + 1,
            y: msg_area.y + 1,
            width: msg_area.width - 2,
            height: msg_area.height - 2,
        };
        collect_chat_nick_hits(
            frame.buffer_mut(),
            inner,
            &mut state.last_chat_nick_hits.borrow_mut(),
        );
        Some(inner)
    } else {
        state.last_chat_nick_hits.borrow_mut().clear();
        None
    }
}

/// Scans rendered chat rows inside `area` for `<nick>`, `* nick `, or `-nick- ` sender
/// tokens so double-clicking a nick in chat opens a private DM buffer.
fn collect_chat_nick_hits(buf: &ratatui::buffer::Buffer, area: Rect, out: &mut Vec<ChatNickHit>) {
    out.clear();
    for y in area.y..area.y.saturating_add(area.height) {
        let mut row_text = String::new();
        let mut byte_to_col: Vec<(usize, u16)> = Vec::new();
        for x in area.x..area.x.saturating_add(area.width) {
            let sym = buf[(x, y)].symbol();
            if sym.is_empty() {
                continue;
            }
            byte_to_col.push((row_text.len(), x));
            row_text.push_str(sym);
        }
        if let Some((start_b, end_b, nick)) = extract_rendered_sender_nick(&row_text) {
            let col_start = byte_to_col
                .iter()
                .find(|&&(b, _)| b >= start_b)
                .map(|&(_, x)| x);
            let col_end = byte_to_col
                .iter()
                .rev()
                .find(|&&(b, _)| b < end_b)
                .map(|&(_, x)| x);
            if let (Some(cs), Some(ce)) = (col_start, col_end) {
                out.push(ChatNickHit {
                    row: y,
                    col_start: cs,
                    col_end: ce,
                    nick,
                });
            }
        }
    }
}

/// Extracts `(byte_start, byte_end, nick)` from a rendered chat line such as:
/// `18:01 <alice> hello`, `18:01 * alice waves`, or `18:01 -alice- notice`.
fn extract_rendered_sender_nick(row: &str) -> Option<(usize, usize, String)> {
    let first_space = row.find(' ')?;
    let rest_start = first_space + 1;
    let rest = row.get(rest_start..)?;

    if let Some(after_lt) = rest.strip_prefix('<') {
        let close = after_lt.find('>')?;
        let nick = &after_lt[..close];
        if !nick.is_empty() && !nick.contains(' ') {
            return Some((rest_start, rest_start + 1 + close + 1, nick.to_string()));
        }
    } else if let Some(after_star) = rest.strip_prefix("* ") {
        let end = after_star.find(' ').unwrap_or(after_star.len());
        let nick = &after_star[..end];
        if !nick.is_empty() && nick != "*" {
            return Some((rest_start + 2, rest_start + 2 + end, nick.to_string()));
        }
    } else if let Some(after_dash) = rest.strip_prefix('-') {
        let close = after_dash.find('-')?;
        let nick = &after_dash[..close];
        if !nick.is_empty() && !nick.contains(' ') && nick != "server" {
            return Some((rest_start, rest_start + 1 + close + 1, nick.to_string()));
        }
    }
    None
}

/// Collects visible `http://` / `https://` URLs from rendered chat cells without mutating
/// the Ratatui `Buffer` (preserving exact cell widths for `Buffer::diff`).
fn collect_rendered_urls(buf: &ratatui::buffer::Buffer, area: Rect) -> Vec<RenderedUrl> {
    let mut out = Vec::new();
    for y in area.y..area.y.saturating_add(area.height) {
        let mut row_text = String::new();
        let mut byte_to_col: Vec<(usize, u16)> = Vec::new();
        for x in area.x..area.x.saturating_add(area.width) {
            let sym = buf[(x, y)].symbol();
            if sym.is_empty() {
                continue;
            }
            byte_to_col.push((row_text.len(), x));
            row_text.push_str(sym);
        }

        for (start, end) in find_url_ranges(&row_text) {
            let url = &row_text[start..end];
            if url.chars().any(char::is_control) {
                continue;
            }
            let Some(start_x) = byte_to_col
                .iter()
                .find(|&&(b, _)| b >= start)
                .map(|&(_, x)| x)
            else {
                continue;
            };
            let style = buf[(start_x, y)].style();
            out.push(RenderedUrl {
                x: start_x,
                y,
                url: url.to_string(),
                style,
            });
        }
    }
    out
}

/// Writes OSC-8 clickable hyperlink overlays directly to the terminal after `terminal.draw`
/// finishes flushing its frame, then restores the cursor position.
pub fn write_osc8_overlay<W: Write>(writer: &mut W, urls: &[RenderedUrl]) -> std::io::Result<()> {
    if urls.is_empty() {
        return Ok(());
    }
    queue!(writer, SavePosition)?;
    for item in urls {
        queue!(writer, MoveTo(item.x, item.y))?;
        if let Some(fg) = item.style.fg.and_then(to_crossterm_color) {
            queue!(writer, SetForegroundColor(fg))?;
        }
        if let Some(bg) = item.style.bg.and_then(to_crossterm_color) {
            queue!(writer, SetBackgroundColor(bg))?;
        }
        if item.style.add_modifier.contains(Modifier::BOLD) {
            queue!(writer, SetAttribute(Attribute::Bold))?;
        }
        if item.style.add_modifier.contains(Modifier::ITALIC) {
            queue!(writer, SetAttribute(Attribute::Italic))?;
        }
        queue!(writer, SetAttribute(Attribute::Underlined))?;
        queue!(
            writer,
            Print(format!(
                "\x1b]8;;{}\x1b\\{}\x1b]8;;\x1b\\",
                item.url, item.url
            ))
        )?;
        queue!(writer, SetAttribute(Attribute::Reset), ResetColor)?;
    }
    queue!(writer, RestorePosition)?;
    writer.flush()
}

fn to_crossterm_color(c: Color) -> Option<CtColor> {
    Some(match c {
        Color::Reset => CtColor::Reset,
        Color::Black => CtColor::Black,
        Color::Red => CtColor::DarkRed,
        Color::Green => CtColor::DarkGreen,
        Color::Yellow => CtColor::DarkYellow,
        Color::Blue => CtColor::DarkBlue,
        Color::Magenta => CtColor::DarkMagenta,
        Color::Cyan => CtColor::DarkCyan,
        Color::Gray => CtColor::Grey,
        Color::DarkGray => CtColor::DarkGrey,
        Color::LightRed => CtColor::Red,
        Color::LightGreen => CtColor::Green,
        Color::LightYellow => CtColor::Yellow,
        Color::LightBlue => CtColor::Blue,
        Color::LightMagenta => CtColor::Magenta,
        Color::LightCyan => CtColor::Cyan,
        Color::White => CtColor::White,
        Color::Rgb(r, g, b) => CtColor::Rgb { r, g, b },
        Color::Indexed(i) => CtColor::AnsiValue(i),
    })
}

/// Estimates how many visual rows a single `Line` occupies when word-wrapped to `width`.
fn wrapped_line_rows(line: &Line<'_>, width: usize) -> usize {
    if width == 0 {
        return 1;
    }
    let total_w: usize = line.spans.iter().map(|s| s.content.width()).sum();
    if total_w <= width {
        return 1;
    }
    // Simulate greedy word-wrapping matching Ratatui's `Wrap { trim: false }`.
    let mut rows = 1usize;
    let mut col = 0usize;
    for span in &line.spans {
        let mut iter = span.content.split_inclusive(char::is_whitespace);
        for chunk in &mut iter {
            let w = chunk.width();
            if w == 0 {
                continue;
            }
            if col > 0 && col + w > width {
                rows += 1;
                col = 0;
            }
            if w > width {
                rows += (w - 1) / width;
                col = ((w - 1) % width) + 1;
            } else {
                col += w;
            }
        }
    }
    rows
}

fn build_message_lines(
    buf: &BufferState,
    ts_format: &str,
    utc_offset: time::UtcOffset,
    theme: &Theme,
    width: u16,
    highlighted: Option<&HighlightedMessage>,
) -> Vec<Line<'static>> {
    let mut lines = Vec::with_capacity(buf.messages.len() + 2);
    let divider_width = width.saturating_sub(4).max(16) as usize;

    if buf.kind != BufferKind::Server {
        if buf.loading_history {
            let label = " Loading older history... ";
            let side = divider_width.saturating_sub(label.len()) / 2;
            let bar = format!("{}{label}{}", "─".repeat(side), "─".repeat(side));
            lines.push(Line::from(Span::styled(
                bar,
                Style::default()
                    .fg(theme.system_fg)
                    .add_modifier(Modifier::ITALIC),
            )));
        } else if buf.history_loaded && buf.history_exhausted && !buf.messages.is_empty() {
            let label = " Beginning of history ";
            let side = divider_width.saturating_sub(label.len()) / 2;
            let bar = format!("{}{label}{}", "─".repeat(side), "─".repeat(side));
            lines.push(Line::from(Span::styled(
                bar,
                Style::default().fg(theme.system_fg),
            )));
        }
    }

    for (idx, msg) in buf.messages.iter().enumerate() {
        if buf.last_read_index == Some(idx) {
            let label = " unread ";
            let side = divider_width.saturating_sub(label.len()) / 2;
            let bar = format!("{}{label}{}", "─".repeat(side), "─".repeat(side));
            lines.push(Line::from(Span::styled(
                bar,
                Style::default()
                    .fg(theme.unread_divider)
                    .add_modifier(Modifier::BOLD),
            )));
        }
        let is_temp_highlighted = highlighted.is_some_and(|h| h.matches(&buf.id, msg));
        lines.push(format_message_line(
            msg,
            ts_format,
            utc_offset,
            theme,
            is_temp_highlighted,
        ));
    }
    lines
}

fn format_message_line(
    msg: &DisplayMessage,
    ts_format: &str,
    utc_offset: time::UtcOffset,
    theme: &Theme,
    is_temp_highlighted: bool,
) -> Line<'static> {
    let ts = format_ts_ms(msg.ts_ms, ts_format, utc_offset);
    let mut spans = vec![Span::styled(
        format!("{ts} "),
        Style::default().fg(theme.timestamp),
    )];

    let body_style = if msg.is_highlight {
        Style::default()
            .fg(theme.highlight)
            .add_modifier(Modifier::BOLD)
    } else if matches!(
        msg.kind.as_str(),
        "join" | "part" | "quit" | "topic" | "kick" | "system"
    ) {
        Style::default().fg(theme.system_fg)
    } else {
        Style::default().fg(theme.fg)
    };

    match msg.kind.as_str() {
        "action" => {
            let nick = msg.sender.as_deref().unwrap_or("*");
            spans.push(Span::styled(
                format!("* {nick} "),
                Style::default()
                    .fg(theme.nick_color(nick))
                    .add_modifier(Modifier::ITALIC),
            ));
            spans.extend(style_urls(parse_irc_text(&msg.text, body_style)));
        }
        "notice" => {
            let nick = msg.sender.as_deref().unwrap_or("server");
            spans.push(Span::styled(
                format!("-{nick}- "),
                Style::default()
                    .fg(theme.nick_color(nick))
                    .add_modifier(Modifier::BOLD),
            ));
            spans.extend(style_urls(parse_irc_text(&msg.text, body_style)));
        }
        "privmsg" => {
            if let Some(ref nick) = msg.sender {
                spans.push(Span::styled(
                    format!("<{nick}> "),
                    Style::default().fg(theme.nick_color(nick)),
                ));
            }
            spans.extend(style_urls(parse_irc_text(&msg.text, body_style)));
        }
        _ => {
            spans.push(Span::styled("-- ", body_style));
            spans.extend(style_urls(parse_irc_text(&msg.text, body_style)));
        }
    }

    if is_temp_highlighted {
        let jump_style = Style::default()
            .bg(theme.highlight)
            .fg(theme.active_buffer_fg)
            .add_modifier(Modifier::BOLD);
        for span in &mut spans {
            span.style = jump_style;
        }
    }

    Line::from(spans)
}

fn render_nicklist(frame: &mut Frame<'_>, area: Rect, state: &AppState, theme: &Theme) {
    let Some(buf) = state.current_buffer() else {
        return;
    };

    let focused = state.focused_pane == FocusedPane::Nicklist;
    let selected_idx = if focused && !buf.members.is_empty() {
        Some(buf.selected_nick_index.min(buf.members.len() - 1))
    } else {
        None
    };

    let items: Vec<ListItem<'_>> = buf
        .members
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let prefix = m.prefixes.first().copied().unwrap_or(' ');
            let style = if selected_idx == Some(i) {
                Style::default()
                    .bg(theme.active_buffer_bg)
                    .fg(theme.active_buffer_fg)
                    .add_modifier(Modifier::BOLD)
            } else if m.away.is_some() {
                Style::default().fg(theme.away_fg)
            } else {
                Style::default().fg(theme.nick_color(&m.nick))
            };
            ListItem::new(Line::from(Span::styled(
                format!("{prefix}{}", m.nick),
                style,
            )))
        })
        .collect();

    let border_color = if focused {
        theme.border_focused
    } else {
        theme.border
    };
    let title = format!(" Users ({}) ", buf.members.len());
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color));
    let list = List::new(items).block(block);
    let mut list_state = ListState::default();
    list_state.select(selected_idx);
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_status_bar(frame: &mut Frame<'_>, area: Rect, state: &AppState, theme: &Theme) {
    let text = if let Some(buf) = state.current_buffer() {
        let net = state.networks.get(&buf.id.network);
        let nick = net.map(|n| n.nick.as_str()).unwrap_or("-");
        let away_part = if net.is_some_and(|n| n.away) {
            " [away]"
        } else {
            ""
        };
        let phase = net.map(|n| phase_label(n.phase)).unwrap_or("disconnected");
        let modes = if buf.modes.is_empty() {
            String::new()
        } else {
            format!(" [{}]", buf.modes)
        };
        let unread = state.total_unread();
        let unread_part = if unread > 0 {
            format!(" [unread: {unread}]")
        } else {
            String::new()
        };
        let loading_part = if buf.loading_history {
            " [loading history...]"
        } else {
            ""
        };
        let notice = state
            .status_notice
            .as_deref()
            .map(|n| format!(" | {n}"))
            .unwrap_or_default();

        format!(
            " [{}/{}] [nick: {nick}]{away_part}{modes} [{phase}]{unread_part}{loading_part}{notice}",
            buf.id.network, buf.display_name
        )
    } else {
        let notice = state
            .status_notice
            .as_deref()
            .unwrap_or("crusty — disconnected");
        format!(" {notice}")
    };

    let bar = Paragraph::new(text).style(
        Style::default()
            .bg(theme.status_bg)
            .fg(theme.status_fg)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_widget(bar, area);
}

fn render_input_bar(frame: &mut Frame<'_>, area: Rect, state: &AppState, theme: &Theme) {
    let prompt = "> ";
    let line = format!("{prompt}{}", state.input.text);
    let inner_width = area.width.saturating_sub(2) as usize;
    let before_cursor = &state.input.text[..state.input.cursor.min(state.input.text.len())];
    let cursor_col = prompt.width() + before_cursor.width();
    let h_scroll = if inner_width > 0 && cursor_col >= inner_width {
        cursor_col + 1 - inner_width
    } else {
        0
    };

    let input = Paragraph::new(line)
        .scroll((0, h_scroll.min(usize::from(u16::MAX)) as u16))
        .style(Style::default().fg(theme.fg))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.border)),
        );
    frame.render_widget(input, area);

    // Position terminal cursor accurately accounting for horizontal scroll and unicode width.
    let cursor_x = area.x + 1 + cursor_col.saturating_sub(h_scroll) as u16;
    let max_x = area.x + area.width.saturating_sub(2);
    frame.set_cursor_position(Position::new(cursor_x.min(max_x), area.y + 1));
}

fn phase_label(phase: ConnectionPhaseDto) -> &'static str {
    match phase {
        ConnectionPhaseDto::Disconnected => "disconnected",
        ConnectionPhaseDto::Connecting => "connecting",
        ConnectionPhaseDto::NegotiatingCaps => "negotiating",
        ConnectionPhaseDto::Authenticating => "authenticating",
        ConnectionPhaseDto::Registering => "registering",
        ConnectionPhaseDto::Registered => "connected",
        ConnectionPhaseDto::Reconnecting => "reconnecting",
    }
}

fn format_ts_ms(ts_ms: i64, fmt: &str, utc_offset: time::UtcOffset) -> String {
    if ts_ms <= 0 {
        return "--:--".into();
    }
    let Ok(dt) = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ts_ms) * 1_000_000)
    else {
        return "--:--".into();
    };
    let local = dt.to_offset(utc_offset);
    let year = format!("{:04}", local.year());
    let month = format!("{:02}", u8::from(local.month()));
    let day = format!("{:02}", local.day());
    let hour = format!("{:02}", local.hour());
    let min = format!("{:02}", local.minute());
    let sec = format!("{:02}", local.second());
    fmt.replace("%Y", &year)
        .replace("%m", &month)
        .replace("%d", &day)
        .replace("%H", &hour)
        .replace("%M", &min)
        .replace("%S", &sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_timestamps_with_utc_offset() {
        // 2026-12-11T20:00:00Z
        let ts_ms = 1_797_019_200_000;
        let utc = time::UtcOffset::UTC;
        let brt = time::UtcOffset::from_hms(-3, 0, 0).unwrap();
        assert_eq!(format_ts_ms(ts_ms, "%H:%M", utc), "20:00");
        assert_eq!(format_ts_ms(ts_ms, "%H:%M", brt), "17:00");
        assert_eq!(format_ts_ms(ts_ms, "%H:%M:%S", brt), "17:00:00");
        assert_eq!(
            format_ts_ms(ts_ms, "[%Y-%m-%d %H:%M]", utc),
            "[2026-12-11 20:00]"
        );
    }

    #[test]
    fn draw_with_osc8_annotates_urls_only_when_enabled() {
        use crate::config::LayoutConfig;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut state = AppState::new(LayoutConfig::default());
        state.ensure_network("libera");
        state.ensure_buffer("libera", "#rust");
        let id = BufferId::new("libera", "#rust");
        state.select_buffer(id.clone());
        state
            .buffers
            .get_mut(&id)
            .unwrap()
            .messages
            .push(DisplayMessage {
                id: Some(1),
                msgid: None,
                ts_ms: 0,
                sender: Some("alice".into()),
                kind: "privmsg".into(),
                text: "visit https://rust-lang.org now".into(),
                is_highlight: false,
                is_echo: false,
            });
        let theme = Theme::default();

        let mut term_plain = Terminal::new(TestBackend::new(80, 12)).unwrap();
        let mut plain_urls = Vec::new();
        term_plain
            .draw(|f| {
                plain_urls = draw_with_osc8(f, &state, &theme, false);
            })
            .unwrap();
        assert!(plain_urls.is_empty());
        assert!(state.last_areas.get().chat.is_some());

        let mut term_osc8 = Terminal::new(TestBackend::new(80, 12)).unwrap();
        let mut osc8_urls = Vec::new();
        term_osc8
            .draw(|f| {
                osc8_urls = draw_with_osc8(f, &state, &theme, true);
            })
            .unwrap();

        // Buffer cells must remain pure single-width text (no raw ESC sequences in cells,
        // preventing Buffer::diff width corruption like "h-ttps").
        let buf_dump: String = term_osc8
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(!buf_dump.contains("\x1b]8;;"));
        assert!(buf_dump.contains("https://rust-lang.org"));

        assert_eq!(osc8_urls.len(), 1);
        assert_eq!(osc8_urls[0].url, "https://rust-lang.org");

        let mut overlay = Vec::new();
        write_osc8_overlay(&mut overlay, &osc8_urls).unwrap();
        let overlay_str = String::from_utf8(overlay).unwrap();
        assert!(overlay_str
            .contains("\x1b]8;;https://rust-lang.org\x1b\\https://rust-lang.org\x1b]8;;\x1b\\"));
    }

    #[test]
    fn renders_interactive_search_modal_overlay() {
        use crate::config::LayoutConfig;
        use crusty_ipc::HistoryMessageDto;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut state = AppState::new(LayoutConfig::default());
        state.ensure_network("libera");
        state.ensure_network("oftc");
        let mut modal =
            SearchModalState::new("ratatui".into(), vec!["libera".into(), "oftc".into()]);
        modal.last_executed_query = Some("ratatui".into());
        modal.results = vec![HistoryMessageDto {
            id: 7,
            network: "libera".into(),
            target: "#rust".into(),
            ts_ms: 0,
            msgid: None,
            kind: "privmsg".into(),
            sender_nick: Some("alice".into()),
            body: "ratatui modals are great".into(),
            tags: Default::default(),
            is_highlight: false,
        }];
        state.search_modal = Some(modal);
        let theme = Theme::default();

        let mut term = Terminal::new(TestBackend::new(90, 20)).unwrap();
        term.draw(|f| draw(f, &state, &theme)).unwrap();
        let dump: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(dump.contains("History Search (1 matches)"));
        assert!(dump.contains("All Networks"));
        assert!(dump.contains("ratatui modals are great"));
    }

    #[test]
    fn extracts_sender_nick_hitboxes_and_highlights_jumped_message() {
        use crate::config::LayoutConfig;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        use std::time::{Duration, Instant};

        assert_eq!(
            extract_rendered_sender_nick("18:01 <alice> hello").map(|(_, _, n)| n),
            Some("alice".into())
        );
        assert_eq!(
            extract_rendered_sender_nick("18:01 * bob waves").map(|(_, _, n)| n),
            Some("bob".into())
        );
        assert_eq!(
            extract_rendered_sender_nick("18:01 -carol- heads up").map(|(_, _, n)| n),
            Some("carol".into())
        );

        let mut state = AppState::new(LayoutConfig::default());
        state.ensure_network("libera");
        state.ensure_buffer("libera", "#rust");
        let id = BufferId::new("libera", "#rust");
        state.select_buffer(id.clone());
        state
            .buffers
            .get_mut(&id)
            .unwrap()
            .messages
            .push(DisplayMessage {
                id: Some(42),
                msgid: None,
                ts_ms: 1000,
                sender: Some("alice".into()),
                kind: "privmsg".into(),
                text: "found me".into(),
                is_highlight: false,
                is_echo: false,
            });
        state.highlighted_message = Some(HighlightedMessage {
            buffer_id: id,
            msg_id: Some(42),
            ts_ms: 1000,
            body: "found me".into(),
            expires_at: Instant::now() + Duration::from_secs(4),
        });
        let theme = Theme::default();

        let mut term = Terminal::new(TestBackend::new(90, 14)).unwrap();
        term.draw(|f| draw(f, &state, &theme)).unwrap();

        let hits = state.last_chat_nick_hits.borrow();
        assert!(
            hits.iter().any(|h| h.nick == "alice"),
            "expected alice hitbox in chat rows, got: {hits:?}"
        );
        let highlighted_cell = term
            .backend()
            .buffer()
            .content()
            .iter()
            .any(|c| c.bg == theme.highlight);
        assert!(highlighted_cell, "jumped message should have highlight bg");
    }
}
