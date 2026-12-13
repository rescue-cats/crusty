---
id: daemon
title: Background Daemon Specification (crustyd)
summary: Headless daemon lifecycle, network manager, internal event bus, and headless modes (logger, bouncer, bot host).
status: active
scope: [crusty-daemon]
depends_on: [architecture, protocol-irc, ipc-protocol, storage]
---

# Background Daemon Specification (`crusty-daemon` / `crustyd`)

`crustyd` is the headless engine owning all IRC connections, persistence, logging, bouncer listeners, and IPC sessions. It has **zero TUI dependencies**.

## Responsibilities & Subsystems

```text
crustyd
 ├── ConfigManager     (loads & hot-reloads daemon.toml + resolves secrets)
 ├── NetworkManager    (1 Tokio task per IRC network; owns crusty-core state + send queue)
 ├── EventBus          (tokio::sync::broadcast<DaemonEvent>; fan-out to all consumers)
 ├── StorageWorker     (subscribes to EventBus -> SQLite + optional flat-file LogSinks)
 └── IpcServer         (Unix socket + optional TLS 1.3 TCP; serves TUI, CLI, external bots)
```

## Headless Execution Modes

`crustyd` supports all background use cases through composable configuration in `daemon.toml`:

| Use Case | Enabled Subsystems | Behavior |
| :--- | :--- | :--- |
| **Logger** | `NetworkManager` + `StorageWorker` (SQLite and/or flat-file `LogSink`) | Connects headless, auto-joins channels, persists messages; IPC & bouncer optional. |
| **Remote Bouncer (Native)** | `NetworkManager` + `StorageWorker` + `IpcServer` (TLS 1.3 TCP) | Persists connections 24/7 on an always-on host; remote `crusty` TUI/CLI attaches over TLS IPC and syncs history & read markers. |
| **Bot Host** | `NetworkManager` + `IpcServer` (+ optional `StorageWorker`) | Exposes filtered `crusty-ipc` event stream + RPC send API to external bot processes (Python, Go, Rust, JS, shell). |
| **Ephemeral Standalone** | Spawned by `crusty` with `--ephemeral --socket <path>` | Auto-exits cleanly after last IPC client disconnects (configurable grace timeout). |

## Lifecycle & Signals

1. **Startup:** Parse CLI flags → load `daemon.toml` → resolve secrets → open `StorageBackend` & `LogSink`s → bind IPC socket (check stale socket/PID lock) → start `BouncerServer` (if enabled) → spawn `NetworkManager` tasks for `auto_connect = true` networks.
2. **Hot Reload (`SIGHUP` or `daemon.reload` RPC):** Re-read `daemon.toml`; reconcile added/removed networks, log sinks, and highlight rules without dropping unchanged IRC connections.
3. **Graceful Shutdown (`SIGTERM`, `SIGINT`, `daemon.shutdown`):** Send configured `QUIT` message to all networks (bounded timeout, e.g. 3s) → flush `StorageWorker` & `LogSink` queues → close IPC/bouncer listeners → unlink Unix socket & PID file.

## Event Bus & Extension Points

- Every normalized IRC event, state change, and read-marker update is published as a `DaemonEvent` on the internal `EventBus`.
- **Ordering guarantee:** Storage persistence MUST process events in per-network arrival order before assigning canonical storage IDs.
- **In-Process Extension Traits:** `EventConsumer` and `CommandHandler` traits remain available inside `crustyd` for future in-process modules (such as post-1.0 `crusty-bouncer`). External bots and automation integrate strictly over `crusty-ipc` (see [ADR-0002](adr/0002-ipc-bot-sdk.md)).

## Highlight & Mention Detection

- Evaluated centrally in `crustyd` (configurable nick match, custom regex/keywords per network) so `is_highlight` is consistent across `crusty-tui`, bouncer notifications, and SQLite indexing.
