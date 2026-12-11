use regex::{Regex, RegexBuilder};

/// Centralized highlight/mention detector per `docs/daemon.md`.
///
/// Matches the user's current nickname (case-insensitive word boundary) plus any
/// configured per-network regex/keyword patterns.
#[derive(Debug, Clone)]
pub struct HighlightMatcher {
    nick_regex: Option<Regex>,
    custom_regexes: Vec<Regex>,
    raw_patterns: Vec<String>,
}

impl HighlightMatcher {
    /// Builds a matcher for `current_nick` and optional custom keyword/regex `patterns`.
    /// Invalid regex patterns fall back to escaped literal word matches so misconfigured
    /// rules never crash the daemon.
    #[must_use]
    pub fn new(current_nick: &str, patterns: &[String]) -> Self {
        let nick_regex = compile_nick_regex(current_nick);
        let custom_regexes = patterns
            .iter()
            .filter(|p| !p.trim().is_empty())
            .filter_map(|p| compile_custom_pattern(p))
            .collect();
        Self {
            nick_regex,
            custom_regexes,
            raw_patterns: patterns.to_vec(),
        }
    }

    /// Updates the active nickname while preserving custom patterns.
    pub fn set_nick(&mut self, nick: &str) {
        self.nick_regex = compile_nick_regex(nick);
    }

    /// Replaces custom highlight patterns while preserving the current nickname matcher.
    pub fn set_patterns(&mut self, patterns: &[String]) {
        self.custom_regexes = patterns
            .iter()
            .filter(|p| !p.trim().is_empty())
            .filter_map(|p| compile_custom_pattern(p))
            .collect();
        self.raw_patterns = patterns.to_vec();
    }

    /// Returns `true` if `text` should trigger a highlight notification.
    /// Echoed self-messages (`is_echo = true`) never highlight.
    #[must_use]
    pub fn is_highlight(&self, text: &str, is_echo: bool) -> bool {
        if is_echo || text.is_empty() {
            return false;
        }
        if let Some(ref re) = self.nick_regex {
            if re.is_match(text) {
                return true;
            }
        }
        self.custom_regexes.iter().any(|re| re.is_match(text))
    }

    #[must_use]
    pub fn patterns(&self) -> &[String] {
        &self.raw_patterns
    }
}

fn compile_nick_regex(nick: &str) -> Option<Regex> {
    let trimmed = nick.trim();
    if trimmed.is_empty() {
        return None;
    }
    let escaped = regex::escape(trimmed);
    let pat = format!(r"(^|[^\w\-`\[\]\\^{{|}}]){escaped}($|[^\w\-`\[\]\\^{{|}}])");
    RegexBuilder::new(&pat).case_insensitive(true).build().ok()
}

fn compile_custom_pattern(pattern: &str) -> Option<Regex> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .or_else(|_| {
            tracing::warn!(
                pattern,
                "invalid highlight regex; falling back to literal match"
            );
            RegexBuilder::new(&regex::escape(pattern))
                .case_insensitive(true)
                .build()
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_nick_case_insensitively_on_word_boundaries() {
        let m = HighlightMatcher::new("crusty", &[]);
        assert!(m.is_highlight("hey CRUSTY: check this", false));
        assert!(m.is_highlight("ping crusty!", false));
        assert!(!m.is_highlight("crustybot is here", false));
        assert!(!m.is_highlight("hey crusty", true));
    }

    #[test]
    fn matches_custom_regex_and_updates_nick() {
        let mut m = HighlightMatcher::new("alice", &["deploy\\s+failed".into()]);
        assert!(m.is_highlight("PROD DEPLOY   FAILED on eu-1", false));
        assert!(m.is_highlight("alice, please look", false));

        m.set_nick("bob");
        assert!(!m.is_highlight("alice, please look", false));
        assert!(m.is_highlight("bob, please look", false));
    }
}
