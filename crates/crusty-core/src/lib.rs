//! Pure IRC / IRCv3 protocol engine for crusty.
//!
//! Boundary invariant: MUST NOT depend on storage, IPC, bouncer, daemon, or TUI crates.

/// Crate identifier for workspace smoke verification.
pub const CRATE_NAME: &str = "crusty-core";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_identity() {
        assert_eq!(CRATE_NAME, "crusty-core");
    }
}
