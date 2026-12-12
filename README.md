# Crusty

Modular Rust IRC client with a strict client/daemon split:
- **`crustyd`**: headless background daemon (IRC/IRCv3 connections, SQLite + FTS5 history, flat-file logging, IPC host).
- **`crusty`**: `ratatui` TUI & CLI control client (auto-spawns an ephemeral `crustyd` when run standalone).

## Build Locally (Docker, Release-Only)

All builds and tests run inside Docker containers in release mode (`--release`). No local Rust toolchain is required.

Extract static `crusty` and `crustyd` binaries into `./dist`:

```bash
DOCKER_BUILDKIT=1 docker build --target artifacts --output type=local,dest=./dist .
```

## Configure

Create `~/.config/crusty/daemon.toml` (respects `$XDG_CONFIG_HOME`):

```toml
[networks.libera]
server = "irc.libera.chat"
port = 6697
tls = true
nick = "your_nick"
username = "your_user"
# Optional: omit to advertise the default Crusty WHOIS banner
# realname = "Your Name"
auto_connect = true
channels = ["#rust"]

# Optional: SASL authentication (recommended when supported)
# sasl_mechanism = "PLAIN"
# sasl_username = "your_nick"
# sasl_password = { env = "LIBERA_SASL_PASSWORD" }
# sasl_password = { file = "~/.config/crusty/sasl.pass" }
# sasl_password = { command = ["pass", "show", "irc/libera"] }
```

> Secrets use `{ env = "..." }`, `{ file = "..." }`, or `{ command = [...] }`. Plaintext strings are rejected unless `allow_plaintext_secrets = true` is explicitly set at the top of `daemon.toml`.

History is persisted on disk as one WAL-mode SQLite database per network under `~/.config/crusty/logs/` (`<network>.db`, `<network>.db-wal`, `<network>.db-shm`, respecting `$XDG_CONFIG_HOME` or `[storage] db_dir`).

## Run Locally

**Standalone TUI** (auto-spawns an ephemeral `crustyd` that exits with the TUI):

```bash
PATH="$PWD/dist:$PATH" ./dist/crusty
```

**Persistent daemon + TUI** (keeps connections alive after `/detach` or closing the TUI):

```bash
./dist/crustyd &
./dist/crusty
```

**Headless Docker runtime (`crustyd` only):**

```bash
DOCKER_BUILDKIT=1 docker build --target runtime -t crusty-daemon:local .
docker run --rm -it \
  -v ~/.config/crusty:/home/nonroot/.config/crusty:ro \
  -v ~/.local/share/crusty:/home/nonroot/.local/share/crusty \
  crusty-daemon:local
```

## Quick Reference

- **Commands:** `/help`, `/join`, `/part`, `/msg`, `/notice`, `/query <nick> [msg]`, `/me`, `/nick`, `/names`, `/topic`, `/whois`, `/away`, `/motd [server]`, `/mode`, `/kick`, `/ban`, `/raw`, `/nickserv` (`/ns`), `/chanserv` (`/cs`), `/memoserv` (`/ms`), `/history [N]`, `/search <query>`, `/clear`, `/connect`, `/disconnect`, `/detach`, `/quit`
- **Keys:** `Alt+Left`/`Alt+Right` (switch panes), `Up`/`Down` + `Enter` in nicklist (open DM) or server buffer (collapse/expand network), `Ctrl+N`/`Ctrl+P` (next/prev buffer), `Alt+A` (jump to next unread/mention), `Ctrl+X` then `Ctrl+Y` (close channel/DM), `Ctrl+L` (mark read), `PageUp`/`PageDown` (scroll & lazy-load history), `Tab`/`Shift+Tab` (cycle completions)

## Tests & Quality Gates

```bash
# Release gates: fmt, clippy, workspace tests, crate boundary check, cargo-deny
DOCKER_BUILDKIT=1 docker build --target test -t crusty-test:local .

# Live E2E suite against Dockerized Ergo IRCd
DOCKER_BUILDKIT=1 docker build --target e2e -t crusty-e2e:local .
docker run --rm --network host -e ERGO_ADDR=127.0.0.1:6667 crusty-e2e:local
```

See [docs/index.md](docs/index.md) for architecture, protocol, IPC, storage, and configuration specs.
