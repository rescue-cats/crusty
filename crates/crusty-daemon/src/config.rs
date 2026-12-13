use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crusty_core::{
    ConnectionConfig, FloodConfig, IdentityConfig, KeepaliveConfig, ReconnectPolicy, SaslConfig,
    Socks5Config, TlsConfig, TlsVerifyMode, TransportConfig,
};
use serde::{Deserialize, Serialize};

use crate::error::DaemonError;

const SECRET_CMD_TIMEOUT: Duration = Duration::from_secs(5);

/// Resolved XDG Base Directory paths for `crustyd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XdgPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl XdgPaths {
    /// Resolves XDG paths from the current process environment.
    #[must_use]
    pub fn from_env() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));

        let config_dir = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
            .join("crusty");

        let data_dir = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"))
            .join("crusty");

        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
                PathBuf::from(format!("/tmp/crusty-{user}"))
            })
            .join("crusty");

        Self {
            config_dir,
            data_dir,
            runtime_dir,
        }
    }

    #[must_use]
    pub fn default_config_path(&self) -> PathBuf {
        self.config_dir.join("daemon.toml")
    }

    #[must_use]
    pub fn default_db_dir(&self) -> PathBuf {
        self.config_dir.join("logs")
    }

    #[must_use]
    pub fn default_db_path(&self) -> PathBuf {
        self.data_dir.join("crusty.db")
    }

    #[must_use]
    pub fn default_log_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    #[must_use]
    pub fn default_socket_path(&self) -> PathBuf {
        self.runtime_dir.join("crustyd.sock")
    }

    #[must_use]
    pub fn default_pid_path(&self) -> PathBuf {
        self.runtime_dir.join("crustyd.pid")
    }

    /// Expands `$XDG_CONFIG_HOME`, `$XDG_DATA_HOME`, `$XDG_RUNTIME_DIR`, and `$HOME`
    /// in a path string.
    #[must_use]
    pub fn expand_path(&self, raw: &str) -> PathBuf {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        let xdg_config = self
            .config_dir
            .parent()
            .unwrap_or(&self.config_dir)
            .to_string_lossy();
        let xdg_data = self
            .data_dir
            .parent()
            .unwrap_or(&self.data_dir)
            .to_string_lossy();
        let xdg_runtime = self
            .runtime_dir
            .parent()
            .unwrap_or(&self.runtime_dir)
            .to_string_lossy();

        let expanded = raw
            .replace("$XDG_CONFIG_HOME", &xdg_config)
            .replace("$XDG_DATA_HOME", &xdg_data)
            .replace("$XDG_RUNTIME_DIR", &xdg_runtime)
            .replace("$HOME", &home);

        if let Some(rest) = expanded.strip_prefix("~/") {
            PathBuf::from(home).join(rest)
        } else {
            PathBuf::from(expanded)
        }
    }
}

/// Tagged secret provider per `docs/config.md` (no forced plaintext secrets).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SecretSource {
    Env { env: String },
    File { file: PathBuf },
    Command { command: Vec<String> },
    Plaintext(String),
}

impl std::fmt::Debug for SecretSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Env { env } => f.debug_struct("Env").field("env", env).finish(),
            Self::File { file } => f.debug_struct("File").field("file", file).finish(),
            Self::Command { command } => f
                .debug_struct("Command")
                .field("program", &command.first())
                .finish(),
            Self::Plaintext(_) => f.write_str("Plaintext(<redacted>)"),
        }
    }
}

