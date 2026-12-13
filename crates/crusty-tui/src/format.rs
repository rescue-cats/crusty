//! IRC formatting and color parser (mIRC 0–98 palette, hex `\x04`, and style toggles).
//!
//! Converts raw IRC wire text containing control codes (`\x02`, `\x03`, `\x04`, `\x0F`,
//! `\x11`, `\x16`, `\x1D`, `\x1E`, `\x1F`) into styled [`ratatui::text::Span`] sequences
//! while stripping stray non-printable control characters so terminal rendering stays clean.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

const BOLD: u8 = 0x02;
const COLOR: u8 = 0x03;
const HEX_COLOR: u8 = 0x04;
const RESET: u8 = 0x0F;
const MONOSPACE: u8 = 0x11;
const REVERSE: u8 = 0x16;
const ITALIC: u8 = 0x1D;
const STRIKETHROUGH: u8 = 0x1E;
const UNDERLINE: u8 = 0x1F;

/// Parses IRC formatting codes in `text` into styled [`Span`]s starting from `base`.
///
/// Guarantees that no raw IRC control bytes remain in the emitted spans.
#[must_use]
pub fn parse_irc_text(text: &str, base: Style) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut current = String::new();
    let mut style = base;

    let bytes = text.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            BOLD => {
                flush(&mut spans, &mut current, style);
                toggle_modifier(&mut style, Modifier::BOLD);
                i += 1;
            }
            ITALIC => {
                flush(&mut spans, &mut current, style);
                toggle_modifier(&mut style, Modifier::ITALIC);
                i += 1;
            }
            UNDERLINE => {
                flush(&mut spans, &mut current, style);
                toggle_modifier(&mut style, Modifier::UNDERLINED);
                i += 1;
            }
            STRIKETHROUGH => {
                flush(&mut spans, &mut current, style);
                toggle_modifier(&mut style, Modifier::CROSSED_OUT);
                i += 1;
            }
            REVERSE => {
                flush(&mut spans, &mut current, style);
                toggle_modifier(&mut style, Modifier::REVERSED);
                i += 1;
            }
            MONOSPACE => {
                // Terminal output is already monospace; strip the toggle cleanly.
                i += 1;
            }
            RESET => {
                flush(&mut spans, &mut current, style);
                style = base;
                i += 1;
            }
            COLOR => {
                flush(&mut spans, &mut current, style);
                i += 1;
                if let Some((fg_code, consumed)) = parse_two_digit_u8(&bytes[i..]) {
                    i += consumed;
                    style.fg = mirc_color(fg_code).or(base.fg);
                    if bytes.get(i) == Some(&b',') {
                        if let Some((bg_code, bg_consumed)) = parse_two_digit_u8(&bytes[i + 1..]) {
                            i += 1 + bg_consumed;
                            style.bg = mirc_color(bg_code).or(base.bg);
                        }
                    }
                } else {
                    // Bare `\x03` resets foreground and background colors while preserving modifiers.
                    style.fg = base.fg;
                    style.bg = base.bg;
                }
            }
            HEX_COLOR => {
                flush(&mut spans, &mut current, style);
                i += 1;
                if let Some(fg) = parse_hex_rgb(&bytes[i..]) {
                    i += 6;
                    style.fg = Some(fg);
                    if bytes.get(i) == Some(&b',') {
                        if let Some(bg) = parse_hex_rgb(&bytes[i + 1..]) {
                            i += 7;
                            style.bg = Some(bg);
                        }
                    }
                } else {
                    style.fg = base.fg;
                    style.bg = base.bg;
                }
            }
            // Strip any other stray C0 / DEL control bytes so they never corrupt the terminal.
            0x00..=0x1F | 0x7F => {
                i += 1;
            }
            _ => {
                // Copy full UTF-8 character safely.
                let ch = text[i..].chars().next().unwrap();
                current.push(ch);
                i += ch.len_utf8();
            }
        }
    }

    flush(&mut spans, &mut current, style);
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

