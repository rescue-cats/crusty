---
id: protocol-irc
title: IRC & IRCv3 Protocol Specification
summary: Wire parser, IRCv3 capabilities, SASL auth, TLS/SOCKS5 transport, CTCP, flood control, and deferred features for crusty-core.
status: active
scope: [crusty-core]
depends_on: [architecture]
---

# IRC & IRCv3 Protocol Specification (`crusty-core`)

Targets **Modern IRC** (`modern.ircdocs.horse`) + **IRCv3** specifications.

## Wire Format & Parser

- Zero-copy or low-allocation parser for RFC 1459 / IRCv3 message grammar:
  `[@tags ] [:prefix ] <command> [params...] [:trailing]\r\n`
- Line length: support up to 512 bytes (classic) + 8191 bytes IRCv3 client/server tags; enforce safe upper bounds on incoming buffers to prevent OOM.
- Strict UTF-8 primary decode with lossy fallback (`String::from_utf8_lossy`) for legacy non-UTF-8 networks.
- Typed `Message`, `Command`, `Prefix` (`Nick!User@Host` | `Server`), and `Tags` (`BTreeMap<String, Option<String>>`) with proper IRCv3 tag escaping/unescaping (`\:`, `\s`, `\\`, `\r`, `\n`).

## Transport & Connection Lifecycle

- **TLS:** `rustls` (TLS 1.2/1.3, WebPKI + system roots, optional client certificate for mTLS / SASL `EXTERNAL`, optional pinned SHA-256 fingerprint for self-signed servers).
- **Proxy:** SOCKS5 (with remote DNS resolution for Tor/privacy) configurable per network.
- **Reconnect:** Exponential backoff with jitter (e.g., 2s base, 300s cap, reset after stable registration). Distinguish fatal auth errors from transient network drops.
- **Keepalive:** Idle `PING` / `PONG` watchdog with configurable timeout (45s idle / 15s pong default), outbound-stale probing, and wall-clock (`SystemTime`) jump detection for OS suspend/resume; disconnect and trigger reconnect on missed `PONG`.
- **Flood Control:** Per-connection token-bucket / leaky-bucket outbound send queue with priority tiers:
  1. Control (`PONG`, `QUIT`, `CAP`, `AUTHENTICATE`)
  2. Interactive (`PRIVMSG`, `NOTICE`, `JOIN`, `PART`)
  3. Background / bulk (`WHO`, `MODE`, `CHATHISTORY`, bot traffic)

## IRCv3 Capabilities (Core Scope)

Negotiated via `CAP LS 302` → `CAP REQ` → `CAP END`:

| Category | Capabilities |
| :--- | :--- |
| **Session & Auth** | `sasl` (`PLAIN`, `EXTERNAL`, `SCRAM-SHA-256`), `cap-notify`, `account-notify`, `account-tag`, `extended-join`, `away-notify`, `setname`, `multi-prefix` |
| **Messaging & Sync** | `message-tags`, `server-time`, `echo-message`, `msgid`, `batch`, `labeled-response`, `standard-replies` |
| **History & Read State** | `draft/chathistory` / `chathistory`, `draft/event-playback`, `draft/read-marker` |
| **Optional / Nice-to-have** | `invite-notify`, `chghost`, `userhost-in-names`, `utf8only`, `bot` |

- Parse `RPL_ISUPPORT` (`005`) tokens (`PREFIX`, `CHANTYPES`, `CHANMODES`, `CASEMAPPING`, `NETWORK`, `LINELEN`, `TARGMAX`, `WHOX`) into a per-connection `ServerCapabilities` struct.
- Respect `CASEMAPPING` (`rfc1459`, `ascii`, `rfc1459-strict`) for nick and channel equality.

## CTCP (Core Scope)

- Framed as `\x01<TAG>[ <PARAMS>]\x01` inside `PRIVMSG` (request) / `NOTICE` (reply).
- Built-in support: `ACTION` (`/me`), `VERSION`, `PING`, `TIME`, `CLIENTINFO`.
- Rate-limit automated CTCP replies (and allow disabling replies per network in `daemon.toml`).

## Per-Network State Machine (`crusty-core`)

Maintains canonical in-memory state per network (pure data, no I/O coupling):
- Connection phase: `Disconnected` → `Connecting` → `NegotiatingCaps` → `Authenticating` → `Registering` → `Registered` → `Reconnecting`.
- Current nick, user modes, `ISUPPORT`, active IRCv3 caps.
- Joined channels: topic (+ setter/timestamp), modes, member map (`nick -> prefixes, account, away, realname`), pending `BATCH` accumulators.

## Explicitly Deferred (Out of Core Scope)

- **DCC** (file transfers, direct chat) — deferred to M6.
- **Client-to-client E2EE** (OTR / FiSH) — deferred to M6.
- **STS** (Strict Transport Security cache persistence) — optional follow-up after M1.