impl SecretSource {
    /// Resolves this secret asynchronously.
    ///
    /// Rejects `Plaintext` unless `allow_plaintext` is `true` (and logs a warning when allowed).
    pub async fn resolve(&self, allow_plaintext: bool) -> Result<String, DaemonError> {
        match self {
            Self::Env { env } => std::env::var(env)
                .map(|v| v.trim_end_matches(['\r', '\n']).to_string())
                .map_err(|_| {
                    DaemonError::Secret(format!("environment variable '{env}' is not set"))
                }),
            Self::File { file } => {
                let path = XdgPaths::from_env().expand_path(&file.to_string_lossy());
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(meta) = std::fs::metadata(&path) {
                        let mode = meta.permissions().mode() & 0o077;
                        if mode != 0 {
                            tracing::warn!(
                                path = %path.display(),
                                "secret file has group/other permissions; recommend chmod 0600"
                            );
                        }
                    }
                }
                let raw = tokio::fs::read_to_string(&path).await.map_err(|e| {
                    DaemonError::Secret(format!(
                        "failed to read secret file '{}': {e}",
                        path.display()
                    ))
                })?;
                Ok(raw.trim_end_matches(['\r', '\n']).to_string())
            }
            Self::Command { command } => {
                let (prog, args) = command.split_first().ok_or_else(|| {
                    DaemonError::Secret("secret command array must not be empty".into())
                })?;
                let mut cmd = tokio::process::Command::new(prog);
                cmd.args(args)
                    .stdin(std::process::Stdio::null())
                    .kill_on_drop(true);
                let output = tokio::time::timeout(SECRET_CMD_TIMEOUT, cmd.output())
                    .await
                    .map_err(|_| {
                        DaemonError::Secret(format!(
                            "secret command '{prog}' timed out after {}s",
                            SECRET_CMD_TIMEOUT.as_secs()
                        ))
                    })?
                    .map_err(|e| {
                        DaemonError::Secret(format!(
                            "failed to execute secret command '{prog}': {e}"
                        ))
                    })?;
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let detail = stderr.trim();
                    let suffix = if detail.is_empty() {
                        String::new()
                    } else {
                        format!(": {detail}")
                    };
                    return Err(DaemonError::Secret(format!(
                        "secret command '{prog}' exited with status {}{suffix}",
                        output.status
                    )));
                }
                let text = String::from_utf8(output.stdout).map_err(|_| {
                    DaemonError::Secret(format!(
                        "secret command '{prog}' produced non-UTF-8 output"
                    ))
                })?;
                Ok(text.trim_end_matches(['\r', '\n']).to_string())
            }
            Self::Plaintext(val) => {
                if !allow_plaintext {
                    return Err(DaemonError::Secret(
                        "plaintext secret rejected; use { env = ... }, { file = ... }, or { command = [...] } (or set allow_plaintext_secrets = true)".into(),
                    ));
                }
                tracing::warn!(
                    "using plaintext secret from daemon.toml (allow_plaintext_secrets = true)"
                );
                Ok(val.clone())
            }
        }
    }
}

/// Top-level `daemon.toml` schema.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    /// Explicit opt-in for plaintext string secrets in `daemon.toml` (default: false).
    pub allow_plaintext_secrets: bool,
    pub ipc: IpcConfig,
    pub storage: StorageConfig,
    pub logging: LoggingConfig,
    pub bouncer: BouncerConfig,
    pub networks: BTreeMap<String, NetworkConfig>,
}

impl DaemonConfig {
    /// Parses a TOML string into a validated [`DaemonConfig`].
    pub fn from_toml_str(input: &str) -> Result<Self, DaemonError> {
        let cfg: Self =
            toml::from_str(input).map_err(|e| DaemonError::Config(format!("invalid TOML: {e}")))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Loads `daemon.toml` from `path`. If the file does not exist, returns [`DaemonConfig::default`].
    pub fn load_or_default(path: &Path) -> Result<Self, DaemonError> {
        if !path.exists() {
            tracing::info!(path = %path.display(), "daemon.toml not found; using defaults");
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|e| DaemonError::Config(format!("failed to read {}: {e}", path.display())))?;
        Self::from_toml_str(&raw)
    }

    /// Validates structural invariants across sections.
    pub fn validate(&self) -> Result<(), DaemonError> {
        if self.ipc.tls_listen.is_some() {
            if self.ipc.tls_cert.is_none() || self.ipc.tls_key.is_none() {
                return Err(DaemonError::Config(
                    "ipc.tls_listen requires both ipc.tls_cert and ipc.tls_key".into(),
                ));
            }
            if self.ipc.auth_token.is_none() {
                return Err(DaemonError::Config(
                    "ipc.tls_listen requires ipc.auth_token for bearer authentication".into(),
                ));
            }
        }
        if self.storage.batch_size == 0 {
            return Err(DaemonError::Config(
                "storage.batch_size must be >= 1".into(),
            ));
        }
        for (name, net) in &self.networks {
            if net.server.trim().is_empty() {
                return Err(DaemonError::Config(format!(
                    "networks.{name}.server must not be empty"
                )));
            }
            if net.nick.trim().is_empty() {
                return Err(DaemonError::Config(format!(
                    "networks.{name}.nick must not be empty"
                )));
            }
        }
        Ok(())
    }
}

/// Built-in authorization role preset for scoped `[[ipc.clients]]` entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IpcClientRole {
    Admin,
    #[default]
    Bot,
    Readonly,
}

