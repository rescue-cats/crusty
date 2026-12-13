use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::config::{NotificationsConfig, OscNotifyMode};
use crate::state::BufferId;

const MAX_NOTIFY_BODY_CHARS: usize = 160;

/// Emits terminal notification escape sequences (BEL, OSC-9, OSC-777) with per-buffer
/// cooldown and strict control-character sanitization so untrusted IRC text cannot inject
/// arbitrary terminal escape sequences.
#[derive(Debug, Clone)]
pub struct Notifier {
    config: NotificationsConfig,
    last_sent: HashMap<BufferId, Instant>,
}

impl Notifier {
    #[must_use]
    pub fn new(config: NotificationsConfig) -> Self {
        Self {
            config,
            last_sent: HashMap::new(),
        }
    }

    /// Returns the raw terminal escape sequence to write to stdout if notifications are
    /// enabled and the per-buffer cooldown has elapsed; returns `None` otherwise.
    pub fn maybe_notify(
        &mut self,
        buffer_id: &BufferId,
        title: &str,
        body: &str,
        now: Instant,
    ) -> Option<String> {
        if !self.config.bell && self.config.osc == OscNotifyMode::None {
            return None;
        }
        let cooldown = Duration::from_secs(self.config.cooldown_secs);
        if cooldown > Duration::ZERO {
            if let Some(&prev) = self.last_sent.get(buffer_id) {
                if now.saturating_duration_since(prev) < cooldown {
                    return None;
                }
            }
        }
        self.last_sent.insert(buffer_id.clone(), now);
        let seq = self.format_sequence(title, body);
        if seq.is_empty() {
            None
        } else {
            Some(seq)
        }
    }

    #[must_use]
    pub fn format_sequence(&self, title: &str, body: &str) -> String {
        let mut out = String::new();
        if self.config.bell {
            out.push('\x07');
        }
        let clean_title = sanitize_osc_field(title, 64, false);
        let clean_body = sanitize_osc_field(body, MAX_NOTIFY_BODY_CHARS, false);
        match self.config.osc {
            OscNotifyMode::None => {}
            OscNotifyMode::Osc9 => {
                // iTerm2 / WezTerm / Ghostty / Windows Terminal OSC-9 notification
                out.push_str("\x1b]9;");
                out.push_str(&clean_title);
                if !clean_body.is_empty() {
                    out.push_str(": ");
                    out.push_str(&clean_body);
                }
                out.push('\x07');
            }
            OscNotifyMode::Osc777 => {
                // rxvt-unicode / VTE / Foot / Kitty OSC-777 desktop notification
                // Semicolons separate title and body in OSC-777, so strip `;` from title.
                let osc777_title = sanitize_osc_field(title, 64, true);
                out.push_str("\x1b]777;notify;");
                out.push_str(&osc777_title);
                out.push(';');
                out.push_str(&clean_body);
                out.push('\x07');
            }
        }
        out
    }
}

/// Strips ASCII control chars, ESC, DEL, and C1 control bytes (`U+0080..=U+009F`) so
/// untrusted IRC payloads cannot break out of OSC sequences.
fn sanitize_osc_field(input: &str, max_chars: usize, strip_semicolon: bool) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for ch in input.chars() {
        if count >= max_chars {
            out.push('…');
            break;
        }
        if ch.is_control() || (strip_semicolon && ch == ';') {
            if ch == '\t' || ch == '\n' || ch == '\r' {
                out.push(' ');
                count += 1;
            }
            continue;
        }
        out.push(ch);
        count += 1;
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notifier_formats_bell_and_osc9_with_sanitization() {
        let mut n = Notifier::new(NotificationsConfig {
            bell: true,
            osc: OscNotifyMode::Osc9,
            cooldown_secs: 5,
        });
        let id = BufferId::new("libera", "#rust");
        let t0 = Instant::now();

        let seq = n
            .maybe_notify(&id, "#rust", "hey \x1b]0;pwned\x07alice!", t0)
            .expect("first notification should fire");
        assert!(seq.starts_with("\x07\x1b]9;#rust: "));
        assert!(!seq.contains("pwned\x07alice")); // BEL inside payload stripped
        assert!(seq.ends_with('\x07'));

        // Within cooldown: suppressed
        assert!(n
            .maybe_notify(&id, "#rust", "second ping", t0 + Duration::from_secs(3))
            .is_none());

        // Different buffer: not suppressed by #rust's cooldown
        let dm = BufferId::new("libera", "bob");
        assert!(n
            .maybe_notify(&dm, "bob", "hi!", t0 + Duration::from_secs(3))
            .is_some());

        // After cooldown: fires again
        assert!(n
            .maybe_notify(&id, "#rust", "later ping", t0 + Duration::from_secs(6))
            .is_some());
    }

    #[test]
    fn notifier_formats_osc777_and_respects_disabled() {
        let n = Notifier::new(NotificationsConfig {
            bell: false,
            osc: OscNotifyMode::Osc777,
            cooldown_secs: 0,
        });
        let seq = n.format_sequence("libera;#rust", "hello world");
        assert_eq!(seq, "\x1b]777;notify;libera#rust;hello world\x07");

        let mut off = Notifier::new(NotificationsConfig {
            bell: false,
            osc: OscNotifyMode::None,
            cooldown_secs: 0,
        });
        assert!(off
            .maybe_notify(&BufferId::new("libera", "#rust"), "t", "b", Instant::now())
            .is_none());
    }
}
