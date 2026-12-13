---
id: agents
title: Crusty Agent Guide
summary: Entrypoint for AI agents working on crusty — project overview, hard invariants, and documentation router.
status: active
scope: [all]
depends_on: [index]
---

# Crusty — AI Agent Guide

**Crusty** is a modular, full-featured Rust IRC client with a strict client/daemon split:
- `crustyd`: headless background daemon (IRC connections, SQLite + flat-file logging, IPC/bot host; zero TUI deps).
- `crusty`: default TUI (`ratatui` + `crossterm`) and CLI control client; connects to `crustyd` over `crusty-ipc` (auto-spawns local ephemeral `crustyd` when run standalone).

## Non-Negotiable Invariants

1. **Strict crate boundaries:** `crusty-tui` MUST NEVER depend on `crusty-core` networking, `crusty-storage`, `crusty-bouncer`, or `crusty-daemon`. All TUI↔daemon communication goes through `crusty-ipc`.
2. **Protocol-first IPC:** Every user action and daemon event crosses `crusty-ipc` as NDJSON / JSON-RPC 2.0 (Unix socket, optional TLS TCP, or in-memory channel).
3. **Zero TUI deps in daemon:** `crustyd` MUST compile without `ratatui`, `crossterm`, or terminal crates.
4. **Split config & XDG:** `daemon.toml` and `tui.toml` live separately under `$XDG_CONFIG_HOME/crusty/`. Never require plaintext secrets in config files.
5. **No embedded scripting VMs:** Keep `crustyd` and `crusty-tui` free of embedded scripting runtimes (see [ADR-0002](docs/adr/0002-ipc-bot-sdk.md)). Bots and custom frontends integrate over `crusty-ipc` (with the official zero-dep Python SDK in `sdk/python/`).
6. **Release builds only (no debug mode):** MUST NEVER build, test, or run in Cargo debug mode (`target/debug`). Always pass `--release` (`cargo build --release`, `cargo test --release`, `cargo clippy --release`) across Docker stages, CI, and local container runs.

## Doc Router (Load Only What You Need)

Read [docs/index.md](docs/index.md) or load the exact spec for your task:

| Task / Area | Read |
| :--- | :--- |
| Crate layout, dependency DAG, boundaries | [docs/architecture.md](docs/architecture.md) |
| IRC / IRCv3 wire parser, caps, reconnect, CTCP | [docs/protocol-irc.md](docs/protocol-irc.md) |
| IPC transport, JSON-RPC methods, event stream | [docs/ipc-protocol.md](docs/ipc-protocol.md) |
| Daemon lifecycle, connection manager, bots, event bus | [docs/daemon.md](docs/daemon.md) |
| IRCv3 bouncer listener for 3rd-party clients *(deferred post-1.0)* | [docs/bouncer.md](docs/bouncer.md) |
| SQLite + FTS5 schema, `StorageBackend`, flat-file `LogSink` | [docs/storage.md](docs/storage.md) |
| TUI layout, commands, keybindings, themes, standalone UX | [docs/tui.md](docs/tui.md) |
| XDG paths, `daemon.toml`, `tui.toml`, secret providers, CLI | [docs/config.md](docs/config.md) |
| Always-on deployment (`systemd`, Docker Compose), TLS 1.3 & releases | [docs/deploy.md](docs/deploy.md) |
| IPC-first bots, scoped client roles, Python SDK (`sdk/python/`) | [docs/bots.md](docs/bots.md) |
| Test pyramid, mock IRCd, TUI snapshots, Ergo E2E, CI gates | [docs/testing.md](docs/testing.md) |
| Git trunk flow, Conventional Commits, SemVer, IPC/DB versions, releases | [docs/versioning.md](docs/versioning.md) |
| Phased milestones & build order | [docs/roadmap.md](docs/roadmap.md) |
| IPC-first bot SDK & zero embedded VMs decision | [docs/adr/0002-ipc-bot-sdk.md](docs/adr/0002-ipc-bot-sdk.md) |
| Historical deferred runtime scripting decision (superseded) | [docs/adr/0001-deferred-scripting.md](docs/adr/0001-deferred-scripting.md) |

## Doc Maintenance Rules

- Every doc MUST start with YAML frontmatter: `id`, `title`, `summary`, `status`, `scope`, `depends_on`.
- Keep docs concise (~80–180 lines), tabular, and imperative. Avoid narrative prose.
- Update `docs/index.md` whenever adding, renaming, or retiring a doc.
