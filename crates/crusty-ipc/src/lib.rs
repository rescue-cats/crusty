//! NDJSON / JSON-RPC 2.0 IPC protocol and DTOs shared by `crustyd` and clients.
//!
//! Boundary invariant: MUST NOT depend on IRC networking, storage, or TUI crates.

/// Wire protocol version negotiated in `session.hello` (`MAJOR.MINOR`).
pub const PROTOCOL_VERSION: &str = "1.0";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_version_is_semver_major_minor() {
        let parts: Vec<&str> = PROTOCOL_VERSION.split('.').collect();
        assert_eq!(parts.len(), 2);
        assert!(parts[0].parse::<u32>().is_ok());
        assert!(parts[1].parse::<u32>().is_ok());
    }
}
