//! Headless background IRC daemon (`crustyd`).
//!
//! Boundary invariant: MUST NEVER depend on `ratatui`, `crossterm`, or any TUI crate.

/// Returns daemon metadata summary.
pub fn daemon_banner() -> String {
    let (core, schema) = crusty_bouncer::bouncer_deps();
    format!(
        "crustyd v{} (ipc={}, core={}, schema={})",
        env!("CARGO_PKG_VERSION"),
        crusty_ipc::PROTOCOL_VERSION,
        core,
        schema,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_contains_ipc_version() {
        let banner = daemon_banner();
        assert!(banner.contains("ipc=1.0"));
    }
}
