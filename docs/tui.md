---
id: tui
title: Default TUI Specification (crusty-tui)
summary: Ratatui + Crossterm 3-pane IRC interface, command parser, TOML themes/keybindings, and standalone auto-spawn UX.
status: active
scope: [crusty-tui]
depends_on: [architecture, ipc-protocol, config]
---

# Default TUI Specification (`crusty-tui` / `crusty`)

`crusty-tui` is a pure IPC client built with **`ratatui` + `crossterm`**. It MUST NOT touch IRC sockets or SQLite directly — all state and actions flow through `crusty-ipc`.

## Runtime Modes

1. **Attach Mode (`crusty` when socket exists, or `crusty attach <endpoint>`):** Connects to running `crustyd`, runs `session.hello`, fetches initial snapshot (`network.list`, `history.fetch`), and streams live events. Automatically reconnects with exponential backoff on IPC drops or OS suspend/resume and catches up on missed messages (`after_id`) without exiting.
2. **Standalone Mode (`crusty` when no daemon is running):** Auto-spawns a local ephemeral `crustyd --ephemeral --socket <temp_sock>` (or connects over an in-memory transport), attaches immediately, and shuts down the ephemeral daemon on `/quit` (unless `--persist` is passed).
3. **CLI Control Mode (`crusty ctl <subcommand>`):** Non-interactive JSON/text CLI over `crusty-ipc` (e.g., `crusty ctl status`, `crusty ctl send libera #rust "hi"`, `crusty ctl reload`).

## Default 3-Pane Layout

```text
┌──────────────┬────────────────────────────────────────┬──────────────┐
│ Buffers      │ #rust — Rust programming language      │ Users (142)  │
│ ▾ libera     ├────────────────────────────────────────┤ @alice       │
│   #rust  [3] │ 18:01 <bob> anyone tried ratatui?      │ +bob         │
│   #linux     │ 18:02 <alice> yes, works great         │  charlie     │
│   @bob   *   │ ──────────── unread ────────────────── │  dave        │
│ ▸ oftc       │ 18:04 <charlie> @me check this out     │              │
├──────────────┴────────────────────────────────────────┴──────────────┤
│ [libera/#rust] [nick: me] [+nt] [connected]                          │
├──────────────────────────────────────────────────────────────────────┤
│ > _                                                                  │
└──────────────────────────────────────────────────────────────────────┘
```

- **Left pane (Buffer Tree):** Networks, channels, DMs, server buffer; unread counts & highlight badges (`*`); collapsible/hideable via keybinding.
- **Center pane (Chat View):** Top topic bar + scrollable message history with timestamps, deterministic nick coloring, wrapped lines, unread divider, and lazy scrollback pagination (`history.fetch` on scroll-to-top).
- **Right pane (Nicklist):** Sorted by channel prefix (`~&@%+`), away dimming; toggleable on/off (and auto-hidden below configurable terminal width).
- **Bottom bars:** Status line (active buffer, nick, modes, connection health, lag/unread summary) + multi-line-capable input bar.

## Slash Commands & Completion

- Core commands: `/join`, `/part`, `/msg`, `/query`, `/me`, `/notice`, `/nickserv` (`/ns`), `/chanserv` (`/cs`), `/memoserv` (`/ms`), `/nick`, `/names`, `/topic`, `/whois`, `/away`, `/motd`, `/mode`, `/kick`, `/ban`, `/raw`, `/connect`, `/disconnect`, `/history`, `/search` (interactive FTS5 modal), `/ignore`, `/unignore`, `/help`, `/clear`, `/mouse`, `/detach`, `/quit`.
- Tab completion for: commands, nicks in active buffer (recency-weighted), joined channel names.
- Input history (`Up`/`Down`, persisted in memory or optional state file).

## Customization & Extension Points

- **TOML-driven (`tui.toml`):**
  - Color palette & semantic theme roles (timestamps, nick palette, highlights, borders, status bar, unread divider).
  - Pane visibility, widths, timestamp format, nick alignment/truncation.
  - Full keybinding map (default Emacs/readline editing + optional Vim-like navigation preset).
- **Clean UI Boundaries:**
  - Route all keyboard/UI input through an `Action` enum (`Action::NextBuffer`, `Action::ToggleNicklist`, `Action::RunCommand(...)`) rather than hardcoding keys in widgets.
  - Register slash commands in a dynamic `CommandRegistry` map.
  - Keep rendering pure (`fn draw(frame, &AppState, &Theme)`).
