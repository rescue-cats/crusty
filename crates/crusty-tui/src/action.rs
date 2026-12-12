use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::config::KeybindingsConfig;

/// Unified UI & keyboard action enum per `docs/tui.md` & ADR-0001.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    NextBuffer,
    PrevBuffer,
    NextUnread,
    ToggleCollapseNetwork,
    FocusLeft,
    FocusRight,
    FocusChat,
    ToggleBufferTree,
    ToggleNicklist,
    ScrollUp(usize),
    ScrollDown(usize),
    ScrollToBottom,
    LoadOlderHistory,

    InsertChar(char),
    InsertNewline,
    Backspace,
    Delete,
    CursorLeft,
    CursorRight,
    CursorHome,
    CursorEnd,
    KillToEnd,
    DeleteWordBack,
    HistoryPrev,
    HistoryNext,
    TabComplete,
    TabCompletePrev,
    SubmitInput,

    MarkRead,
    CloseBufferStart,
    CloseBufferConfirm,
    Detach,
    Quit,
    RunCommand(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct KeyCombo {
    code: KeyCodeOrd,
    modifiers: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum KeyCodeOrd {
    Char(char),
    Enter,
    Tab,
    BackTab,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Esc,
}

impl KeyCombo {
    fn from_event(ev: KeyEvent) -> Option<Self> {
        let code = match ev.code {
            KeyCode::Char(c) => KeyCodeOrd::Char(c.to_ascii_lowercase()),
            KeyCode::Enter => KeyCodeOrd::Enter,
            KeyCode::Tab => KeyCodeOrd::Tab,
            KeyCode::BackTab => KeyCodeOrd::BackTab,
            KeyCode::Backspace => KeyCodeOrd::Backspace,
            KeyCode::Delete => KeyCodeOrd::Delete,
            KeyCode::Left => KeyCodeOrd::Left,
            KeyCode::Right => KeyCodeOrd::Right,
            KeyCode::Up => KeyCodeOrd::Up,
            KeyCode::Down => KeyCodeOrd::Down,
            KeyCode::Home => KeyCodeOrd::Home,
            KeyCode::End => KeyCodeOrd::End,
            KeyCode::PageUp => KeyCodeOrd::PageUp,
            KeyCode::PageDown => KeyCodeOrd::PageDown,
            KeyCode::Esc => KeyCodeOrd::Esc,
            _ => return None,
        };
        let mut mods = 0u8;
        if ev.modifiers.contains(KeyModifiers::CONTROL) {
            mods |= 1;
        }
        if ev.modifiers.contains(KeyModifiers::ALT) {
            mods |= 2;
        }
        if ev.modifiers.contains(KeyModifiers::SHIFT) && !matches!(ev.code, KeyCode::Char(_)) {
            mods |= 4;
        }
        Some(Self {
            code,
            modifiers: mods,
        })
    }

    fn parse(spec: &str) -> Option<Self> {
        let mut mods = 0u8;
        let mut key_part = None;
        for part in spec.split('+').map(|p| p.trim().to_ascii_lowercase()) {
            match part.as_str() {
                "ctrl" | "control" => mods |= 1,
                "alt" | "meta" => mods |= 2,
                "shift" => mods |= 4,
                other => key_part = Some(other.to_string()),
            }
        }
        let key_str = key_part?;
        let code = match key_str.as_str() {
            "enter" | "return" => KeyCodeOrd::Enter,
            "tab" => KeyCodeOrd::Tab,
            "backtab" => KeyCodeOrd::BackTab,
            "backspace" | "bs" => KeyCodeOrd::Backspace,
            "delete" | "del" => KeyCodeOrd::Delete,
            "left" => KeyCodeOrd::Left,
            "right" => KeyCodeOrd::Right,
            "up" => KeyCodeOrd::Up,
            "down" => KeyCodeOrd::Down,
            "home" => KeyCodeOrd::Home,
            "end" => KeyCodeOrd::End,
            "pageup" | "pgup" => KeyCodeOrd::PageUp,
            "pagedown" | "pgdn" => KeyCodeOrd::PageDown,
            "esc" | "escape" => KeyCodeOrd::Esc,
            s if s.chars().count() == 1 => {
                // Shift on printable chars is already reflected in char casing
                mods &= !4;
                KeyCodeOrd::Char(s.chars().next()?)
            }
            _ => return None,
        };
        Some(Self {
            code,
            modifiers: mods,
        })
    }
}

/// Maps terminal [`KeyEvent`]s into [`Action`]s using configurable presets (`emacs` | `vim`)
/// plus TOML overrides.
#[derive(Debug, Clone)]
pub struct Keymap {
    bindings: BTreeMap<KeyCombo, Action>,
}

impl Keymap {
    #[must_use]
    pub fn from_config(cfg: &KeybindingsConfig) -> Self {
        let mut map = match cfg.preset.to_ascii_lowercase().as_str() {
            "vim" => Self::vim_preset(),
            _ => Self::emacs_preset(),
        };

        for (combo_str, action_str) in &cfg.overrides {
            if let (Some(combo), Some(action)) =
                (KeyCombo::parse(combo_str), parse_action_name(action_str))
            {
                map.bindings.insert(combo, action);
            }
        }
        map
    }

    #[must_use]
    pub fn emacs_preset() -> Self {
        let mut b = BTreeMap::new();
        let pairs = [
            ("ctrl+c", Action::Detach),
            ("ctrl+q", Action::Quit),
            ("ctrl+b", Action::ToggleBufferTree),
            ("ctrl+u", Action::ToggleNicklist),
            ("alt+down", Action::NextBuffer),
            ("alt+up", Action::PrevBuffer),
            ("alt+a", Action::NextUnread),
            ("alt+left", Action::FocusLeft),
            ("alt+right", Action::FocusRight),
            ("esc", Action::FocusChat),
            ("ctrl+n", Action::NextBuffer),
            ("ctrl+p", Action::PrevBuffer),
            ("pageup", Action::ScrollUp(10)),
            ("pagedown", Action::ScrollDown(10)),
            ("alt+end", Action::ScrollToBottom),
            ("ctrl+a", Action::CursorHome),
            ("ctrl+e", Action::CursorEnd),
            ("ctrl+k", Action::KillToEnd),
            ("ctrl+w", Action::DeleteWordBack),
            ("home", Action::CursorHome),
            ("end", Action::CursorEnd),
            ("left", Action::CursorLeft),
            ("right", Action::CursorRight),
            ("up", Action::HistoryPrev),
            ("down", Action::HistoryNext),
            ("backspace", Action::Backspace),
            ("delete", Action::Delete),
            ("tab", Action::TabComplete),
            ("backtab", Action::TabCompletePrev),
            ("enter", Action::SubmitInput),
            ("alt+enter", Action::InsertNewline),
            ("ctrl+l", Action::MarkRead),
            ("ctrl+x", Action::CloseBufferStart),
            ("ctrl+y", Action::CloseBufferConfirm),
        ];
        for (spec, act) in pairs {
            if let Some(combo) = KeyCombo::parse(spec) {
                b.insert(combo, act);
            }
        }
        Self { bindings: b }
    }

    #[must_use]
    pub fn vim_preset() -> Self {
        let mut map = Self::emacs_preset();
        let overrides = [
            ("alt+j", Action::NextBuffer),
            ("alt+k", Action::PrevBuffer),
            ("alt+h", Action::FocusLeft),
            ("alt+l", Action::FocusRight),
            ("ctrl+d", Action::ScrollDown(10)),
            ("ctrl+f", Action::ScrollDown(20)),
            ("ctrl+u", Action::ScrollUp(10)),
            ("ctrl+b", Action::ScrollUp(20)),
            ("alt+b", Action::ToggleBufferTree),
            ("alt+u", Action::ToggleNicklist),
        ];
        for (spec, act) in overrides {
            if let Some(combo) = KeyCombo::parse(spec) {
                map.bindings.insert(combo, act);
            }
        }
        map
    }

    /// Translates a [`KeyEvent`] into an [`Action`].
    #[must_use]
    pub fn resolve(&self, ev: KeyEvent) -> Option<Action> {
        if let Some(combo) = KeyCombo::from_event(ev) {
            if let Some(act) = self.bindings.get(&combo) {
                return Some(act.clone());
            }
        }

        // Plain printable character insertion (no Ctrl/Alt modifiers)
        if let KeyCode::Char(c) = ev.code {
            if !ev
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                return Some(Action::InsertChar(c));
            }
        }
        None
    }
}

impl Default for Keymap {
    fn default() -> Self {
        Self::emacs_preset()
    }
}

/// Parses a snake_case action string from `tui.toml` `[keybindings]`.
#[must_use]
pub fn parse_action_name(name: &str) -> Option<Action> {
    let trimmed = name.trim();
    if let Some(cmd) = trimmed.strip_prefix("run:") {
        return Some(Action::RunCommand(cmd.trim().to_string()));
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "next_buffer" => Some(Action::NextBuffer),
        "prev_buffer" => Some(Action::PrevBuffer),
        "next_unread" => Some(Action::NextUnread),
        "toggle_collapse_network" => Some(Action::ToggleCollapseNetwork),
        "focus_left" => Some(Action::FocusLeft),
        "focus_right" => Some(Action::FocusRight),
        "focus_chat" => Some(Action::FocusChat),
        "toggle_buffer_tree" => Some(Action::ToggleBufferTree),
        "toggle_nicklist" => Some(Action::ToggleNicklist),
        "scroll_up" => Some(Action::ScrollUp(10)),
        "scroll_down" => Some(Action::ScrollDown(10)),
        "scroll_to_bottom" => Some(Action::ScrollToBottom),
        "load_older_history" => Some(Action::LoadOlderHistory),
        "mark_read" => Some(Action::MarkRead),
        "close_buffer_start" => Some(Action::CloseBufferStart),
        "close_buffer_confirm" => Some(Action::CloseBufferConfirm),
        "detach" => Some(Action::Detach),
        "quit" => Some(Action::Quit),
        "tab_complete" => Some(Action::TabComplete),
        "tab_complete_prev" => Some(Action::TabCompletePrev),
        "submit" => Some(Action::SubmitInput),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_presets_and_custom_overrides() {
        let mut cfg = KeybindingsConfig {
            preset: "vim".into(),
            overrides: BTreeMap::new(),
        };
        cfg.overrides
            .insert("ctrl+t".into(), "toggle_nicklist".into());
        let km = Keymap::from_config(&cfg);

        assert_eq!(
            km.resolve(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::ALT)),
            Some(Action::NextBuffer)
        );
        assert_eq!(
            km.resolve(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)),
            Some(Action::ToggleNicklist)
        );
        assert_eq!(
            km.resolve(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            Some(Action::InsertChar('a'))
        );
    }
}
