use ratatui::style::Color;

use crate::config::ThemeConfig;

/// Resolved semantic color palette for pure Ratatui rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub fg: Color,
    pub bg: Color,
    pub border: Color,
    pub border_focused: Color,
    pub timestamp: Color,
    pub highlight: Color,
    pub unread_divider: Color,
    pub status_bg: Color,
    pub status_fg: Color,
    pub away_fg: Color,
    pub system_fg: Color,
    pub active_buffer_bg: Color,
    pub active_buffer_fg: Color,
    pub nick_palette: Vec<Color>,
}

impl Theme {
    /// Builds a [`Theme`] from a preset name plus optional hex/ANSI overrides from `tui.toml`.
    #[must_use]
    pub fn from_config(cfg: &ThemeConfig) -> Self {
        let mut theme = Self::preset(&cfg.preset);
        if let Some(c) = cfg.fg.as_deref().and_then(parse_color) {
            theme.fg = c;
        }
        if let Some(c) = cfg.bg.as_deref().and_then(parse_color) {
            theme.bg = c;
        }
        if let Some(c) = cfg.border.as_deref().and_then(parse_color) {
            theme.border = c;
        }
        if let Some(c) = cfg.border_focused.as_deref().and_then(parse_color) {
            theme.border_focused = c;
        }
        if let Some(c) = cfg.timestamp.as_deref().and_then(parse_color) {
            theme.timestamp = c;
        }
        if let Some(c) = cfg.highlight.as_deref().and_then(parse_color) {
            theme.highlight = c;
        }
        if let Some(c) = cfg.unread_divider.as_deref().and_then(parse_color) {
            theme.unread_divider = c;
        }
        if let Some(c) = cfg.status_bg.as_deref().and_then(parse_color) {
            theme.status_bg = c;
        }
        if let Some(c) = cfg.status_fg.as_deref().and_then(parse_color) {
            theme.status_fg = c;
        }
        if let Some(ref palette) = cfg.nick_palette {
            let parsed: Vec<Color> = palette.iter().filter_map(|s| parse_color(s)).collect();
            if !parsed.is_empty() {
                theme.nick_palette = parsed;
            }
        }
        theme
    }

    /// Built-in theme presets (`default`, `catppuccin`, `nord`, `minimal`).
    #[must_use]
    pub fn preset(name: &str) -> Self {
        match name.to_ascii_lowercase().as_str() {
            "catppuccin" => Self {
                fg: Color::Rgb(205, 214, 244),
                bg: Color::Reset,
                border: Color::Rgb(88, 91, 112),
                border_focused: Color::Rgb(137, 180, 250),
                timestamp: Color::Rgb(147, 153, 178),
                highlight: Color::Rgb(250, 179, 135),
                unread_divider: Color::Rgb(243, 139, 168),
                status_bg: Color::Rgb(49, 50, 68),
                status_fg: Color::Rgb(205, 214, 244),
                away_fg: Color::Rgb(127, 132, 156),
                system_fg: Color::Rgb(166, 173, 200),
                active_buffer_bg: Color::Rgb(69, 71, 90),
                active_buffer_fg: Color::Rgb(137, 180, 250),
                nick_palette: vec![
                    Color::Rgb(243, 139, 168),
                    Color::Rgb(166, 227, 161),
                    Color::Rgb(249, 226, 175),
                    Color::Rgb(137, 180, 250),
                    Color::Rgb(203, 166, 247),
                    Color::Rgb(148, 226, 213),
                ],
            },
            "nord" => Self {
                fg: Color::Rgb(216, 222, 233),
                bg: Color::Reset,
                border: Color::Rgb(76, 86, 106),
                border_focused: Color::Rgb(136, 192, 208),
                timestamp: Color::Rgb(129, 161, 193),
                highlight: Color::Rgb(235, 203, 139),
                unread_divider: Color::Rgb(191, 97, 106),
                status_bg: Color::Rgb(59, 66, 82),
                status_fg: Color::Rgb(236, 239, 244),
                away_fg: Color::Rgb(76, 86, 106),
                system_fg: Color::Rgb(129, 161, 193),
                active_buffer_bg: Color::Rgb(67, 76, 94),
                active_buffer_fg: Color::Rgb(136, 192, 208),
                nick_palette: vec![
                    Color::Rgb(143, 188, 187),
                    Color::Rgb(136, 192, 208),
                    Color::Rgb(163, 190, 140),
                    Color::Rgb(235, 203, 139),
                    Color::Rgb(208, 135, 112),
                    Color::Rgb(180, 142, 173),
                ],
            },
            "minimal" => Self {
                fg: Color::Reset,
                bg: Color::Reset,
                border: Color::DarkGray,
                border_focused: Color::White,
                timestamp: Color::DarkGray,
                highlight: Color::Yellow,
                unread_divider: Color::Red,
                status_bg: Color::DarkGray,
                status_fg: Color::White,
                away_fg: Color::DarkGray,
                system_fg: Color::Gray,
                active_buffer_bg: Color::DarkGray,
                active_buffer_fg: Color::White,
                nick_palette: vec![Color::Cyan, Color::Green, Color::Yellow, Color::Magenta],
            },
            _ => Self {
                fg: Color::Reset,
                bg: Color::Reset,
                border: Color::DarkGray,
                border_focused: Color::Cyan,
                timestamp: Color::DarkGray,
                highlight: Color::LightYellow,
                unread_divider: Color::LightRed,
                status_bg: Color::Blue,
                status_fg: Color::White,
                away_fg: Color::DarkGray,
                system_fg: Color::Gray,
                active_buffer_bg: Color::DarkGray,
                active_buffer_fg: Color::LightCyan,
                nick_palette: vec![
                    Color::Cyan,
                    Color::Green,
                    Color::Yellow,
                    Color::Magenta,
                    Color::LightBlue,
                    Color::LightGreen,
                    Color::LightMagenta,
                    Color::LightCyan,
                ],
            },
        }
    }

