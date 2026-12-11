use std::collections::BTreeMap;
use std::fmt;

use crate::error::ParseError;

/// IRCv3 message tags (`@key=value;flag;+client/key=val`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tags(pub BTreeMap<String, Option<String>>);

impl Tags {
    #[must_use]
    pub fn new() -> Self {
        Self(BTreeMap::new())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn insert(&mut self, key: impl Into<String>, value: Option<String>) {
        self.0.insert(key.into(), value);
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.as_deref())
    }

    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    /// Parses the raw tag string *without* the leading `@`.
    pub fn parse_raw(raw: &str) -> Result<Self, ParseError> {
        let mut map = BTreeMap::new();
        if raw.is_empty() {
            return Err(ParseError::EmptyTagKey);
        }

        for entry in raw.split(';') {
            if entry.is_empty() {
                continue;
            }
            if let Some((key, val)) = entry.split_once('=') {
                if key.is_empty() {
                    return Err(ParseError::EmptyTagKey);
                }
                let unescaped = unescape_tag_value(val);
                let value = if unescaped.is_empty() {
                    None
                } else {
                    Some(unescaped)
                };
                map.insert(key.to_string(), value);
            } else {
                map.insert(entry.to_string(), None);
            }
        }

        Ok(Self(map))
    }

    /// Formats tags *without* the leading `@`.
    #[must_use]
    pub fn to_wire_without_at(&self) -> String {
        let mut out = String::new();
        for (idx, (key, value)) in self.0.iter().enumerate() {
            if idx > 0 {
                out.push(';');
            }
            out.push_str(key);
            if let Some(val) = value {
                if !val.is_empty() {
                    out.push('=');
                    out.push_str(&escape_tag_value(val));
                }
            }
        }
        out
    }
}

impl fmt::Display for Tags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.is_empty() {
            write!(f, "@{}", self.to_wire_without_at())?;
        }
        Ok(())
    }
}

/// Escapes an IRCv3 tag value according to the IRCv3.2 message-tags specification.
#[must_use]
pub fn escape_tag_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            ';' => out.push_str("\\:"),
            ' ' => out.push_str("\\s"),
            '\\' => out.push_str("\\\\"),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out
}

/// Unescapes an IRCv3 tag value according to the IRCv3.2 message-tags specification.
///
/// Unknown escape sequences `\x` resolve to `x`, and a lone trailing `\` is dropped.
#[must_use]
pub fn unescape_tag_value(escaped: &str) -> String {
    let mut out = String::with_capacity(escaped.len());
    let mut chars = escaped.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                match next {
                    ':' => out.push(';'),
                    's' => out.push(' '),
                    '\\' => out.push('\\'),
                    'r' => out.push('\r'),
                    'n' => out.push('\n'),
                    other => out.push(other),
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn escape_and_unescape_special_chars() {
        let raw = "hello world; foo\\bar\r\nbaz";
        let escaped = escape_tag_value(raw);
        assert_eq!(escaped, r"hello\sworld\:\sfoo\\bar\r\nbaz");
        assert_eq!(unescape_tag_value(&escaped), raw);
    }

    #[test]
    fn unescape_unknown_and_trailing_backslash() {
        assert_eq!(unescape_tag_value(r"a\bc\"), "abc");
        assert_eq!(unescape_tag_value(r"\\"), "\\");
    }

    #[test]
    fn parse_tags_flags_and_values() {
        let tags =
            Tags::parse_raw(r"time=2026-01-01T00:00:00.000Z;+draft/reply=abc\s123;flag;empty=")
                .expect("valid tags");
        assert_eq!(tags.get("time"), Some("2026-01-01T00:00:00.000Z"));
        assert_eq!(tags.get("+draft/reply"), Some("abc 123"));
        assert!(tags.contains_key("flag"));
        assert_eq!(tags.get("flag"), None);
        assert!(tags.contains_key("empty"));
        assert_eq!(tags.get("empty"), None);
    }

    proptest! {
        #[test]
        fn tag_value_round_trip(val in "[^\0]*") {
            let escaped = escape_tag_value(&val);
            prop_assert_eq!(unescape_tag_value(&escaped), val);
        }

        #[test]
        fn tags_wire_round_trip(
            entries in prop::collection::btree_map(
                "[+]?[a-zA-Z0-9./-]{1,24}",
                prop::option::of("[^\0]{1,48}"),
                1..8
            )
        ) {
            let tags = Tags(entries);
            let wire = tags.to_wire_without_at();
            let parsed = Tags::parse_raw(&wire).expect("round-trip parse");
            prop_assert_eq!(parsed, tags);
        }
    }
}
