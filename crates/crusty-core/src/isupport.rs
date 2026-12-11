use std::collections::BTreeMap;
use std::str::FromStr;

use crate::casemapping::CaseMapping;
use crate::wire::MAX_CLASSIC_LINE_LEN;

/// Parsed `CHANMODES` 4-group specification from `RPL_ISUPPORT` (`005`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChanModes {
    /// Type A: modes that add/remove from a list (e.g., `b`, `e`, `I`).
    pub list: String,
    /// Type B: modes that always take a parameter (e.g., `k`).
    pub always_param: String,
    /// Type C: modes that take a parameter only when set (e.g., `l`).
    pub set_param: String,
    /// Type D: flag modes that never take a parameter (e.g., `i`, `m`, `n`).
    pub flag: String,
}

impl Default for ChanModes {
    fn default() -> Self {
        Self {
            list: "b".into(),
            always_param: "k".into(),
            set_param: "l".into(),
            flag: "imnpst".into(),
        }
    }
}

/// Ordered channel membership prefix entry (e.g., mode `'o'`, symbol `'@'`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrefixSpec {
    pub mode: char,
    pub symbol: char,
}

/// Per-connection server capabilities parsed from `RPL_ISUPPORT` (`005`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerCapabilities {
    pub prefixes: Vec<PrefixSpec>,
    pub chantypes: Vec<char>,
    pub chanmodes: ChanModes,
    pub casemapping: CaseMapping,
    pub network: Option<String>,
    pub linelen: usize,
    pub targmax: BTreeMap<String, Option<usize>>,
    pub whox: bool,
    pub raw: BTreeMap<String, Option<String>>,
}

impl Default for ServerCapabilities {
    fn default() -> Self {
        Self {
            prefixes: vec![
                PrefixSpec {
                    mode: 'o',
                    symbol: '@',
                },
                PrefixSpec {
                    mode: 'v',
                    symbol: '+',
                },
            ],
            chantypes: vec!['#', '&'],
            chanmodes: ChanModes::default(),
            casemapping: CaseMapping::Rfc1459,
            network: None,
            linelen: MAX_CLASSIC_LINE_LEN,
            targmax: BTreeMap::new(),
            whox: false,
            raw: BTreeMap::new(),
        }
    }
}

impl ServerCapabilities {
    /// Applies a slice of `RPL_ISUPPORT` (`005`) tokens (excluding target nick and trailing text).
    pub fn apply_tokens(&mut self, tokens: &[String]) {
        for token in tokens {
            if let Some(removed) = token.strip_prefix('-') {
                let key = removed.to_ascii_uppercase();
                self.raw.remove(&key);
                self.reset_token(&key);
                continue;
            }

            let (key, val) = match token.split_once('=') {
                Some((k, v)) => (k.to_ascii_uppercase(), Some(v.to_string())),
                None => (token.to_ascii_uppercase(), None),
            };

            self.raw.insert(key.clone(), val.clone());
            self.apply_parsed_token(&key, val.as_deref());
        }
    }

    fn reset_token(&mut self, key: &str) {
        let defaults = Self::default();
        match key {
            "PREFIX" => self.prefixes = defaults.prefixes,
            "CHANTYPES" => self.chantypes = defaults.chantypes,
            "CHANMODES" => self.chanmodes = defaults.chanmodes,
            "CASEMAPPING" => self.casemapping = defaults.casemapping,
            "NETWORK" => self.network = None,
            "LINELEN" => self.linelen = defaults.linelen,
            "TARGMAX" => self.targmax.clear(),
            "WHOX" => self.whox = false,
            _ => {}
        }
    }

