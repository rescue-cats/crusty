---
id: bouncer
title: IRCv3 Bouncer Specification (crusty-bouncer)
summary: IRCv3 server listener for 3rd-party IRC clients, multi-client state sync, chathistory, and read-marker bridging.
status: deferred
scope: [crusty-bouncer, crusty-daemon]
depends_on: [architecture, protocol-irc, daemon, storage]
---

# IRCv3 Bouncer Specification (`crusty-bouncer`) — Deferred (Post-1.0)

> [!NOTE]
> **Status:** Deferred to post-1.0. For `crusty` (TUI/CLI) and `crusty-ipc` bots, `crustyd` already provides full always-on bouncer behavior out of the box (persistent IRC connections, SQLite history replay, read-marker sync, and TLS 1.3 remote attach). `crusty-bouncer` is only needed if/when exposing an IRCv3 server listener for 3rd-party IRC clients (e.g., mobile apps, WeeChat, Halloy, Irssi).

`crusty-bouncer` is a planned optional frontend inside `crustyd` that speaks the **IRC / IRCv3 server protocol** to 3rd-party IRC clients while sharing the exact same upstream connections, event bus, and SQLite storage as `crusty-tui`.

## Listener & Authentication

- **Transport:** TCP + mandatory TLS 1.2/1.3 (`rustls`) by default; plaintext allowed ONLY when explicitly bound to `127.0.0.1` / `::1` and opted in.
- **Auth:** `PASS` or SASL `PLAIN` against hashed credentials (Argon2id) or secret provider configured in `daemon.toml`.
- **Network Routing:**
  - Classic multi-network convention: username format `<user>/<network>` (e.g., `alice/libera`) binds the client session to a specific upstream network.
  - Optional IRCv3 bouncer extension (`soju.im/bouncer-networks` / `bouncer-networks` style) for single-connection multi-network clients in later refinement.

## Supported Server-Side IRCv3 Capabilities

| Capability | Role in Bouncer |
| :--- | :--- |
| `server-time` | Stamp replayed & live messages with original UTC timestamps. |
| `echo-message` | Echo messages sent by one attached client (or `crusty-tui`) to all other attached clients. |
| `batch` | Wrap `CHATHISTORY` playback and netsplit/join bursts in `BATCH` blocks. |
| `chathistory` / `draft/chathistory` | Serve `LATEST`, `BEFORE`, `AFTER`, `BETWEEN`, `AROUND`, `TARGETS` directly from `StorageBackend`. |
| `draft/read-marker` (`MARKREAD`) | Sync read positions bidirectionally across 3rd-party clients, `crusty-tui`, and upstream servers. |
| `message-tags`, `msgid` | Preserve upstream `msgid` or synthesize deterministic storage `msgid` for dedup/replay. |
| `multi-prefix`, `away-notify`, `account-notify`, `account-tag`, `extended-join`, `cap-notify`, `labeled-response` | Mirror upstream state accurately to attached clients. |

## Client Attach & Playback Flow

1. Client connects, completes `CAP` negotiation + auth, and finishes registration (`001`–`005` synthesized from upstream `ServerCapabilities`).
2. Bouncer replays current upstream state:
   - Current nick & user modes.
   - Synthetic `JOIN`, `RPL_TOPIC` (`332`), `RPL_NAMREPLY` (`353`) + `RPL_ENDOFNAMES` (`366`) for every joined channel.
3. **History Playback:**
   - If client negotiated `chathistory`: client pulls on demand (or receives configured `auto_replay_lines` wrapped in `chathistory` batch).
   - If legacy client (no `chathistory`): bouncer replays last N lines (or messages since last `read_marker`) on attach.
4. **Multi-Client Sync:**
   - Outbound `PRIVMSG`/`NOTICE` from any bouncer client or `crusty-tui` is sent once to upstream; on upstream `echo-message` (or immediate local synthesis if upstream lacks `echo-message`), it fans out to all *other* attached clients.
   - `JOIN` / `PART` / `NICK` / `AWAY` actions from one client synchronize across all attached clients for that network.
   - Client `QUIT` detaches only the bouncer session — upstream IRC connection stays alive.

## Isolation Invariant

- `crusty-bouncer` MUST interact with upstream networks exclusively via daemon command channels, `EventBus`, and `StorageBackend` — never holding raw upstream sockets directly.
