use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::TuiError;

const TOKEN_CMD_TIMEOUT: Duration = Duration::from_secs(5);

/// Resolved XDG Base Directory paths for `crusty` (TUI/CLI client).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XdgTuiPaths {
    pub config_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl XdgTuiPaths {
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
            runtime_dir,
        }
    }

    #[must_use]
    pub fn default_config_path(&self) -> PathBuf {
        self.config_dir.join("tui.toml")
    }

    #[must_use]
    pub fn default_socket_path(&self) -> PathBuf {
        self.runtime_dir.join("crustyd.sock")
    }

    #[must_use]
    pub fn expand_path(&self, raw: &str) -> String {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        let xdg_config = self
            .config_dir
            .parent()
            .unwrap_or(&self.config_dir)
            .to_string_lossy();
        let xdg_runtime = self
            .runtime_dir
            .parent()
            .unwrap_or(&self.runtime_dir)
            .to_string_lossy();

        let expanded = raw
            .replace("$XDG_CONFIG_HOME", &xdg_config)
            .replace("$XDG_RUNTIME_DIR", &xdg_runtime)
            .replace("$HOME", &home);

        if let Some(rest) = expanded.strip_prefix("~/") {
            format!("{home}/{rest}")
        } else {
            expanded
        }
    }
}

/// Tagged secret provider for IPC bearer tokens in `tui.toml`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TokenSource {
    Env { env: String },
    File { file: PathBuf },
    Command { command: Vec<String> },
    Plaintext(String),
}

impl std::fmt::Debug for TokenSource {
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

impl TokenSource {
    pub async fn resolve(&self, allow_plaintext: bool) -> Result<String, TuiError> {
        match self {
            Self::Env { env } => std::env::var(env)
                .map(|v| v.trim_end_matches(['\r', '\n']).to_string())
                .map_err(|_| TuiError::Secret(format!("environment variable '{env}' is not set"))),
            Self::File { file } => {
                let expanded = XdgTuiPaths::from_env().expand_path(&file.to_string_lossy());
                let raw = tokio::fs::read_to_string(&expanded).await.map_err(|e| {
                    TuiError::Secret(format!("failed to read token file '{expanded}': {e}"))
                })?;
                Ok(raw.trim_end_matches(['\r', '\n']).to_string())
            }
            Self::Command { command } => {
                let (prog, args) = command.split_first().ok_or_else(|| {
                    TuiError::Secret("token command array must not be empty".into())
                })?;
                let output = tokio::time::timeout(
                    TOKEN_CMD_TIMEOUT,
                    tokio::process::Command::new(prog).args(args).output(),
                )
                .await
                .map_err(|_| TuiError::Secret(format!("token command '{prog}' timed out")))?
                .map_err(|e| {
                    TuiError::Secret(format!("failed to execute token command '{prog}': {e}"))
                })?;
                if !output.status.success() {
                    return Err(TuiError::Secret(format!(
                        "token command '{prog}' exited with status {}",
                        output.status
                    )));
                }
                let text = String::from_utf8(output.stdout).map_err(|_| {
                    TuiError::Secret(format!("token command '{prog}' output is not UTF-8"))
                })?;
                Ok(text.trim_end_matches(['\r', '\n']).to_string())
            }
            Self::Plaintext(val) => {
                if !allow_plaintext {
                    return Err(TuiError::Secret(
                        "plaintext token rejected; use { env = ... }, { file = ... }, or { command = [...] } (or set allow_plaintext_secrets = true)".into(),
                    ));
                }
                Ok(val.clone())
            }
        }
    }
}

/// Top-level `tui.toml` schema per `docs/config.md`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiConfig {
    pub allow_plaintext_secrets: bool,
    pub connection: ConnectionSection,
    pub layout: LayoutConfig,
    pub notifications: NotificationsConfig,
    pub theme: ThemeConfig,
    pub keybindings: KeybindingsConfig,
}

impl TuiConfig {
    pub fn from_toml_str(input: &str) -> Result<Self, TuiError> {
        toml::from_str(input).map_err(|e| TuiError::Config(format!("invalid tui.toml: {e}")))
    }