    fn apply_parsed_token(&mut self, key: &str, val: Option<&str>) {
        match key {
            "PREFIX" => {
                if let Some(v) = val {
                    if let Some(parsed) = parse_prefix_token(v) {
                        self.prefixes = parsed;
                    }
                }
            }
            "CHANTYPES" => {
                if let Some(v) = val {
                    self.chantypes = v.chars().collect();
                }
            }
            "CHANMODES" => {
                if let Some(v) = val {
                    let parts: Vec<&str> = v.split(',').collect();
                    if parts.len() >= 4 {
                        self.chanmodes = ChanModes {
                            list: parts[0].to_string(),
                            always_param: parts[1].to_string(),
                            set_param: parts[2].to_string(),
                            flag: parts[3].to_string(),
                        };
                    }
                }
            }
            "CASEMAPPING" => {
                if let Some(v) = val {
                    if let Ok(cm) = CaseMapping::from_str(v) {
                        self.casemapping = cm;
                    }
                }
            }
            "NETWORK" => {
                self.network = val.map(ToString::to_string);
            }
            "LINELEN" => {
                if let Some(v) = val.and_then(|s| s.parse::<usize>().ok()) {
                    if v >= 128 {
                        self.linelen = v;
                    }
                }
            }
            "TARGMAX" => {
                self.targmax.clear();
                if let Some(v) = val {
                    for entry in v.split(',').filter(|e| !e.is_empty()) {
                        if let Some((cmd, limit)) = entry.split_once(':') {
                            let parsed_limit = if limit.is_empty() {
                                None
                            } else {
                                limit.parse::<usize>().ok()
                            };
                            self.targmax.insert(cmd.to_ascii_uppercase(), parsed_limit);
                        }
                    }
                }
            }
            "WHOX" => {
                self.whox = true;
            }
            _ => {}
        }
    }

    /// Returns `true` if `target` starts with one of the server's `CHANTYPES`.
    #[must_use]
    pub fn is_channel(&self, target: &str) -> bool {
        target
            .chars()
            .next()
            .is_some_and(|ch| self.chantypes.contains(&ch))
    }

    /// Strips any leading channel membership prefix symbols (supports `multi-prefix`).
    #[must_use]
    pub fn strip_nick_prefixes<'a>(&self, raw: &'a str) -> (Vec<char>, &'a str) {
        let mut prefixes = Vec::new();
        let mut idx = 0;
        for ch in raw.chars() {
            if self.prefixes.iter().any(|p| p.symbol == ch) {
                prefixes.push(ch);
                idx += ch.len_utf8();
            } else {
                break;
            }
        }
        (prefixes, &raw[idx..])
    }

    /// Maps a channel membership mode character (e.g., `'o'`) to its prefix symbol (e.g., `'@'`).
    #[must_use]
    pub fn prefix_symbol_for_mode(&self, mode: char) -> Option<char> {
        self.prefixes
            .iter()
            .find(|p| p.mode == mode)
            .map(|p| p.symbol)
    }

    /// Returns the rank index of a prefix symbol (lower = higher privilege).
    #[must_use]
    pub fn prefix_rank(&self, symbol: char) -> usize {
        self.prefixes
            .iter()
            .position(|p| p.symbol == symbol)
            .unwrap_or(usize::MAX)
    }
}

fn parse_prefix_token(raw: &str) -> Option<Vec<PrefixSpec>> {
    let rest = raw.strip_prefix('(')?;
    let (modes, symbols) = rest.split_once(')')?;
    let m_chars: Vec<char> = modes.chars().collect();
    let s_chars: Vec<char> = symbols.chars().collect();
    if m_chars.len() != s_chars.len() {
        return None;
    }
    Some(
        m_chars
            .into_iter()
            .zip(s_chars)
            .map(|(mode, symbol)| PrefixSpec { mode, symbol })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_isupport_tokens_and_negation() {
        let mut caps = ServerCapabilities::default();
        caps.apply_tokens(&[
            "PREFIX=(qaohv)~&@%+".into(),
            "CHANTYPES=#".into(),
            "CHANMODES=Ibe,k,fl,imnpst".into(),
            "CASEMAPPING=ascii".into(),
            "NETWORK=Libera.Chat".into(),
            "LINELEN=1024".into(),
            "TARGMAX=PRIVMSG:4,NOTICE:4,JOIN:".into(),
            "WHOX".into(),
        ]);

        assert_eq!(caps.casemapping, CaseMapping::Ascii);
        assert_eq!(caps.network.as_deref(), Some("Libera.Chat"));
        assert_eq!(caps.linelen, 1024);
        assert!(caps.whox);
        assert!(caps.is_channel("#rust"));
        assert!(!caps.is_channel("&local"));
        assert_eq!(caps.targmax.get("PRIVMSG"), Some(&Some(4)));
        assert_eq!(caps.targmax.get("JOIN"), Some(&None));
        assert_eq!(caps.prefix_symbol_for_mode('q'), Some('~'));
        assert_eq!(
            caps.strip_nick_prefixes("@+alice"),
            (vec!['@', '+'], "alice")
        );

        caps.apply_tokens(&["-WHOX".into(), "-NETWORK".into()]);
        assert!(!caps.whox);
        assert_eq!(caps.network, None);
    }
}
