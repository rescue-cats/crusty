use std::str::FromStr;

/// IRC `CASEMAPPING` rules advertised via `RPL_ISUPPORT` (`005`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CaseMapping {
    /// RFC 1459: ASCII + `[`=`{`, `]`=`}`, `\`=`|`, `~`=`^`.
    #[default]
    Rfc1459,
    /// RFC 1459 strict: ASCII + `[`=`{`, `]`=`}`, `\`=`|` (excludes `~`/`^`).
    Rfc1459Strict,
    /// Plain ASCII (`A-Z` <-> `a-z`).
    Ascii,
}

impl CaseMapping {
    /// Folds an IRC nickname or channel name into canonical lowercase form.
    #[must_use]
    pub fn fold(&self, input: &str) -> String {
        input
            .chars()
            .map(|ch| match self {
                Self::Ascii => ch.to_ascii_lowercase(),
                Self::Rfc1459Strict => match ch {
                    '[' => '{',
                    ']' => '}',
                    '\\' => '|',
                    other => other.to_ascii_lowercase(),
                },
                Self::Rfc1459 => match ch {
                    '[' => '{',
                    ']' => '}',
                    '\\' => '|',
                    '~' => '^',
                    other => other.to_ascii_lowercase(),
                },
            })
            .collect()
    }

    /// Compares two IRC identifiers for equality under this case mapping.
    #[must_use]
    pub fn eq(&self, a: &str, b: &str) -> bool {
        self.fold(a) == self.fold(b)
    }
}

impl FromStr for CaseMapping {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "rfc1459" => Ok(Self::Rfc1459),
            "rfc1459-strict" | "strict-rfc1459" => Ok(Self::Rfc1459Strict),
            "ascii" => Ok(Self::Ascii),
            _ => Err(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc1459_and_ascii_folding() {
        assert!(CaseMapping::Rfc1459.eq("[Alice\\~]", "{alice|^}"));
        assert!(CaseMapping::Rfc1459Strict.eq("[Alice\\]", "{alice|}"));
        assert!(!CaseMapping::Rfc1459Strict.eq("Alice~", "alice^"));
        assert!(CaseMapping::Ascii.eq("#Rust", "#rust"));
        assert!(!CaseMapping::Ascii.eq("[Alice]", "{alice}"));
    }
}
