//! Default TUI and CLI control client (`crusty`).
//!
//! Boundary invariant: MUST ONLY depend on `crusty-ipc` among workspace crates.

pub mod action;
pub mod app;
pub mod client;
pub mod commands;
pub mod config;
pub mod ctl;
pub mod error;
pub mod format;
pub mod notify;
pub mod state;
pub mod theme;
pub mod ui;

pub use action::{Action, Keymap};
pub use client::{Endpoint, IpcClient};
pub use commands::{complete_input, CommandOutcome, CommandRegistry};
pub use config::{
    LayoutConfig, NotificationsConfig, OscNotifyMode, ThemeConfig, TokenSource, TuiConfig,
    XdgTuiPaths,
};
pub use ctl::CtlCommand;
pub use error::TuiError;
pub use notify::Notifier;
pub use state::{
    AppState, BufferId, BufferKind, BufferState, ChatNickHit, DisplayMessage, FocusedPane,
    HighlightedMessage, SearchModalState, SearchScope,
};
pub use theme::Theme;

/// Returns TUI client metadata summary.
#[must_use]
pub fn client_banner() -> String {
    format!(
        "crusty v{} (ipc={})",
        env!("CARGO_PKG_VERSION"),
        crusty_ipc::PROTOCOL_VERSION,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_contains_ipc_version() {
        let banner = client_banner();
        assert!(banner.contains(&format!("ipc={}", crusty_ipc::PROTOCOL_VERSION)));
    }
}
