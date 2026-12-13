---
id: testing
title: Testing & Quality Gates Specification
summary: Layered test pyramid (unit, proptest/fuzz, mock IRCd, TUI snapshots, Dockerized Ergo E2E) and strict containerized CI gates.
status: active
scope: [all, workspace]
depends_on: [architecture, protocol-irc, ipc-protocol, bouncer, tui]
---

# Testing & Quality Gates Specification

All builds, tests, lints, and audits MUST execute inside Docker containers (`--target test` or dedicated CI stages) in **`--release` mode only** — never rely on host toolchains and **never build in debug mode**.

## Layered Test Pyramid

| Layer | Target Crates | Tools / Approach | Runs On |
| :--- | :--- | :--- | :--- |
| **1. Unit Tests** | All crates | `cargo test --release --lib` — pure parser, state machine, `CASEMAPPING`, flood queue, JSON-RPC framing, config/secret resolution, SQLite queries (in-memory `:memory:` DB). | Every PR / local test |
| **2. Property & Fuzz Tests** | `crusty-core`, `crusty-ipc` | `proptest` round-trip invariants (parse → serialize → parse) on IRCv3 tags/messages and NDJSON frames; `cargo-fuzz` corpus for untrusted network input (no panics, bounded memory). | `proptest` on every PR; `cargo-fuzz` scheduled/manual |
| **3. Integration (Mock IRCd & IPC)** | `crusty-core`, `crusty-daemon`, `crusty-ipc`, `crusty-tui` | Deterministic in-memory mock IRCv3 server over `tokio::io::duplex` / loopback TCP. Verifies `CAP LS 302`, SASL, reconnect backoff, `EventBus` fan-out, SQLite persistence, flat-file `LogSink`, and IPC RPCs (Unix + TLS 1.3). | Every PR |
| **4. TUI Snapshot & Interaction** | `crusty-tui` | `ratatui::backend::TestBackend` + `insta` snapshot tests against a mock `crusty-ipc` server (`tokio::io::duplex`). Verifies 3-pane rendering, resize/nicklist auto-hide, keybinding `Action` dispatch, slash commands, and tab completion. | Every PR |
| **5. Python Bot SDK** | `sdk/python/` | `sdk/python/Dockerfile` (`test` offline unit tests + `integration` live tests against static release `crustyd` binary). | Every PR / release |
| **6. Live IRCd E2E** | `crusty-core`, `crustyd` | Ephemeral Dockerized **Ergo** IRCd (`ghcr.io/ergochat/ergo`) in CI service. Tests real IRCv3 caps, history replay, reconnect, and persistence against a live server. | Separate CI job / pre-release |

## Strict PR Quality Gates (All Required)

Every PR to `main` MUST pass all gates inside Docker (`DOCKER_BUILDKIT=1`). Workflows MUST NOT trigger on direct pushes to `main`:

1. **Formatting:** `cargo fmt --all -- --check`
2. **Linting:** `cargo clippy --release --workspace --all-targets --all-features -- -D warnings`
3. **Tests:** `cargo test --release --workspace` (unit + `proptest` + mock-IRCd integration + `insta` snapshots)
4. **Crate-Boundary Audit:** Automated `cargo tree` check verifying:
   - `crusty-tui` MUST NOT transitively depend on `crusty-core`, `crusty-storage`, `crusty-bouncer`, `crusty-daemon`, or `rusqlite`.
   - `crusty-daemon` (`crustyd`) MUST NOT transitively depend on `ratatui` or `crossterm`.
5. **Supply-Chain & License Audit:** `cargo deny check` (advisories/CVEs, license allowlist, banned crates, duplicate checks).
6. **Python SDK Suite:** `sdk/python/Dockerfile` `--target test` and `--target integration` against the release `crustyd` artifact.

## Test Hygiene Rules

- **Zero external network calls** in `cargo test --release --workspace`; all network tests use `tokio::io::duplex` or loopback mocks.
- **Deterministic clocks & paths:** Inject clock/timestamp providers where needed; use `tempfile::TempDir` for SQLite, `LogSink`, and Unix socket tests.
- **Snapshot discipline:** `insta` snapshot diffs MUST be reviewed explicitly (`cargo insta review`); never blind-accept failing snapshots.
- **Regression tests mandatory:** Every bug fix in parser, state machine, IPC, storage, or bouncer MUST include a failing-before-fix test.
