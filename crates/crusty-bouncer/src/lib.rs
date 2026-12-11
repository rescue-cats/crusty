//! IRCv3 bouncer server listener for 3rd-party IRC clients.

/// Verify internal crate wiring for M0.
pub fn bouncer_deps() -> (&'static str, u32) {
    (crusty_core::CRATE_NAME, crusty_storage::SCHEMA_VERSION)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wiring() {
        assert_eq!(
            bouncer_deps(),
            ("crusty-core", crusty_storage::SCHEMA_VERSION)
        );
    }
}