fn flush(spans: &mut Vec<Span<'static>>, current: &mut String, style: Style) {
    if !current.is_empty() {
        spans.push(Span::styled(std::mem::take(current), style));
    }
}

fn toggle_modifier(style: &mut Style, modifier: Modifier) {
    if style.add_modifier.contains(modifier) {
        style.add_modifier.remove(modifier);
        style.sub_modifier.insert(modifier);
    } else {
        style.sub_modifier.remove(modifier);
        style.add_modifier.insert(modifier);
    }
}

fn parse_two_digit_u8(slice: &[u8]) -> Option<(u8, usize)> {
    let d1 = *slice.first()?;
    if !d1.is_ascii_digit() {
        return None;
    }
    let v1 = d1 - b'0';
    if let Some(&d2) = slice.get(1) {
        if d2.is_ascii_digit() {
            return Some((v1 * 10 + (d2 - b'0'), 2));
        }
    }
    Some((v1, 1))
}

fn parse_hex_rgb(slice: &[u8]) -> Option<Color> {
    if slice.len() < 6 {
        return None;
    }
    let s = std::str::from_utf8(&slice[..6]).ok()?;
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some(Color::Rgb(r, g, b))
}

/// Maps mIRC 0–98 color numbers to [`Color`]; `99` (default/transparent) returns `None`.
fn mirc_color(code: u8) -> Option<Color> {
    match code {
        // Standard 16 mIRC colors
        0 => Some(Color::White),
        1 => Some(Color::Black),
        2 => Some(Color::Blue),
        3 => Some(Color::Green),
        4 => Some(Color::LightRed),
        5 => Some(Color::Red),
        6 => Some(Color::Magenta),
        7 => Some(Color::Yellow),
        8 => Some(Color::LightYellow),
        9 => Some(Color::LightGreen),
        10 => Some(Color::Cyan),
        11 => Some(Color::LightCyan),
        12 => Some(Color::LightBlue),
        13 => Some(Color::LightMagenta),
        14 => Some(Color::DarkGray),
        15 => Some(Color::Gray),
        // Extended 99-color mIRC palette (16..=98)
        16..=98 => {
            let (r, g, b) = EXTENDED_PALETTE[(code - 16) as usize];
            Some(Color::Rgb(r, g, b))
        }
        // 99 = default / reset
        _ => None,
    }
}