    pub fn load_or_default(path: &Path) -> Result<Self, TuiError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|e| TuiError::Config(format!("failed to read {}: {e}", path.display())))?;
        Self::from_toml_str(&raw)
    }
}

/// `[connection]` section of `tui.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionSection {
    pub endpoint: Option<String>,
    pub token: Option<TokenSource>,
    pub tls_pinned_sha256: Vec<String>,
    pub auto_spawn: bool,
    pub daemon_bin: String,
}

impl Default for ConnectionSection {
    fn default() -> Self {
        Self {
            endpoint: None,
            token: None,
            tls_pinned_sha256: Vec::new(),
            auto_spawn: true,
            daemon_bin: "crustyd".into(),
        }
    }
}

/// `[layout]` section of `tui.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayoutConfig {
    pub show_buffer_tree: bool,
    pub show_nicklist: bool,
    pub buffer_tree_width: u16,
    pub nicklist_width: u16,
    pub nicklist_min_width: u16,
    pub timestamp_format: String,
    pub history_page_size: usize,
    pub mouse: bool,
    pub hyperlinks: bool,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            show_buffer_tree: true,
            show_nicklist: true,
            buffer_tree_width: 22,
            nicklist_width: 20,
            nicklist_min_width: 100,
            timestamp_format: "%H:%M".into(),
            history_page_size: 50,
            mouse: true,
            hyperlinks: true,
        }
    }
}

/// Terminal OSC notification protocol.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OscNotifyMode {
    None,
    #[default]
    Osc9,
    Osc777,
}

/// `[notifications]` section of `tui.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationsConfig {
    pub bell: bool,
    pub osc: OscNotifyMode,
    pub cooldown_secs: u64,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            bell: true,
            osc: OscNotifyMode::Osc9,
            cooldown_secs: 5,
        }
    }
}

/// `[theme]` section of `tui.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    pub preset: String,
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub border: Option<String>,
    pub border_focused: Option<String>,
    pub timestamp: Option<String>,
    pub highlight: Option<String>,
    pub unread_divider: Option<String>,
    pub status_bg: Option<String>,
    pub status_fg: Option<String>,
    pub nick_palette: Option<Vec<String>>,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            preset: "default".into(),
            fg: None,
            bg: None,
            border: None,
            border_focused: None,
            timestamp: None,
            highlight: None,
            unread_divider: None,
            status_bg: None,
            status_fg: None,
            nick_palette: None,
        }
    }
}

/// `[keybindings]` section of `tui.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeybindingsConfig {
    pub preset: String,
    #[serde(flatten)]
    pub overrides: BTreeMap<String, String>,
}

impl Default for KeybindingsConfig {
    fn default() -> Self {
        Self {
            preset: "emacs".into(),
            overrides: BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tui_toml_with_overrides() {
        let raw = r##"
[connection]
endpoint = "unix://$XDG_RUNTIME_DIR/crusty/crustyd.sock"
token = { env = "CRUSTY_IPC_TOKEN" }
auto_spawn = true

[layout]
show_buffer_tree = true
show_nicklist = true
nicklist_min_width = 100
timestamp_format = "%H:%M"

[theme]
preset = "catppuccin"
highlight = "#ff9e64"

[keybindings]
preset = "vim"
"ctrl+b" = "toggle_buffer_tree"
"ctrl+u" = "toggle_nicklist"
"##;
        let cfg = TuiConfig::from_toml_str(raw).unwrap();
        assert_eq!(cfg.theme.preset, "catppuccin");
        assert_eq!(cfg.theme.highlight.as_deref(), Some("#ff9e64"));
        assert_eq!(cfg.keybindings.preset, "vim");
        assert_eq!(
            cfg.keybindings.overrides.get("ctrl+b").map(String::as_str),
            Some("toggle_buffer_tree")
        );
    }

    #[tokio::test]
    async fn token_source_resolves_file_and_rejects_plaintext_by_default() {
        let plain = TokenSource::Plaintext("abc".into());
        assert!(plain.resolve(false).await.is_err());
        assert_eq!(plain.resolve(true).await.unwrap(), "abc");

        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("tok");
        std::fs::write(&file, "tok-123\n").unwrap();
        let from_file = TokenSource::File { file };
        assert_eq!(from_file.resolve(false).await.unwrap(), "tok-123");
    }
}
