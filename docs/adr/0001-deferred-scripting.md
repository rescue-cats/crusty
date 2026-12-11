---
id: adr-0001
title: ADR-0001 — Defer Runtime Scripting Engine
summary: Decision to defer embedded runtime scripting (e.g., Lua/Rhai) until post-core milestones while preserving clean extension points.
status: deferred
scope: [crusty-tui, crusty-daemon]
depends_on: [architecture, tui, daemon]
---

# ADR-0001: Defer Embedded Runtime Scripting

## Context

Crusty aims to support:
1. Rich TUI customization (custom commands, keybinding actions, widgets, event hooks).
2. Background bots and automation.

Embedding a scripting engine (e.g., Lua 5.4 via `mlua`, Rhai, or WASM) early adds API stabilization overhead, sandboxing/async-bridge complexity, and build footprint before core IRC, daemon, IPC, storage, and TUI flows are proven.

## Decision

**Defer** choosing and embedding an in-process scripting runtime until after core milestones (M1–M5) are implemented and stable.

In the meantime:
- **TUI customization** is served declaratively via `tui.toml` (themes, layout, keybindings).
- **Bots & automation** are served via external processes speaking NDJSON JSON-RPC 2.0 over `crusty-ipc` (language-agnostic, zero daemon coupling).

## Invariants to Preserve Now (Zero-Regret Extension Points)

To avoid painful refactors when scripting is introduced in M6:

1. **TUI (`crusty-tui`):**
   - Dispatch all user inputs through a serializable `Action` enum, never hardcoding behavior inside raw key match arms.
   - Register slash commands dynamically in a `CommandRegistry` (name → handler) rather than a closed `match` statement.
   - Keep `AppState` and `Theme` cleanly separated from rendering (`draw(frame, &AppState, &Theme)`).
2. **Daemon (`crusty-daemon`):**
   - Expose all inbound/outbound events through the typed `EventBus` and `CommandRouter` traits so an embedded script host can attach identically to an IPC client.
3. **Config (`config`):**
   - Keep `daemon.toml` and `tui.toml` versioned/extensible (reserve `[plugins]` / `[scripts]` tables for future use).

## Revisit Trigger

Re-evaluate once M4 (TUI) and M5 (Bouncer) are complete. Leading candidates to evaluate at that time:
- **Lua 5.4 (`mlua`, vendored):** proven TUI ecosystem (Neovim, WezTerm, Yazi), fast, sandboxable.
- **Rhai:** 100% pure Rust (zero C toolchain for static musl builds), safe by default.