/// Standard extended mIRC RGB palette (codes 16–98) per `modern.ircdocs.horse/formatting.html`.
const EXTENDED_PALETTE: [(u8, u8, u8); 83] = [
    (0x47, 0x00, 0x00), // 16
    (0x47, 0x21, 0x00), // 17
    (0x47, 0x47, 0x00), // 18
    (0x32, 0x47, 0x00), // 19
    (0x00, 0x47, 0x00), // 20
    (0x00, 0x47, 0x2c), // 21
    (0x00, 0x47, 0x47), // 22
    (0x00, 0x27, 0x47), // 23
    (0x00, 0x00, 0x47), // 24
    (0x2e, 0x00, 0x47), // 25
    (0x47, 0x00, 0x47), // 26
    (0x47, 0x00, 0x2a), // 27
    (0x74, 0x00, 0x00), // 28
    (0x74, 0x3a, 0x00), // 29
    (0x74, 0x74, 0x00), // 30
    (0x51, 0x74, 0x00), // 31
    (0x00, 0x74, 0x00), // 32
    (0x00, 0x74, 0x49), // 33
    (0x00, 0x74, 0x74), // 34
    (0x00, 0x40, 0x74), // 35
    (0x00, 0x00, 0x74), // 36
    (0x4b, 0x00, 0x74), // 37
    (0x74, 0x00, 0x74), // 38
    (0x74, 0x00, 0x45), // 39
    (0xb5, 0x00, 0x00), // 40
    (0xb5, 0x63, 0x00), // 41
    (0xb5, 0xb5, 0x00), // 42
    (0x7d, 0xb5, 0x00), // 43
    (0x00, 0xb5, 0x00), // 44
    (0x00, 0xb5, 0x71), // 45
    (0x00, 0xb5, 0xb5), // 46
    (0x00, 0x63, 0xb5), // 47
    (0x00, 0x00, 0xb5), // 48
    (0x75, 0x00, 0xb5), // 49
    (0xb5, 0x00, 0xb5), // 50
    (0xb5, 0x00, 0x6b), // 51
    (0xff, 0x00, 0x00), // 52
    (0xff, 0x8c, 0x00), // 53
    (0xff, 0xff, 0x00), // 54
    (0xb2, 0xff, 0x00), // 55
    (0x00, 0xff, 0x00), // 56
    (0x00, 0xff, 0xa0), // 57
    (0x00, 0xff, 0xff), // 58
    (0x00, 0x8c, 0xff), // 59
    (0x00, 0x00, 0xff), // 60
    (0xa5, 0x00, 0xff), // 61
    (0xff, 0x00, 0xff), // 62
    (0xff, 0x00, 0x98), // 63
    (0xff, 0x59, 0x59), // 64
    (0xff, 0xb4, 0x59), // 65
    (0xff, 0xff, 0x71), // 66
    (0xcf, 0xff, 0x60), // 67
    (0x6f, 0xff, 0x6f), // 68
    (0x65, 0xff, 0xc9), // 69
    (0x6d, 0xff, 0xff), // 70
    (0x59, 0xb4, 0xff), // 71
    (0x59, 0x59, 0xff), // 72
    (0xc4, 0x59, 0xff), // 73
    (0xff, 0x66, 0xff), // 74
    (0xff, 0x59, 0xbc), // 75
    (0xff, 0x9c, 0x9c), // 76
    (0xff, 0xd3, 0x9c), // 77
    (0xff, 0xff, 0x9c), // 78
    (0xe2, 0xff, 0x9c), // 79
    (0x9c, 0xff, 0x9c), // 80
    (0x9c, 0xff, 0xdb), // 81
    (0x9c, 0xff, 0xff), // 82
    (0x9c, 0xd3, 0xff), // 83
    (0x9c, 0x9c, 0xff), // 84
    (0xdc, 0x9c, 0xff), // 85
    (0xff, 0x9c, 0xff), // 86
    (0xff, 0x94, 0xd3), // 87
    (0x00, 0x00, 0x00), // 88
    (0x13, 0x13, 0x13), // 89
    (0x28, 0x28, 0x28), // 90
    (0x36, 0x36, 0x36), // 91
    (0x4d, 0x4d, 0x4d), // 92
    (0x65, 0x65, 0x65), // 93
    (0x81, 0x81, 0x81), // 94
    (0x9f, 0x9f, 0x9f), // 95
    (0xbc, 0xbc, 0xbc), // 96
    (0xe2, 0xe2, 0xe2), // 97
    (0xff, 0xff, 0xff), // 98
];

/// Finds all `http://` and `https://` URL byte ranges in `text`, trimming trailing
/// sentence punctuation while preserving balanced parentheses (e.g. Wikipedia URLs).
#[must_use]
pub fn find_url_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut search_from = 0usize;

    while search_from < text.len() {
        let slice = &text[search_from..];
        let next_http = slice.find("http://");
        let next_https = slice.find("https://");
        let rel_start = match (next_http, next_https) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let start = search_from + rel_start;
        let tail = &text[start..];
        let raw_end = tail
            .find(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"'))
            .map_or(text.len(), |offset| start + offset);

        let mut end = raw_end;
        while end > start {
            let candidate = &text[start..end];
            let Some(last) = candidate.chars().next_back() else {
                break;
            };
            let should_trim = match last {
                '.' | ',' | ';' | ':' | '!' | '?' | '\'' | ']' | '}' => true,
                ')' => {
                    let opens = candidate.chars().filter(|&c| c == '(').count();
                    let closes = candidate.chars().filter(|&c| c == ')').count();
                    closes > opens
                }
                _ => false,
            };
            if should_trim {
                end -= last.len_utf8();
            } else {
                break;
            }
        }

        let url = &text[start..end];
        let min_len = if url.starts_with("https://") { 9 } else { 8 };
        if url.len() >= min_len {
            ranges.push((start, end));
        }
        search_from = raw_end.max(start + 1);
    }

    ranges
}

