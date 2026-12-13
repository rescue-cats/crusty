---
id: index
title: Documentation Index
summary: Token-optimized catalog of all crusty specification docs and ADRs with scope tags and dependencies.
status: active
scope: [all]
depends_on: []
---

# Documentation Index

Load only the documents whose `scope` matches your current task. Check frontmatter (`head -n 10`) before reading full files.

## Core Specifications

| ID | File | Scope | Depends On | Summary |
| :--- | :--- | :--- | :--- | :--- |
| `architecture` | [architecture.md](architecture.md) | `workspace`, `all` | — | Cargo workspace crates, dependency DAG, binary packaging, boundary invariants. |
| `protocol-irc` | [protocol-irc.md](protocol-irc.md) | `crusty-core` | `architecture` | Modern IRC + IRCv3 protocol, state machine, caps, SASL, TLS, CTCP, flood control. |
| `ipc-protocol` | [ipc-protocol.md](ipc-protocol.md) | `crusty-ipc` | `architecture` | NDJSON JSON-RPC 2.0 wire spec, transports (Unix/TLS/mem), RPC methods, push events. |
| `daemon` | [daemon.md](daemon.md) | `crusty-daemon` | `architecture`, `protocol-irc`, `ipc-protocol`, `storage` | `crustyd` runtime, network manager, event bus, logger/bot/bouncer hosting. |
| `bouncer` | [bouncer.md](bouncer.md) | `crusty-bouncer` *(deferred)* | `architecture`, `protocol-irc`, `daemon`, `storage` | *(Post-1.0 / Deferred)* IRCv3 server listener for 3rd-party clients, multi-client sync, `chathistory` & read-markers. |
| `storage` | [storage.md](storage.md) | `crusty-storage` | `architecture` | SQLite + FTS5 schema, `StorageBackend` trait, pluggable flat-file `LogSink` (text/JSONL). |
| `tui` | [tui.md](tui.md) | `crusty-tui` | `architecture`, `ipc-protocol`, `config` | `ratatui` + `crossterm` 3-pane UI, commands, keybindings, themes, standalone auto-spawn. |
| `config` | [config.md](config.md) | `crusty-daemon`, `crusty-tui` | `architecture` | XDG layout, `daemon.toml` & `tui.toml` schemas, secret providers, CLI flags. |
| `deploy` | [deploy.md](deploy.md) | `crusty-daemon`, `crusty-tui`, `docker` | `config`, `daemon`, `ipc-protocol` | Always-on `crustyd` deployment (`systemd`, Docker Compose), TLS 1.3 cert/pin setup, and tagging releases. |
| `bots` | [bots.md](bots.md) | `crusty-ipc`, `crusty-daemon`, `sdk-python` | `architecture`, `ipc-protocol`, `config`, `adr-0002` | IPC-first bot hosting, scoped `[[ipc.clients]]` roles, and zero-dep Python 3 SDK (`sdk/python/`). |
| `testing` | [testing.md](testing.md) | `all`, `workspace` | `architecture`, `protocol-irc`, `ipc-protocol`, `bouncer`, `tui` | Layered test pyramid, mock IRCd, `insta` TUI snapshots, Dockerized Ergo E2E, strict CI gates. |
| `versioning` | [versioning.md](versioning.md) | `all`, `workspace` | `architecture`, `ipc-protocol`, `storage`, `testing` | Trunk-based Git flow, Conventional Commits, unified SemVer, IPC/DB compatibility, tag-driven releases. |
| `roadmap` | [roadmap.md](roadmap.md) | `all` | `architecture` | Phased delivery milestones (M0–M6) and explicit deferred feature boundaries. |

## Architecture Decision Records (ADRs)

| ID | File | Status | Summary |
| :--- | :--- | :--- | :--- |
| `adr-0001` | [adr/0001-deferred-scripting.md](adr/0001-deferred-scripting.md) | `deprecated` | Original deferred-scripting decision; superseded by ADR-0002. |
| `adr-0002` | [adr/0002-ipc-bot-sdk.md](adr/0002-ipc-bot-sdk.md) | `active` | IPC-first external Python SDK (`sdk/python/`) and zero embedded VMs in `crustyd`/`crusty-tui`. |

## Frontmatter Contract

```yaml
---
id: <unique-slug>
title: <short title>
summary: <single-sentence description for routing>
status: active | active | deferred | deprecated
scope: [<crate-or-domain>, ...]
depends_on: [<doc-id>, ...]
---
```