/// Scoped IPC client authorization entry (`[[ipc.clients]]` in `daemon.toml`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IpcClientConfig {
    pub name: String,
    pub token: Option<SecretSource>,
    pub role: IpcClientRole,
    pub networks: Option<Vec<String>>,
    pub targets: Option<Vec<String>>,
    pub allow_history: bool,
    pub allow_raw: bool,
    pub allow_methods: Vec<String>,
    pub deny_methods: Vec<String>,
}

/// `[ipc]` section of `daemon.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IpcConfig {
    pub unix_socket: Option<String>,
    pub tls_listen: Option<String>,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    pub auth_token: Option<SecretSource>,
    pub require_token_on_unix: bool,
    pub clients: Vec<IpcClientConfig>,
    pub allow_raw_commands: bool,
    pub max_frame_len: usize,
}

impl Default for IpcConfig {
    fn default() -> Self {
        Self {
            unix_socket: None,
            tls_listen: None,
            tls_cert: None,
            tls_key: None,
            auth_token: None,
            require_token_on_unix: false,
            clients: Vec::new(),
            allow_raw_commands: true,
            max_frame_len: crusty_ipc::DEFAULT_MAX_FRAME_LEN,
        }
    }
}

/// `[storage]` section of `daemon.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    /// Directory storing per-network WAL-mode SQLite databases (`<db_dir>/<network>.db`).
    /// Defaults to `$XDG_CONFIG_HOME/crusty/logs` (`~/.config/crusty/logs`).
    pub db_dir: Option<String>,
    /// Legacy single-file SQLite path override (used only when `db_dir` is unset and `db_path` is set).
    pub db_path: Option<String>,
    pub max_age_days: Option<u32>,
    pub max_messages_per_target: Option<usize>,
    pub batch_size: usize,
    pub flush_interval_ms: u64,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            db_dir: None,
            db_path: None,
            max_age_days: None,
            max_messages_per_target: None,
            batch_size: 64,
            flush_interval_ms: 100,
        }
    }
}

/// Flat-file archival format (`[logging].format`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    #[default]
    Text,
    Jsonl,
}

/// `[logging]` section of `daemon.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub flat_files: bool,
    pub format: LogFormat,
    pub dir: Option<String>,
}

/// `[bouncer]` section of `daemon.toml` (parsed in M3; listener wired in M5).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BouncerConfig {
    pub enabled: bool,
    pub listen: Option<String>,
}

/// TLS verification mode for an upstream IRC network.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkTlsVerify {
    #[default]
    Default,
    Pinned,
    DangerSkipVerify,
}

/// `[networks.<name>]` section of `daemon.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkConfig {
    pub server: String,
    #[serde(default = "default_irc_port")]
    pub port: u16,
    #[serde(default = "default_true")]
    pub tls: bool,
    #[serde(default)]
    pub tls_verify: NetworkTlsVerify,
    #[serde(default)]
    pub tls_pinned_sha256: Vec<String>,
    pub tls_client_cert: Option<String>,
    pub tls_client_key: Option<String>,
    pub nick: String,
    #[serde(default)]
    pub alt_nicks: Vec<String>,
    pub username: Option<String>,
    pub realname: Option<String>,
    pub server_password: Option<SecretSource>,
    pub sasl_mechanism: Option<String>,
    pub sasl_username: Option<String>,
    pub sasl_password: Option<SecretSource>,
    #[serde(default = "default_true")]
    pub auto_connect: bool,
    #[serde(default)]
    pub channels: Vec<String>,
    pub socks5_proxy: Option<String>,
    pub socks5_username: Option<String>,
    pub socks5_password: Option<SecretSource>,
    #[serde(default)]
    pub highlights: Vec<String>,
    pub quit_message: Option<String>,
}

