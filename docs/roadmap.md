---
id: roadmap
title: Phased Implementation Roadmap
summary: Completed milestones (M0–M4 + IPC Bot SDK), active pre-0.1.0 milestones (M5–M6), and post-1.0 deferred scope.
status: active
scope: [all]
depends_on: [architecture]
---

# Phased Implementation Roadmap

Build bottom-up along the crate dependency DAG so every layer is independently testable.

## Completed Milestones

| Milestone | Crates / Areas | Status | Delivered |
| :--- | :--- | :--- | :--- |
| **M0: Workspace & CI** | Workspace root, `Dockerfile`, `.dockerignore`, CI | **Done** | Cargo workspace, strict crate-boundary audit (`scripts/check-boundaries.sh`), release-only Docker multi-stage build/test/e2e targets, `cargo-deny`. |
| **M1: Core IRC Engine** | `crusty-core` | **Done** | RFC 1459 + IRCv3 parser/serializer, `rustls` TLS (WebPKI + pinned SHA-256 + mTLS) & SOCKS5 transport, `CAP LS 302`, SASL (`PLAIN`/`EXTERNAL`/`SCRAM-SHA-256`), `ISUPPORT`, CTCP, flood queue, reconnect backoff, keepalive watchdog with suspend/resume wall-clock detection, pure state machine. |
| **M2: Storage & IPC** | `crusty-storage`, `crusty-ipc` | **Done** | Per-network WAL SQLite + FTS5 schema & migrations (including `msgid` replay deduplication), `StorageBackend` trait, `PlainTextSink` & `JsonlSink`, NDJSON JSON-RPC 2.0 framing, Unix/TLS 1.3/in-memory transports, versioned DTOs (`protocol_version = "1.1"`). |
| **M3: Headless Daemon** | `crusty-daemon` (`crustyd`) | **Done** | `daemon.toml` + secret providers (`env`/`file`/`command`), `NetworkManager`, `EventBus`, `StorageWorker`, `IpcServer` (with scoped `[[ipc.clients]]` RBAC), hot reload (`SIGHUP`), graceful shutdown, `--ephemeral` mode. |
| **M4: Default TUI & CLI** | `crusty-tui` (`crusty`) | **Done** | 3-pane `ratatui` UI, slash commands, tab completion, lazy scrollback pagination, `tui.toml` themes & keybindings, standalone auto-spawn of `crustyd`, remote TLS 1.3 attach, `crusty ctl` subcommands. |
| **IPC Bot SDK (1.1)** | `crusty-ipc`, `crusty-daemon`, `sdk/python/` | **Done** | Scoped bot roles (`admin`/`bot`/`readonly`), `network.info` / `channel.info` / `channel.topic` / `channel.kick` / `channel.mode`, zero-dep Python 3 SDK (`CrustyClient`, `Bot`, guards, containerized unit + live integration tests). |
| **M5: Connection & Resume Resilience** | `crusty-core`, `crusty-tui` | **Done** | 2s wall-clock `SuspendDetector` in `crusty-core` for immediate post-suspend `PING` probing (zero `unsafe`), plus `crusty-tui` automatic IPC reconnect with exponential backoff, offline UI responsiveness, and post-reconnect `after_id` history catch-up. |
| **M6: `v0.1.0` Release Readiness** | Packaging, docs, release CI | **Done** | Always-on `crustyd` deployment templates (`contrib/systemd/crustyd.service`, `contrib/docker/docker-compose.yml`), remote TLS 1.3 & release guide (`docs/deploy.md`), native multi-arch binary + GHCR OCI release pipeline, `v0.1.0` tagged & published. |
| **M7: TUI Ergonomics (`v0.2.0`)** | `crusty-tui` | **Done** | Highlight & DM terminal notifications (`bell` + OSC-9/OSC-777 with per-buffer cooldown), mouse wheel & click support with `/mouse [on|off]` toggle, and underlined + OSC-8 clickable URLs. |

## Active Milestones

| Milestone | Scope | Deliverable & Exit Criteria |
| :--- | :--- | :--- |
| **M8: Search & Ignore (`v0.2.0`)** | `crusty-storage`, `crusty-ipc`, `crusty-daemon`, `crusty-tui` | SQLite-backed daemon `/ignore` rules (`0004_ignores.sql`, `crusty-ipc 1.2` `ignore.add`/`remove`/`list` RPCs, wildcard nick/hostmask filtering & highlight suppression) + interactive `/search` FTS5 popup modal in `crusty-tui`. |

## Post-1.0 / Deferred Scope

- **`crusty-bouncer`:** Optional IRCv3 server listener inside `crustyd` for 3rd-party/mobile IRC clients (see [bouncer.md](bouncer.md); `crustyd` + `crusty-ipc` already covers native bouncer persistence for `crusty` clients).
- **DCC** file transfers and direct chat.
- **Client-to-client E2EE** (OTR / FiSH).
- **STS** (Strict Transport Security) cache persistence.

## Verification Strategy

See [testing.md](testing.md) for the full test pyramid (unit, `proptest`, mock IRCd, `insta` TUI snapshots, Python SDK unit + live integration, Dockerized Ergo E2E) and strict containerized release-only PR gates (`fmt`, `clippy --release -D warnings`, `cargo test --release`, crate-boundary `cargo tree` audit, `cargo-deny`).
