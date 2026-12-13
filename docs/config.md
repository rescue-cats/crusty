---
id: config
title: Configuration, XDG Paths, Secrets & CLI
summary: Split TOML configuration (daemon.toml, tui.toml), XDG Base Directory layout, secret providers, and CLI flags.
status: active
scope: [crusty-daemon, crusty-tui]
depends_on: [architecture]
---

# Configuration, XDG Paths, Secrets & CLI

Configuration is **strictly split** so headless hosts only need `daemon.toml` and remote TUI clients only need `tui.toml`.

## XDG Base Directory Layout

| Purpose | Default Path | Override |
| :--- | :--- | :--- |
| Daemon config | `$XDG_CONFIG_HOME/crusty/daemon.toml` (`~/.config/crusty/daemon.toml`) | `--config` / `CRUSTY_DAEMON_CONFIG` |
| TUI config | `$XDG_CONFIG_HOME/crusty/tui.toml` (`~/.config/crusty/tui.toml`) | `--config` / `CRUSTY_TUI_CONFIG` |
| SQLite DB dir (per-network `<net>.db`) | `$XDG_CONFIG_HOME/crusty/logs/` (`~/.config/crusty/logs/`) | `storage.db_dir` (legacy single-file: `storage.db_path`) |
| Flat-file logs | `$XDG_DATA_HOME/crusty/logs/` | `logging.dir` |
| IPC Unix socket | `$XDG_RUNTIME_DIR/crusty/crustyd.sock` (fallback: `/tmp/crusty-$UID/crustyd.sock`) | `--socket` / `CRUSTY_SOCKET` |
| Daemon PID file | `$XDG_RUNTIME_DIR/crusty/crustyd.pid` | `--pid-file` |

## Secret Providers (No Forced Plaintext)

Any secret field (SASL password, NickServ password, IPC bearer token) accepts a tagged `SecretSource`:

```toml
# Inline env var (recommended for containers/systemd)
sasl_password = { env = "LIBERA_SASL_PASSWORD" }

# Read & trim from a 0600 file
sasl_password = { file = "/run/secrets/libera_pass" }

# Execute external secret manager (stdout trimmed; bounded timeout)
sasl_password = { command = ["pass", "show", "irc/libera"] }
```

Plaintext string literals MAY be rejected or emit a startup warning unless explicitly allowed.

## `daemon.toml` Schema (Summary)

```toml
[ipc]
unix_socket = "$XDG_RUNTIME_DIR/crusty/crustyd.sock"
# tls_listen = "0.0.0.0:6698"
# tls_cert = "..."
# tls_key = "..."
# auth_token = { env = "CRUSTY_IPC_TOKEN" }      # global admin token (required on TLS)
# require_token_on_unix = false                  # set true to enforce tokens on Unix socket too

# Optional least-privilege scoped IPC clients (bots, read-only monitors, etc.):
# [[ipc.clients]]
# name = "greeter-bot"
# token = { env = "GREETER_BOT_TOKEN" }
# role = "bot"                                   # "admin" | "bot" | "readonly"
# networks = ["libera"]                          # optional allowlist
# targets = ["#rust"]                            # optional channel/target allowlist (case-insensitive)
# allow_history = false                          # opt in to history.fetch / history.search
# allow_raw = false                              # opt in to message.raw (requires ipc.allow_raw_commands)
# allow_methods = []                             # optional extra method globs (e.g. "history.search")
# deny_methods = ["channel.kick"]                # explicit denials always win

[storage]
db_dir = "$XDG_CONFIG_HOME/crusty/logs"
# max_age_days = 365

[logging]
flat_files = false            # enable plain-text / jsonl LogSink
format = "text"               # "text" | "jsonl"
dir = "$XDG_DATA_HOME/crusty/logs"

[networks.libera]
server = "irc.libera.chat"
port = 6697
tls = true
nick = "crusty_user"
username = "crusty"
realname = "Crusty IRC"
sasl_mechanism = "PLAIN"      # "PLAIN" | "EXTERNAL" | "SCRAM-SHA-256"
sasl_username = "crusty_user"
sasl_password = { env = "LIBERA_SASL_PASSWORD" }
auto_connect = true
channels = ["#rust", "#linux"]
# socks5_proxy = "127.0.0.1:9050"
highlights = ["crusty_user"]
```

## `tui.toml` Schema (Summary)

```toml
[connection]
# Default: local Unix socket; auto-spawn ephemeral crustyd if absent
endpoint = "unix://$XDG_RUNTIME_DIR/crusty/crustyd.sock"
# endpoint = "tls://bouncer.example.com:6698"
# token = { env = "CRUSTY_IPC_TOKEN" }
auto_spawn = true

[layout]
show_buffer_tree = true
show_nicklist = true
nicklist_min_width = 100
timestamp_format = "%H:%M"
mouse = true                  # toggle live with /mouse [on|off]
hyperlinks = true             # OSC-8 clickable URLs in chat

[notifications]
bell = true                   # terminal BEL (\x07) on highlight/DM
osc = "osc9"                  # "none" | "osc9" | "osc777"
cooldown_secs = 5             # per-buffer notification cooldown

[theme]
preset = "default"            # or custom hex/ANSI overrides
# highlight = "#ff9e64"

[keybindings]
preset = "emacs"              # "emacs" | "vim"
# "ctrl+b" = "toggle_buffer_tree"
# "ctrl+u" = "toggle_nicklist"
```

## CLI Flags (Summary)

- `crustyd [--config <path>] [--socket <path>] [--ephemeral] [--log-level <level>]`
- `crusty [--config <path>] [--socket <path>] [--persist] [attach <endpoint> | ctl <cmd> ...]`