impl NetworkConfig {
    /// Resolves secrets and builds a `crusty_core::ConnectionConfig`.
    pub async fn to_connection_config(
        &self,
        xdg: &XdgPaths,
        allow_plaintext: bool,
    ) -> Result<ConnectionConfig, DaemonError> {
        let tls = if self.tls {
            let verify_mode = match self.tls_verify {
                NetworkTlsVerify::Default => TlsVerifyMode::WebPkiAndNative,
                NetworkTlsVerify::DangerSkipVerify => TlsVerifyMode::DangerSkipVerify,
                NetworkTlsVerify::Pinned => {
                    let mut pins = Vec::with_capacity(self.tls_pinned_sha256.len());
                    for hex_pin in &self.tls_pinned_sha256 {
                        pins.push(parse_sha256_hex(hex_pin)?);
                    }
                    if pins.is_empty() {
                        return Err(DaemonError::Config(
                            "tls_verify = \"pinned\" requires non-empty tls_pinned_sha256".into(),
                        ));
                    }
                    TlsVerifyMode::PinnedSha256(pins)
                }
            };

            let client_cert_pem = match &self.tls_client_cert {
                Some(p) => Some(tokio::fs::read(xdg.expand_path(p)).await?),
                None => None,
            };
            let client_key_pem = match &self.tls_client_key {
                Some(p) => Some(tokio::fs::read(xdg.expand_path(p)).await?),
                None => None,
            };

            Some(TlsConfig {
                verify_mode,
                client_cert_pem,
                client_key_pem,
            })
        } else {
            None
        };

        let socks5 = match &self.socks5_proxy {
            Some(proxy_addr) => {
                let auth = match (&self.socks5_username, &self.socks5_password) {
                    (Some(u), Some(p)) => Some((u.clone(), p.resolve(allow_plaintext).await?)),
                    _ => None,
                };
                Some(Socks5Config {
                    proxy_addr: proxy_addr.clone(),
                    auth,
                })
            }
            None => None,
        };

        let server_password = match &self.server_password {
            Some(src) => Some(src.resolve(allow_plaintext).await?),
            None => None,
        };

        let sasl = match self.sasl_mechanism.as_deref() {
            None => None,
            Some(mech) => match mech.to_ascii_uppercase().as_str() {
                "PLAIN" => {
                    let user = self
                        .sasl_username
                        .clone()
                        .unwrap_or_else(|| self.nick.clone());
                    let pass = self
                        .sasl_password
                        .as_ref()
                        .ok_or_else(|| {
                            DaemonError::Config("SASL PLAIN requires sasl_password".into())
                        })?
                        .resolve(allow_plaintext)
                        .await?;
                    Some(SaslConfig::Plain {
                        authcid: user,
                        authzid: None,
                        password: pass,
                    })
                }
                "EXTERNAL" => Some(SaslConfig::External {
                    authzid: self.sasl_username.clone(),
                }),
                "SCRAM-SHA-256" => {
                    let user = self
                        .sasl_username
                        .clone()
                        .unwrap_or_else(|| self.nick.clone());
                    let pass = self
                        .sasl_password
                        .as_ref()
                        .ok_or_else(|| {
                            DaemonError::Config("SASL SCRAM-SHA-256 requires sasl_password".into())
                        })?
                        .resolve(allow_plaintext)
                        .await?;
                    Some(SaslConfig::ScramSha256 {
                        username: user,
                        password: pass,
                    })
                }
                other => {
                    return Err(DaemonError::Config(format!(
                        "unsupported sasl_mechanism: {other}"
                    )));
                }
            },
        };

        let mut identity = IdentityConfig::new(self.nick.clone());
        identity.alt_nicks = self.alt_nicks.clone();
        if let Some(ref u) = self.username {
            identity.username = u.clone();
        }
        if let Some(ref r) = self.realname {
            if !r.trim().is_empty() {
                identity.realname = r.clone();
            }
        }
        identity.server_password = server_password;
        identity.sasl = sasl;

        Ok(ConnectionConfig {
            transport: TransportConfig {
                host: self.server.clone(),
                port: self.port,
                tls,
                socks5,
            },
            identity,
            flood: FloodConfig::default(),
            keepalive: KeepaliveConfig::default(),
            reconnect: ReconnectPolicy::default(),
        })
    }
}

fn default_irc_port() -> u16 {
    6697
}

fn default_true() -> bool {
    true
}

