# Crusty

Modular Rust IRC client with a strict client/daemon split:
- **`crustyd`**: headless background daemon (IRC/IRCv3 connections, per-network SQLite + FTS5 history, flat-file logging, IPC & bot host; zero TUI deps).
- **`crusty`**: `ratatui` TUI & CLI control client (`ctl`, `attach`). Connects strictly over `crusty-ipc` and auto-spawns a local ephemeral `crustyd` when run standalone.
- **`sdk/python/`**: official zero-dependency Python 3 SDK for external bots and automation over `crusty-ipc`.

## Build Locally (Docker, Release-Only)

All builds and tests run inside Docker containers in release mode (`--release`). No local Rust toolchain is required.

Extract static musl `crusty` and `crustyd` binaries into `./dist`:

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

History is persisted on disk as one WAL-mode SQLite database per network under `~/.config/crusty/logs/` (`<network>.db`, respecting `$XDG_CONFIG_HOME` or `[storage] db_dir`).

## Run Locally

**Standalone TUI** (auto-spawns an ephemeral `crustyd` that exits with the TUI):

```bash
PATH="$PWD/dist:$PATH" ./dist/crusty
```

**Persistent local daemon + TUI** (keeps connections alive after `/detach` or closing the TUI):

```bash
./dist/crustyd &
./dist/crusty
```

**CLI control (`crusty ctl`):**

```bash
./dist/crusty ctl status
./dist/crusty ctl send libera '#rust' 'hello from cli'
./dist/crusty ctl reload
```

## Remote Always-On `crustyd` (TLS 1.3 Bouncer Mode)

Run `crustyd` 24/7 on a VPS/server/NAS so your laptop can sleep without dropping IRC connections — `crusty` automatically reconnects and catches up on missed messages on wake.

See **[docs/deploy.md](docs/deploy.md)** for full cert/pin generation, `systemd` ([contrib/systemd/crustyd.service](contrib/systemd/crustyd.service)), and Docker Compose ([contrib/docker/docker-compose.yml](contrib/docker/docker-compose.yml)) setup.

**Server (`daemon.toml`):**
```toml
[ipc]
tls_listen = "0.0.0.0:6699"
tls_cert = "/path/to/fullchain.pem"
tls_key = "/path/to/privkey.pem"
auth_token = { file = "/path/to/ipc.token" }
```

**Client (`~/.config/crusty/tui.toml`):**
```toml
[connection]
endpoint = "tls://irc.example.com:6699"
token = { file = "~/.config/crusty/ipc.token" }
# Optional: pin SHA-256 fingerprint for self-signed certs
# tls_pinned_sha256 = ["<64-hex-sha256>"]
```

**Headless Docker runtime (`crustyd` only):**

```bash
DOCKER_BUILDKIT=1 docker build --target runtime -t crusty-daemon:local .
docker run --rm -it \
  -v ~/.config/crusty:/home/nonroot/.config/crusty:ro \
  -v ~/.local/share/crusty:/home/nonroot/.local/share/crusty \
  crusty-daemon:local
```

## Bots & Automation (`sdk/python/`)

External bots connect over `crusty-ipc` using least-privilege `[[ipc.clients]]` tokens (see [docs/bots.md](docs/bots.md) and [sdk/python/README.md](sdk/python/README.md)):

```bash
# Offline Python SDK unit tests
DOCKER_BUILDKIT=1 docker build --target test -f sdk/python/Dockerfile sdk/python

# Live integration tests against static release crustyd
DOCKER_BUILDKIT=1 docker build --target artifacts -t crusty-artifacts:local .
DOCKER_BUILDKIT=1 docker build --target integration -f sdk/python/Dockerfile sdk/python
```

## TUI Quick Reference

- **Commands:** `/help`, `/join`, `/part`, `/msg`, `/notice`, `/query <nick> [msg]`, `/me`, `/nick`, `/names`, `/topic`, `/whois`, `/away`, `/motd [server]`, `/mode`, `/kick`, `/ban`, `/raw`, `/nickserv` (`/ns`), `/chanserv` (`/cs`), `/memoserv` (`/ms`), `/history [N]`, `/search <query>`, `/ignore [nick|mask]`, `/unignore <nick|mask>`, `/clear`, `/mouse [on|off]`, `/connect`, `/disconnect`, `/detach`, `/quit`
- **Keys:** `Alt+Left`/`Alt+Right` (switch panes), `Up`/`Down` + `Enter` in nicklist (open DM) or server buffer (collapse/expand network), `Ctrl+N`/`Ctrl+P` (next/prev buffer), `Alt+A` (jump to next unread/mention), `Ctrl+X` then `Ctrl+Y` (close channel/DM), `Ctrl+L` (mark read), `PageUp`/`PageDown` (scroll & lazy-load history), `Tab`/`Shift+Tab` (cycle completions)

## Tests & Quality Gates

```bash
# Release gates: fmt, clippy, workspace tests, crate boundary check, cargo-deny
DOCKER_BUILDKIT=1 docker build --target test -t crusty-test:local .

# Live E2E suite against Dockerized Ergo IRCd
DOCKER_BUILDKIT=1 docker build --target e2e -t crusty-e2e:local .
docker run --rm --network host -e ERGO_ADDR=127.0.0.1:6667 crusty-e2e:local
```

See [docs/index.md](docs/index.md) for architecture, protocol, IPC, storage, bot SDK, configuration, and roadmap specs.
