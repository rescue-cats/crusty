---
id: adr-0002
title: ADR-0002 — IPC-First Bot SDK & Zero Embedded VMs
summary: Supersedes ADR-0001 by standardizing on an IPC-first external Python SDK (sdk/python/) and scoped daemon auth instead of embedding scripting VMs in crustyd or crusty-tui.
status: active
scope: [crusty-ipc, crusty-daemon, sdk-python]
depends_on: [architecture, ipc-protocol, daemon, bots]
---

# ADR-0002: IPC-First Bot SDK & Zero Embedded VMs

**Supersedes:** [ADR-0001](0001-deferred-scripting.md)

## Context

Crusty's strict client/daemon split exposes all IRC state, history, and events over a versioned NDJSON JSON-RPC 2.0 protocol (`crusty-ipc`). We evaluated three runtime-scripting approaches for bots and customization:

1. **Embedded VM in `crustyd` / `crusty-tui`** (e.g., Lua 5.4 via `mlua` or Rhai): adds C toolchain/sandboxing complexity, crash blast radius inside `crustyd`, and duplicates what external runtimes already provide.
2. **Dedicated Rust companion VM (`crusty-bot`) + external SDKs**: duplicates API surface, docs, and maintenance across two scripting ecosystems.
3. **IPC-first external SDK (chosen)**: keep `crustyd` and `crusty-tui` lean, declarative, and statically compiled; provide one official, runtime-evaluated Python 3 SDK over `crusty-ipc`.

## Decision

1. **No embedded scripting VM** in `crustyd` or `crusty-tui`.
   - `crusty-tui` remains declarative via `tui.toml`; users needing custom UI behavior can build alternative clients directly on `crusty-ipc`.
   - `crustyd` remains a minimal static `musl` binary (`distroless/static` runtime image) with zero C-VM or sandbox escape surface.
2. **Official Python 3 SDK (`sdk/python/`):**
   - Monorepo package `crusty-sdk` (`import crusty`), targeting Python `>=3.11` with **zero mandatory runtime dependencies** (stdlib `asyncio`, `ssl`, `json`, `dataclasses`).
   - Pure library (no fragile built-in hot-reload runner): Layer 1 `CrustyClient` + Layer 2 `Bot` (`@bot.on`, `@bot.command`, `@bot.match`, `@bot.every`, `Context`, echo-loop protection, exception isolation, and account/mask/prefix guards).
3. **First-class bot support in `crusty-ipc` `1.1` and `crustyd`:**
   - Additive `crusty-ipc` `1.1` additions: `sender_mask` & `account` on message/channel events, `channel.kick` & `channel.invite` RPCs, and `targets` & `ignore_echo` on `SubscriptionFilter`.
   - Least-privilege scoped IPC clients (`[[ipc.clients]]`) in `daemon.toml` with role presets (`admin`, `bot`, `readonly`) and per-client network/target/method overrides.

## Consequences

- **Positive:** Single bot ecosystem to maintain; full Python stdlib + PyPI available to bot authors; true OS/container process isolation from `crustyd`; every IPC improvement benefits `crusty-tui`, bots, and 3rd-party frontends alike.
- **Tradeoff:** Bots run as separate processes/containers alongside `crustyd` (sharing the Unix socket or connecting over TLS TCP) rather than inside a single `crustyd` binary.