/// Parses a 64-character hex SHA-256 fingerprint (ignoring optional `:` separators).
pub fn parse_sha256_hex(input: &str) -> Result<[u8; 32], DaemonError> {
    let cleaned: String = input
        .chars()
        .filter(|c| *c != ':' && !c.is_whitespace())
        .collect();
    if cleaned.len() != 64 {
        return Err(DaemonError::Config(format!(
            "invalid SHA-256 hex fingerprint length (expected 64 hex chars, got {})",
            cleaned.len()
        )));
    }
    let mut out = [0u8; 32];
    for (idx, chunk) in cleaned.as_bytes().chunks_exact(2).enumerate() {
        let s = std::str::from_utf8(chunk)
            .map_err(|_| DaemonError::Config("invalid UTF-8 in SHA-256 fingerprint".into()))?;
        out[idx] = u8::from_str_radix(s, 16)
            .map_err(|_| DaemonError::Config(format!("invalid hex byte '{s}' in SHA-256")))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_daemon_toml_and_validates() {
        let toml_str = r##"
[ipc]
unix_socket = "$XDG_RUNTIME_DIR/crusty/crustyd.sock"
auth_token = { env = "CRUSTY_IPC_TOKEN" }

[storage]
db_path = "$XDG_DATA_HOME/crusty/crusty.db"
max_age_days = 365

[logging]
flat_files = true
format = "jsonl"
dir = "$XDG_DATA_HOME/crusty/logs"

[bouncer]
enabled = false

[networks.libera]
server = "irc.libera.chat"
port = 6697
tls = true
nick = "crusty_user"
username = "crusty"
realname = "Crusty IRC"
sasl_mechanism = "PLAIN"
sasl_username = "crusty_user"
sasl_password = { env = "LIBERA_SASL_PASSWORD" }
auto_connect = true
channels = ["#rust", "#linux"]
highlights = ["crusty_user", "alert.*"]
"##;

        let cfg = DaemonConfig::from_toml_str(toml_str).unwrap();
        assert!(cfg.logging.flat_files);
        assert_eq!(cfg.logging.format, LogFormat::Jsonl);
        assert_eq!(cfg.storage.max_age_days, Some(365));
        let libera = cfg.networks.get("libera").unwrap();
        assert_eq!(libera.server, "irc.libera.chat");
        assert_eq!(libera.channels, vec!["#rust", "#linux"]);
        assert_eq!(
            libera.sasl_password,
            Some(SecretSource::Env {
                env: "LIBERA_SASL_PASSWORD".into()
            })
        );
    }

    #[test]
    fn rejects_tls_ipc_without_token_or_certs() {
        let toml_str = r#"
[ipc]
tls_listen = "127.0.0.1:6698"
"#;
        assert!(DaemonConfig::from_toml_str(toml_str).is_err());
    }

    #[tokio::test]
    async fn secret_sources_resolve_and_reject_plaintext_by_default() {
        let plain = SecretSource::Plaintext("hunter2".into());
        assert!(plain.resolve(false).await.is_err());
        assert_eq!(plain.resolve(true).await.unwrap(), "hunter2");

        let dir = tempfile::TempDir::new().unwrap();
        let secret_file = dir.path().join("pass.txt");
        std::fs::write(&secret_file, "s3cr3t\n").unwrap();
        let from_file = SecretSource::File { file: secret_file };
        assert_eq!(from_file.resolve(false).await.unwrap(), "s3cr3t");

        let from_cmd = SecretSource::Command {
            command: vec!["sh".into(), "-c".into(), "printf 'cmd-secret\\n'".into()],
        };
        assert_eq!(from_cmd.resolve(false).await.unwrap(), "cmd-secret");
    }

    #[test]
    fn expands_xdg_variables() {
        let xdg = XdgPaths {
            config_dir: PathBuf::from("/cfg/crusty"),
            data_dir: PathBuf::from("/data/crusty"),
            runtime_dir: PathBuf::from("/run/crusty"),
        };
        assert_eq!(
            xdg.expand_path("$XDG_RUNTIME_DIR/crusty/crustyd.sock"),
            PathBuf::from("/run/crusty/crustyd.sock")
        );
        assert_eq!(
            xdg.expand_path("$XDG_DATA_HOME/crusty/crusty.db"),
            PathBuf::from("/data/crusty/crusty.db")
        );
    }
}