    /// Deterministically maps a nickname (case-insensitive) to a color in `nick_palette`.
    #[must_use]
    pub fn nick_color(&self, nick: &str) -> Color {
        if self.nick_palette.is_empty() {
            return self.fg;
        }
        // FNV-1a 64-bit hash for deterministic cross-platform color assignment.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in nick.bytes() {
            hash ^= u64::from(b.to_ascii_lowercase());
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.nick_palette[(hash as usize) % self.nick_palette.len()]
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::preset("default")
    }
}

/// Parses `#rrggbb` hex colors or named ANSI colors.
#[must_use]
pub fn parse_color(spec: &str) -> Option<Color> {
    let s = spec.trim();
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some(Color::Rgb(r, g, b));
        }
        return None;
    }

    match s.to_ascii_lowercase().as_str() {
        "reset" => Some(Color::Reset),
        "black" => Some(Color::Black),
        "red" => Some(Color::Red),
        "green" => Some(Color::Green),
        "yellow" => Some(Color::Yellow),
        "blue" => Some(Color::Blue),
        "magenta" => Some(Color::Magenta),
        "cyan" => Some(Color::Cyan),
        "gray" | "grey" => Some(Color::Gray),
        "dark_gray" | "darkgray" | "dark_grey" => Some(Color::DarkGray),
        "light_red" | "lightred" => Some(Color::LightRed),
        "light_green" | "lightgreen" => Some(Color::LightGreen),
        "light_yellow" | "lightyellow" => Some(Color::LightYellow),
        "light_blue" | "lightblue" => Some(Color::LightBlue),
        "light_magenta" | "lightmagenta" => Some(Color::LightMagenta),
        "light_cyan" | "lightcyan" => Some(Color::LightCyan),
        "white" => Some(Color::White),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_and_named_colors_and_hashes_nicks_deterministically() {
        assert_eq!(parse_color("#ff9e64"), Some(Color::Rgb(255, 158, 100)));
        assert_eq!(parse_color("cyan"), Some(Color::Cyan));
        assert_eq!(parse_color("invalid"), None);

        let theme = Theme::default();
        assert_eq!(theme.nick_color("Alice"), theme.nick_color("alice"));
    }
}
