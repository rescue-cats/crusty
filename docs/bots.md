---
id: bots
title: Bot Architecture & Python SDK (crusty-sdk)
summary: IPC-first bot hosting model, scoped daemon client roles, and the zero-dependency Python 3 asyncio SDK under sdk/python/.
status: active
scope: [crusty-ipc, crusty-daemon, sdk-python]
depends_on: [architecture, ipc-protocol, config, adr-0002]
---

# Bot Architecture & Python SDK (`crusty-sdk`)

Crusty hosts bots **out-of-process over `crusty-ipc`** (see [ADR-0002](adr/0002-ipc-bot-sdk.md)). `crustyd` owns IRC sockets, TLS/SASL, reconnects, and SQLite logs; bots connect as scoped NDJSON JSON-RPC 2.0 clients over Unix socket or TLS 1.3 TCP.

## Topology

```text
  my_bot.py (crusty-sdk) ──(Unix socket / TLS 1.3 NDJSON)──► [ crustyd ] ──► IRC Networks
  crusty-tui             ──(Unix socket / TLS 1.3 NDJSON)──► [ crustyd ]
```

- **Process isolation:** Uncaught exceptions, OOMs, or restarts in a bot never drop `crustyd`'s IRC connections.
- **Language-agnostic wire contract:** Any language can speak `crusty-ipc` directly; `sdk/python/` is the official, batteries-included runtime-evaluated SDK.

## Scoped Bot Authorization (`[[ipc.clients]]`)

Configure least-privilege tokens in `daemon.toml` so bots cannot call destructive daemon RPCs or access unrelated networks/DMs:

| Role | Default Allowed RPCs | Blocked by Default |
| :--- | :--- | :--- |
| `admin` | All RPC methods across all networks and targets. | None (still obeys global `ipc.allow_raw_commands`). |
| `bot` | `session.*`, `network.list`, `channel.*`, `message.send/notice/action/ctcp`, `nick.whois`, `nick.away`. | `daemon.*`, `network.add/remove/connect/disconnect`, `nick.change`, `history.*` (unless `allow_history = true`), `message.raw` (unless `allow_raw = true`). |
| `readonly` | `session.*`, `network.list`, `channel.list`, `channel.names`, `history.fetch/search` (if `allow_history = true`). | All write/send/control RPCs. |

- **Overrides:** Optional `networks`, `targets`, `allow_history`, `allow_raw`, `allow_methods`, and `deny_methods` (`deny_methods` always wins; supports trailing `*` prefix globs like `channel.*`).
- **Event filtering:** Scoped `networks` and `targets` are enforced server-side on push events *in addition* to the client's `SubscriptionFilter`.
- **Unix socket vs. TLS:** TLS TCP always requires a valid token. Local `0600` Unix sockets default to tokenless `admin` unless the client sends a scoped token or `ipc.require_token_on_unix = true` is set.
- **Error code:** Authenticated requests outside the session's policy return JSON-RPC `-32005` (`forbidden`).

## Python SDK (`sdk/python/`)

- **Package:** `crusty-sdk` (`import crusty`), Python `>=3.11`, **zero runtime dependencies** (stdlib `asyncio`, `ssl`, `json`, `dataclasses`).
- **Pure library:** Users write and run normal Python scripts (`python my_bot.py`) and compose modules/libraries freely (`sqlite3`, `httpx`, etc.).

### Layer 1: `CrustyClient`

Low-level async JSON-RPC 2.0 client over Unix socket (`unix://...`) or TLS TCP (`tls://host:port`):
- **Endpoint resolution:** Explicit `endpoint` → `$CRUSTY_SOCKET` → `$XDG_RUNTIME_DIR/crusty/crustyd.sock` → `/tmp/crusty-$UID/crustyd.sock`. Token defaults to `$CRUSTY_IPC_TOKEN`.
- **Multiplexing:** Concurrent in-flight RPC calls correlated by JSON-RPC `id` while streaming push `event` notifications to an async queue.
- **Typed RPCs:** `daemon_status`, `network_list`, `channel_list/join/part/topic/names/mode/kick/invite`, `send_message/notice/action/ctcp/raw`, `history_fetch/search/mark_read`, `nick_change/whois/away`, `subscribe`, `ping`, `detach`.
- **Resilience:** Automatic reconnect with exponential backoff + jitter, automatic re-`session.hello` & re-subscription, and `stream.lagged` surfacing.

### Layer 2: `Bot`

Ergonomic decorator API built on `CrustyClient`:

| Decorator / Helper | Behavior |
| :--- | :--- |
| `@bot.on(event_kind)` | Subscribe to any `crusty-ipc` event (`"message.received"`, `"channel.joined"`, `"connected"`, `"disconnected"`, `"stream.lagged"`, etc.). |
| `@bot.command(name, ...)` | Match prefixed commands (default `!`, configurable `prefixes` or nick-addressed) on `message.received`; auto-parses `ctx.args` and registers `!help`. |
| `@bot.match(pattern, ...)` | Match `message.received` text against a regex (`ctx.match` holds `re.Match`). |
| `@bot.every(seconds)` | Run an async periodic task while connected (cleanly cancelled on shutdown). |
| `Context` (`ctx`) | Passed to handlers: `event`, `bot`, `client`, `network`, `target`, `sender`, `sender_mask`, `account`, `text`, `args`, `match`, plus `await ctx.reply(...)`, `ctx.notice(...)`, `ctx.action(...)`, `ctx.kick(...)`. |
| Auth guards | `@require_account(...)`, `@require_mask(...)`, `@require_channel_prefix("@")` decorators using `sender_mask`, `account`, and `channel.names`. |

- **Loop protection:** `Bot` sets `ignore_echo = True` by default (opt out via `ignore_echo=False`) so bots never trigger on their own messages.
- **Exception isolation:** Handler errors are logged with tracebacks and never crash the event loop or drop the IPC session.

## Containerized Development & Testing

All SDK unit tests and live `crustyd` integration tests run inside Docker (never host Python/Cargo):

```sh
# Run Python SDK unit tests
DOCKER_BUILDKIT=1 docker build --target test -f sdk/python/Dockerfile sdk/python

# Build release crustyd binary and run live Python SDK <-> crustyd integration tests
DOCKER_BUILDKIT=1 docker build --target artifacts -t crusty-artifacts:local .
DOCKER_BUILDKIT=1 docker build --target integration -f sdk/python/Dockerfile sdk/python
```