/// Splits spans containing `http://` or `https://` URLs and adds `Modifier::UNDERLINED`
/// to each URL segment.
#[must_use]
pub fn style_urls(spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    let mut out = Vec::with_capacity(spans.len());
    for span in spans {
        let text = span.content.as_ref();
        let ranges = find_url_ranges(text);
        if ranges.is_empty() {
            out.push(span);
            continue;
        }
        let base_style = span.style;
        let url_style = base_style.add_modifier(Modifier::UNDERLINED);
        let mut cursor = 0usize;
        for (start, end) in ranges {
            if start > cursor {
                out.push(Span::styled(text[cursor..start].to_string(), base_style));
            }
            out.push(Span::styled(text[start..end].to_string(), url_style));
            cursor = end;
        }
        if cursor < text.len() {
            out.push(Span::styled(text[cursor..].to_string(), base_style));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mirc_colors_and_modifiers() {
        let base = Style::default().fg(Color::Reset);
        let spans = parse_irc_text(
            "plain \x02bold\x02 \x0304,02red on blue\x03 back \x034,literal \x0freset",
            base,
        );

        assert_eq!(spans[0].content, "plain ");
        assert_eq!(spans[0].style, base);

        assert_eq!(spans[1].content, "bold");
        assert!(spans[1].style.add_modifier.contains(Modifier::BOLD));

        assert_eq!(spans[2].content, " ");
        assert!(!spans[2].style.add_modifier.contains(Modifier::BOLD));

        assert_eq!(spans[3].content, "red on blue");
        assert_eq!(spans[3].style.fg, Some(Color::LightRed));
        assert_eq!(spans[3].style.bg, Some(Color::Blue));

        assert_eq!(spans[4].content, " back ");
        assert_eq!(spans[4].style.fg, base.fg);
        assert_eq!(spans[4].style.bg, base.bg);

        assert_eq!(spans[5].content, ",literal ");
        assert_eq!(spans[5].style.fg, Some(Color::LightRed));

        assert_eq!(spans[6].content, "reset");
        assert_eq!(spans[6].style, base);
    }

    #[test]
    fn parses_extended_hex_and_strips_control_bytes() {
        let base = Style::default().fg(Color::Gray);
        let spans = parse_irc_text(
            "\x0352red52\x0399def \x04ff00aa,001122hex\x04 \x1dital\x1funder\x1estrike\x11mono\x07bell",
            base,
        );

        assert_eq!(spans[0].content, "red52");
        assert_eq!(spans[0].style.fg, Some(Color::Rgb(0xff, 0x00, 0x00)));

        assert_eq!(spans[1].content, "def ");
        assert_eq!(spans[1].style.fg, Some(Color::Gray));

        assert_eq!(spans[2].content, "hex");
        assert_eq!(spans[2].style.fg, Some(Color::Rgb(0xff, 0x00, 0xaa)));
        assert_eq!(spans[2].style.bg, Some(Color::Rgb(0x00, 0x11, 0x22)));

        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "red52def hex italunderstrikemonobell");
    }

    #[test]
    fn finds_and_styles_http_and_https_urls_with_punctuation() {
        let text = "Check (https://example.com/a(b)), and http://rust-lang.org/!";
        let ranges = find_url_ranges(text);
        let urls: Vec<&str> = ranges.iter().map(|&(s, e)| &text[s..e]).collect();
        assert_eq!(
            urls,
            vec!["https://example.com/a(b)", "http://rust-lang.org/"]
        );

        let styled = style_urls(parse_irc_text(text, Style::default()));
        assert!(styled
            .iter()
            .any(|s| s.content == "https://example.com/a(b)"
                && s.style.add_modifier.contains(Modifier::UNDERLINED)));
        assert!(styled.iter().any(|s| s.content == "http://rust-lang.org/"
            && s.style.add_modifier.contains(Modifier::UNDERLINED)));
    }
}
