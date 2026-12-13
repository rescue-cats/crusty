---
id: versioning
title: Code Versioning, Git Workflow & Release Strategy
summary: Trunk-based Git flow, Conventional Commits, unified workspace SemVer, IPC/DB compatibility policies, and tag-driven releases.
status: active
scope: [all, workspace]
depends_on: [architecture, ipc-protocol, storage, testing]
---

# Code Versioning, Git Workflow & Release Strategy

## Git Branching & Merge Model

- **Trunk-based development:** `main` is always green and releasable.
- **Short-lived branches:** Branch from `main` using prefixes `feat/<slug>`, `fix/<slug>`, `docs/<slug>`, `refactor/<slug>`, `test/<slug>`, `chore/<slug>`.
- **Merge strategy:** Squash-merge (or rebase-merge for clean multi-commit series) into `main` only after all CI gates in [testing.md](testing.md) pass.

## Commit Convention (Conventional Commits)

Format: `<type>(<scope>): <imperative summary>` (add `!` or `BREAKING CHANGE:` footer for breaking changes).

- **Types:** `feat`, `fix`, `docs`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `revert`.
- **Scopes:** Match workspace crates or domains: `core`, `ipc`, `storage`, `daemon`, `tui`, `sdk`, `config`, `docker`, `deps`, `release` (omit scope for repo-wide changes).
- Examples:
  - `feat(core): negotiate IRCv3 chathistory and read-marker caps`
  - `fix(bouncer): preserve upstream msgid on echo-message fanout`
  - `feat(ipc)!: require protocol_version 2.0 in session.hello`

## Versioning Policies

### 1. Workspace & Crate Versions (Unified SemVer)

- All 5 workspace crates share a single `[workspace.package].version` in root `Cargo.toml`, starting at `0.1.0`.
- **Pre-1.0 (`0.x.y`):** `MINOR` (`0.x.0`) may include breaking changes (documented in changelog); `PATCH` (`0.x.y`) is backwards-compatible fixes only.
- **Post-1.0 (`X.Y.Z`):** Strict SemVer (`MAJOR` breaking, `MINOR` additive, `PATCH` fixes).

### 2. IPC Wire Protocol (`crusty-ipc`)

- Versioned independently via `protocol_version = "MAJOR.MINOR"` exchanged in `session.hello`.
- **`MINOR` bump:** Backwards-compatible additions (new RPC methods, optional fields, new push event kinds). Clients MUST ignore unknown fields/event kinds.
- **`MAJOR` bump:** Breaking wire/method/envelope changes. `crustyd` returns JSON-RPC `-32004` (`version_mismatch`) on incompatible `MAJOR`.

### 3. SQLite Schema Migrations (`crusty-storage`)

- Strictly forward-only monotonic integer files (`0001_init.sql`, `0002_...sql`) embedded in `crusty-storage`.
- **NEVER edit or delete** an already-released migration file; always add a new migration.
- Breaking schema changes require a safe migration path or explicit major-version backup notice.

## Release & Distribution Pipeline

Releases are **tag-driven** (`vX.Y.Z` annotated Git tag on `main`):

1. **Changelog:** Generated automatically from Conventional Commits via `git-cliff` into `CHANGELOG.md`.
2. **Release Artifacts:**
   - Static Linux musl binaries (`crustyd`, `crusty`) for `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` + `SHA256SUMS`.
   - Minimal multi-arch OCI image for `crustyd` (`linux/amd64`, `linux/arm64`, non-root `scratch`/distroless base) for headless logger/bouncer/bot deployment.
3. **Verification:** Release workflow runs full Rust test gates, Python SDK integration tests, and the E2E Ergo suite before publishing tags/artifacts.
