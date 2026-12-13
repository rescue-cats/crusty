---
id: ipc-protocol
title: IPC Protocol Specification (crusty-ipc)
summary: NDJSON JSON-RPC 2.0 wire protocol, transports, authentication, RPC methods, and push event stream between crustyd and clients.
status: active
scope: [crusty-ipc, crusty-daemon, crusty-tui]
depends_on: [architecture]
---

# IPC Protocol Specification (`crusty-ipc`)

All communication between `crustyd` and any client (`crusty-tui`, `crusty ctl`, external bots/scripts) uses **newline-delimited JSON (NDJSON)** carrying **JSON-RPC 2.0** messages.

## Transports

| Transport | Use Case | Security |
| :--- | :--- | :--- |
| **Unix Domain Socket** (default) | Local `crusty-tui`, `crusty ctl`, local bots | File permissions `0600` in `$XDG_RUNTIME_DIR/crusty/crustyd.sock`. |
| **TLS over TCP** (optional) | Remote TUI attach / remote bots | TLS 1.3 (`rustls`) + bearer token auth (`session.hello`). Disabled by default. |
| **In-Memory Channel** (`tokio::io::duplex`) | Embedded / unit tests / optional in-process standalone | Process-private. |

- Maximum frame size: 1 MiB per NDJSON line (configurable ceiling).

## Wire Envelope

- **Request** (client → daemon):
  `{"jsonrpc":"2.0","id":1,"method":"message.send","params":{"network":"libera","target":"#rust","text":"hello"}}`
- **Response** (daemon → client):
  `{"jsonrpc":"2.0","id":1,"result":{"msgid":"abc123"}}`
  or `{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"network_not_connected","data":{...}}}`
- **Push Notification / Event** (daemon → client, no `id`):
  `{"jsonrpc":"2.0","method":"event","params":{"seq":42,"ts":"2026-12-11T18:00:00Z","kind":"message.received","data":{...}}}`

## Session Handshake & Filtering

1. Client MUST send `session.hello` first:
   - `protocol_version`: semver major/minor (e.g., `"1.1"`).
   - `client_name`: `"crusty-tui"` | `"crusty-ctl"` | custom bot name.
   - `token`: required for TLS TCP; optional for Unix socket (unless `ipc.require_token_on_unix = true`; presenting a scoped `[[ipc.clients]]` token on Unix socket activates that client's scope).
   - `subscriptions`: optional filter (`networks`, `event_kinds`, `targets`, `ignore_echo`) so bots only receive relevant events.
2. Daemon replies with `server_version`, `protocol_version`, `session_id`, and `last_seq`.

## Core RPC Methods

| Namespace | Methods | Purpose |
| :--- | :--- | :--- |
| `session.*` | `session.hello`, `session.ping`, `session.subscribe`, `session.detach` | Handshake, keepalive, update event filters, graceful disconnect. |
| `daemon.*` | `daemon.status`, `daemon.reload`, `daemon.shutdown` | Health/uptime, reload `daemon.toml`, clean stop. |
| `network.*` | `network.list`, `network.connect`, `network.disconnect`, `network.add`, `network.remove` | Manage IRC network connections & state snapshot. |
| `channel.*` | `channel.list`, `channel.join`, `channel.part`, `channel.topic`, `channel.names`, `channel.mode`, `channel.kick`, `channel.invite` | Channel lifecycle, moderation, and metadata. |
| `message.*` | `message.send`, `message.notice`, `message.action`, `message.ctcp`, `message.raw` | Send messages/CTCP or raw IRC line (if permitted). |
| `history.*` | `history.fetch`, `history.search`, `history.mark_read` | Paginated backlog query (cursor by `id`/`ts`), FTS5 search, update read-marker. |
| `nick.*` | `nick.change`, `nick.whois`, `nick.away` | User identity & presence actions. |

## Push Event Stream (`method: "event"`)

Every event carries a monotonically increasing `seq` (per daemon run) and UTC RFC 3339 `ts`:

- `network.state_changed` — connection phase transitions, nick changes, `ISUPPORT`/caps ready.
- `channel.joined` / `channel.parted` / `channel.kicked` (include optional `sender_mask` and `account` when available) / `channel.topic` / `channel.mode` / `channel.names_updated`.
- `message.received` — `PRIVMSG`, `NOTICE`, `ACTION` (includes `network`, `target`, `sender`, `sender_mask`, `account`, `text`, `msgid`, `server_time`, `tags`, `is_highlight`, `is_echo`).
- `user.nick` / `user.quit` / `user.away` / `user.account`.
- `read_marker.updated` — synced across TUI, bouncer clients, and server `draft/read-marker`.
- `server.reply` — formatted IRC server numeric replies (`WHOIS`, `AWAY`, channel modes/banlist, MOTD/LUSERS, errors), `INVITE`, `ERROR`, and IRCv3 standard replies (`FAIL`/`WARN`/`NOTE`).
- `stream.lagged` — emitted when a slow subscriber dropped events (`dropped_count`); client should resync via `network.list` / `history.fetch`.

## Standard Error Codes

| Code | Meaning |
| :--- | :--- |
| `-32600`..`-32603` | Standard JSON-RPC 2.0 errors (invalid request, method not found, invalid params, internal). |
| `-32000` | `unauthorized` / invalid token or missing `session.hello`. |
| `-32001` | `network_not_found` or `network_not_connected`. |
| `-32002` | `rate_limited` / outbound queue full. |
| `-32003` | `storage_error` / query failed. |
| `-32004` | `version_mismatch` / incompatible `protocol_version`. |
| `-32005` | `forbidden` / authenticated client attempted an RPC outside its `[[ipc.clients]]` policy. |
