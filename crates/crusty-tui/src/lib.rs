//! Default TUI and CLI control client (`crusty`).
//!
//! Boundary invariant: MUST ONLY depend on `crusty-ipc` among workspace crates.

/// Returns TUI client metadata summary.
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
        assert!(banner.contains("ipc=1.0"));
    }
}
