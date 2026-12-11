---
id: roadmap
title: Phased Implementation Roadmap
summary: Incremental build milestones (M0–M6) with clear acceptance criteria and deferred scope boundaries.
status: draft
scope: [all]
depends_on: [architecture]
---

# Phased Implementation Roadmap

Build bottom-up along the crate dependency DAG so every layer is independently testable.

## Milestones

| Milestone | Crates | Deliverable & Exit Criteria |
| :--- | :--- | :--- |
| **M0: Workspace & CI** | Workspace root, `Dockerfile`, `.dockerignore` | Cargo workspace with all 6 crate stubs, boundary lint/checks (`cargo tree` confirms `crusty-tui` has zero core/storage/daemon deps), Docker multi-stage build & test targets. |
| **M1: Core IRC Engine** | `crusty-core` | RFC 1459 + IRCv3 parser/serializer (unit-tested with fuzz/corpus fixtures), `rustls` TLS + SOCKS5 transport, `CAP LS 302` negotiation, SASL (`PLAIN`/`EXTERNAL`/`SCRAM-SHA-256`), `ISUPPORT`, CTCP, reconnect backoff, flood-controlled send queue, pure state machine. |
| **M2: Storage & IPC** | `crusty-storage`, `crusty-ipc` | SQLite + FTS5 schema & migrations, `StorageBackend` trait, `PlainTextSink` & `JsonlSink`, NDJSON JSON-RPC 2.0 framing, Unix/TLS/in-memory transports, full DTO contract + round-trip tests. |
| **M3: Headless Daemon** | `crusty-daemon` (`crustyd`) | `daemon.toml` + secret providers, `NetworkManager`, `EventBus`, `StorageWorker`, `IpcServer`, hot reload (`SIGHUP`), graceful shutdown, `--ephemeral` mode. Verified headless logger + external bot script over Unix socket. |
| **M4: Default TUI & CLI** | `crusty-tui` (`crusty`) | 3-pane `ratatui` UI, slash commands, tab completion, scrollback pagination, `tui.toml` themes & keybindings, standalone auto-spawn of `crustyd`, remote TLS attach, `crusty ctl` subcommands. |
| **M5: IRCv3 Bouncer** | `crusty-bouncer`, `crusty-daemon` | TLS IRCv3 server listener, Argon2id auth, `<user>/<network>` routing, multi-client `echo-message` sync, `CHATHISTORY` backed by SQLite, `draft/read-marker` sync across TUI + 3rd-party clients (tested against WeeChat/Halloy/Irssi). |
| **M6: Post-Core Extensions** | TBD | Deferred features: embedded runtime scripting (ADR-0001), DCC file transfers/chat, E2EE (OTR/FiSH), `soju.im/bouncer-networks`, STS cache. |

## Verification Strategy

See [testing.md](testing.md) for the full test pyramid (unit, `proptest`/fuzz, mock IRCd, `insta` TUI snapshots, Dockerized Ergo E2E) and strict containerized release-only PR gates (`fmt`, `clippy --release -D warnings`, `cargo test --release`, crate-boundary `cargo tree` audit, `cargo-deny`).
