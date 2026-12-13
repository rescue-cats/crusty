---
id: deploy
title: Deployment & Remote TLS 1.3 Guide
summary: Always-on crustyd deployment via systemd or Docker Compose, TLS 1.3 cert/pin generation, bearer token setup, and remote TUI attach.
status: active
scope: [crusty-daemon, crusty-tui, docker]
depends_on: [config, daemon, ipc-protocol]
---

# Deployment & Remote TLS 1.3 Guide

Run `crustyd` 24/7 on an always-on host (VPS, home server, Raspberry Pi, or NAS) so laptops/desktops can suspend freely without dropping IRC connections. When your machine wakes up, `crusty` automatically reconnects and catches up on missed messages.

## 1. Generate Bearer Token & TLS 1.3 Certificate

### High-entropy IPC token
```bash
mkdir -p ~/.config/crusty
openssl rand -hex 32 > ~/.config/crusty/ipc.token
chmod 600 ~/.config/crusty/ipc.token
```

### Option A: Self-signed certificate + SHA-256 pinning (simplest for personal servers)
```bash
mkdir -p ~/.config/crusty/certs
openssl req -x509 -newkey ed25519 -nodes \
  -keyout ~/.config/crusty/certs/ipc.key \
  -out ~/.config/crusty/certs/ipc.crt \
  -days 3650 \
  -subj "/CN=crustyd" \
  -addext "subjectAltName=DNS:irc.example.com,IP:127.0.0.1"
chmod 600 ~/.config/crusty/certs/ipc.key

# Print the 64-hex SHA-256 pin for tui.toml (`tls_pinned_sha256`):
openssl x509 -in ~/.config/crusty/certs/ipc.crt -outform DER \
  | sha256sum | awk '{print $1}'
```

### Option B: Let's Encrypt / CA-signed certificate
Point `tls_cert` / `tls_key` to `fullchain.pem` / `privkey.pem` and omit `tls_pinned_sha256` in `tui.toml` (WebPKI + OS root CAs are used automatically).

## 2. Configure Remote `crustyd` (`daemon.toml`)

```toml
[ipc]
tls_listen = "0.0.0.0:6699"
tls_cert = "~/.config/crusty/certs/ipc.crt"
tls_key = "~/.config/crusty/certs/ipc.key"
auth_token = { file = "~/.config/crusty/ipc.token" }

[networks.libera]
server = "irc.libera.chat"
port = 6697
tls = true
nick = "your_nick"
username = "your_user"
sasl_mechanism = "PLAIN"
sasl_username = "your_nick"
sasl_password = { env = "LIBERA_SASL_PASSWORD" }
auto_connect = true
channels = ["#rust"]
```

> [!TIP]
> For defense-in-depth, bind `tls_listen` to your **Tailscale / WireGuard** interface IP (e.g., `100.x.y.z:6699`) or restrict port `6699/tcp` via firewall.

## 3. Run `crustyd` Always-On

### Option A: `systemd` user service (Linux)
Template: [contrib/systemd/crustyd.service](../contrib/systemd/crustyd.service)

```bash
install -Dm755 ./dist/crustyd ~/.local/bin/crustyd
install -Dm644 contrib/systemd/crustyd.service ~/.config/systemd/user/crustyd.service
systemctl --user daemon-reload
systemctl --user enable --now crustyd
# Keep running after SSH logout:
loginctl enable-linger "$USER"

# Hot-reload daemon.toml without dropping IRC connections:
systemctl --user reload crustyd
```

### Option B: Docker Compose (OCI image)
Template: [contrib/docker/docker-compose.yml](../contrib/docker/docker-compose.yml)

```bash
mkdir -p config data certs
# Place daemon.toml + ipc.token in ./config, certs in ./certs
# Distroless nonroot runs as UID/GID 65532:
sudo chown -R 65532:65532 config data certs
docker compose -f contrib/docker/docker-compose.yml up -d
```

## 4. Connect from Your Laptop (`tui.toml`)

Copy `ipc.token` securely (`scp`) to `~/.config/crusty/ipc.token` (`chmod 600`) and create `~/.config/crusty/tui.toml`:

```toml
[connection]
endpoint = "tls://irc.example.com:6699"
token = { file = "~/.config/crusty/ipc.token" }
# Required only for Option A (self-signed cert):
tls_pinned_sha256 = ["<64-hex-sha256-from-step-1>"]
auto_spawn = false
```

Then launch `crusty` (or override once via `crusty attach tls://irc.example.com:6699`).

## 5. Cutting a Release (`vX.Y.Z`)

Releases are tag-driven via [.github/workflows/release.yml](../.github/workflows/release.yml):

```bash
git checkout main && git pull --ff-only
git tag -a v0.1.0 -m "v0.1.0"
git push origin v0.1.0
```

This runs full Rust gates, Python SDK integration, and Ergo E2E, then publishes static `x86_64`/`aarch64` musl tarballs + `SHA256SUMS` to GitHub Releases and the multi-arch `ghcr.io/rescue-cats/crustyd` OCI image.
