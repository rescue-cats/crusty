---
id: architecture
title: System Architecture & Crate Boundaries
summary: Cargo workspace layout, crate dependency DAG, binary packaging, and hard decoupling invariants.
status: active
scope: [workspace, all]
depends_on: []
---

# System Architecture & Crate Boundaries

## High-Level Topology

```text
  External bots / CLI   ──(NDJSON IPC)─► [ crusty-ipc     ] ─┐
  crusty-tui (crusty)   ──(NDJSON IPC)─► [ crusty-ipc     ] ─┼─► [ crusty-daemon (crustyd) ]
  (Post-1.0 3rd-party)  ──(IRCv3 TLS)──► [ crusty-bouncer ] ─┘         │
                                                                 ┌─────┴──────┐
                                                                 ▼            ▼
                                                         [ crusty-core ] [ crusty-storage ]
                                                                 │            │
                                                         Upstream IRC    SQLite + FTS5
                                                          Networks       + Flat LogSink
```

## Workspace Crates

| Crate | Type | Responsibility |
| :--- | :--- | :--- |
| `crusty-core` | lib | Pure IRC/IRCv3 parser, serializer, state machines, TLS/SOCKS5 transport, SASL, CTCP, rate limiter. Zero storage or UI logic. |
| `crusty-ipc` | lib | Wire types, JSON-RPC 2.0 NDJSON framing, transport abstractions (Unix socket, TLS TCP, in-memory channel). Zero IRC socket or UI logic. |
| `crusty-storage` | lib | `StorageBackend` trait, SQLite + FTS5 implementation, `LogSink` trait + plain-text/JSONL flat-file writers. |
| `crusty-daemon` | lib + bin (`crustyd`) | Headless runtime: loads `daemon.toml`, owns network tasks, event bus, IPC server, storage/log sinks. |
| `crusty-tui` | lib + bin (`crusty`) | `ratatui` + `crossterm` UI + CLI control subcommands (`ctl`, `attach`). Connects strictly via `crusty-ipc`; can auto-spawn local ephemeral `crustyd`. |
| `crusty-bouncer` | *(deferred post-1.0)* | Future IRCv3 server listener for 3rd-party IRC clients (not in workspace until post-1.0; `crustyd` + `crusty-ipc` already provides native bouncer persistence for `crusty` clients). |

## Dependency DAG (Strict Rules)

```text
crusty-core    ──► (no internal deps)
crusty-ipc     ──► (no internal deps; owns shared DTOs)
crusty-storage ──► (no internal deps; or minimal shared domain types)
crusty-daemon  ──► crusty-core, crusty-ipc, crusty-storage
crusty-tui     ──► crusty-ipc   (ONLY internal dep!)
```

### Hard Boundary Invariants

- `crusty-tui` **MUST NOT** depend on `crusty-core`, `crusty-storage`, `crusty-bouncer`, or `crusty-daemon`.
- `crusty-daemon` (`crustyd`) **MUST NOT** depend on `ratatui`, `crossterm`, or any terminal/UI crate.
- `crusty-core` **MUST NOT** depend on SQLite, filesystem log writers, or `crusty-ipc`.
- `crusty-ipc` DTOs **MUST** be self-contained and versioned (`protocol_version`) so `crusty` and `crustyd` can evolve cleanly and external bots need no Rust types.

## Binaries & Runtime Modes

| Binary | Modes | Notes |
| :--- | :--- | :--- |
| `crustyd` | Headless background daemon (`systemd`, Docker, tmux, or spawned by `crusty`) | Runs loggers, bouncer, bot IPC host, and persistent IRC connections. |
| `crusty` | 1. **Attach**: connect to existing `crustyd` socket/TLS endpoint.<br>2. **Standalone**: auto-spawn local ephemeral `crustyd` (exits when TUI exits unless `--persist`).<br>3. **CLI (`crusty ctl`)**: one-shot RPC commands to `crustyd`. | Never opens IRC sockets directly in any mode. |

## Core Async & Concurrency Model

- Runtime: `tokio` (multi-threaded in `crustyd`; current-thread or multi-threaded in `crusty`).
- Internal daemon communication: typed `tokio::sync::broadcast` event bus (fan-out to IPC clients, bouncer sessions, storage, log sinks) + bounded `mpsc` command channels per network task.
- Backpressure: slow IPC/bouncer subscribers MUST NOT block upstream IRC network tasks; lagged subscribers receive a resync/gap event.
