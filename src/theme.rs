//! The colors of the terminal. Everything is drawn in the few colors that every terminal has, and a
//! theme puts others in their place, which are chosen for a background or for a person's eyes.

use ratatui::style::Color;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Theme {
    /// `Dark` or `Light`, by the background of the terminal if it tells.
    #[default]
    Auto,
    /// The terminal's own colors.
    Dark,
    Light,
    /// Blue and orange instead of green and red.
    DarkColorblind,
    LightColorblind,
}

/// For text that is written line by line.
static CHOSEN: Mutex<Theme> = Mutex::new(Theme::Auto);

impl Theme {
    pub const ALL: [Self; 5] = [
        Self::Auto,
        Self::Dark,
        Self::Light,
        Self::DarkColorblind,
        Self::LightColorblind,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dark => "dark",
            Self::Light => "light",
            Self::DarkColorblind => "dark-colorblind",
            Self::LightColorblind => "light-colorblind",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        let is_it = |theme: &Self| theme.as_str().eq_ignore_ascii_case(name.trim());
        Self::ALL.into_iter().find(is_it)
    }

    /// The theme in place of `Auto`.
    pub(crate) fn on(self, is_light: bool) -> Self {
        match self {
            Self::Auto if is_light => Self::Light,
            Self::Auto => Self::Dark,
            chosen => chosen,
        }
    }

    /// The color that is drawn in place of a usual one.
    pub(crate) fn color(self, usual: Color) -> Color {
        let number = match (self, usual) {
            (Self::DarkColorblind, Color::Green) => 39,
            (Self::DarkColorblind, Color::Red) => 208,
            (Self::LightColorblind, Color::Green) => 25,
            (Self::LightColorblind, Color::Red) => 130,
            (Self::Light | Self::LightColorblind, usual) => match usual {
                Color::Green => 28,
                Color::Red => 124,
                Color::Yellow => 94,
                Color::Blue => 19,
                Color::Magenta => 90,
                Color::Cyan => 24,
                Color::DarkGray => 241,
                usual => return usual,
            },
            _ => return usual,
        };
        Color::Indexed(number)
    }

    /// The colors of a cell on the screen: that of its text and that behind it.
    pub(crate) fn cell(self, fg: Color, bg: Color) -> (Color, Color) {
        if !matches!(self, Self::Light | Self::LightColorblind) || bg == Color::Reset {
            return (self.color(fg), self.color(bg));
        }
        match bg {
            // A list on top of the rest.
            Color::DarkGray => (Color::Indexed(16), Color::Indexed(254)),
            // What is chosen.
            bg => (Color::Indexed(231), self.color(bg)),
        }
    }

    /// The same for text with the marks that terminals know, such as `ESC[1;31m`.
    fn text(self, text: String) -> String {
        if self == Self::Dark {
            return text;
        }
        let mut parts = text.split("\x1b[");
        let mut out = parts.next().unwrap_or_default().to_string();
        for part in parts {
            out.push_str("\x1b[");
            let end = part.find(|c: char| c.is_ascii_alphabetic());
            let Some(end) = end.filter(|end| part[*end..].starts_with('m')) else {
                out.push_str(part);
                continue;
            };
            let codes = part[..end].split(';').map(|code| {
                let usual = match code {
                    "31" => Color::Red,
                    "32" => Color::Green,
                    "33" => Color::Yellow,
                    "34" => Color::Blue,
                    "35" => Color::Magenta,
                    "36" => Color::Cyan,
                    _ => return code.to_string(),
                };
                match self.color(usual) {
                    Color::Indexed(number) => format!("38;5;{number}"),
                    _ => code.to_string(),
                }
            });
            out.push_str(&codes.collect::<Vec<_>>().join(";"));
            out.push_str(&part[end..]);
        }
        out
    }
}

/// Uses this theme for lines from now on.
pub fn choose(theme: Theme) {
    *CHOSEN.lock().unwrap_or_else(|e| e.into_inner()) = theme;
}

pub(crate) fn chosen() -> Theme {
    *CHOSEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// A line in the colors of the theme. The terminal is not asked for its background here, as its
/// answer could get between what the user types.
pub(crate) fn styled(text: String) -> String {
    chosen().on(is_light_by_variable()).text(text)
}

/// Some terminals set `COLORFGBG` to the numbers of their colors, such as `0;15`.
fn is_light_by_variable() -> bool {
    std::env::var("COLORFGBG").is_ok_and(|value| is_light_number(&value))
}

fn is_light_number(value: &str) -> bool {
    let last = value.rsplit(';').next().and_then(|n| n.parse::<u8>().ok());
    matches!(last, Some(7 | 9..=15))
}

/// What a terminal answered when it was asked for its background.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Answer {
    pub is_light: Option<bool>,
    /// What the user typed in the meantime.
    pub typed: String,
}

/// Whether `rgb:ffff/ffff/dddd`, as terminals write a color, is a light one.
fn is_light_color(color: &str) -> Option<bool> {
    let rest = color.strip_prefix("rgb:").or(color.strip_prefix("rgba:"))?;
    let mut parts = rest.split('/').map(|part| {
        // One to four digits stand for the same range.
        let most = 16f64.powi(part.len().clamp(1, 4) as i32) - 1.0;
        let value = u32::from_str_radix(part, 16).ok()?;
        Some(f64::from(value) / most)
    });
    let mut next = || parts.next().flatten();
    let (red, green, blue) = (next()?, next()?, next()?);
    Some(0.299 * red + 0.587 * green + 0.114 * blue > 0.5)
}

/// Reads the answers out of what came from the terminal.
#[cfg_attr(not(unix), allow(dead_code))]
fn read_answer(bytes: &[u8]) -> Answer {
    let text = String::from_utf8_lossy(bytes);
    let mut answer = Answer::default();
    let mut rest = &*text;
    while let Some(c) = rest.chars().next() {
        if let Some(color) = rest.strip_prefix("\x1b]11;") {
            let end = color.find(['\x07', '\x1b']).unwrap_or(color.len());
            answer.is_light = is_light_color(&color[..end]);
            let after = &color[end..];
            let after = after.strip_prefix("\x1b\\").unwrap_or(after);
            rest = after.strip_prefix('\x07').unwrap_or(after);
        } else if let Some(sequence) = rest.strip_prefix("\x1b[") {
            let end = sequence.find(|c: char| ('@'..='~').contains(&c));
            rest = end.map_or("", |end| &sequence[end + 1..]);
        } else {
            if !c.is_control() {
                answer.typed.push(c);
            }
            rest = &rest[c.len_utf8()..];
        }
    }
    answer
}

/// Whether everything has come: a terminal that does not know the first question still answers the
/// second one, about what it is.
#[cfg_attr(not(unix), allow(dead_code))]
fn is_complete(bytes: &[u8]) -> bool {
    let start = bytes.windows(3).position(|part| part == b"\x1b[?");
    start.is_some_and(|start| bytes[start + 3..].contains(&b'c'))
}

/// Waits until there is something to read. `poll` cannot do this for a terminal on macOS: it returns
/// at once, and the read then waits forever.
#[cfg(unix)]
fn can_read(fd: std::os::fd::RawFd, limit: std::time::Duration) -> bool {
    if usize::try_from(fd).map_or(true, |fd| fd >= libc::FD_SETSIZE) {
        return false;
    }
    let mut time = libc::timeval {
        tv_sec: limit.as_secs() as _,
        tv_usec: limit.subsec_micros() as _,
    };
    // SAFETY: the set is one of ours, cleared before its use, and `fd` fits into it.
    unsafe {
        let mut wanted: libc::fd_set = std::mem::zeroed();
        libc::FD_ZERO(&mut wanted);
        libc::FD_SET(fd, &mut wanted);
        let none = std::ptr::null_mut();
        libc::select(fd + 1, &mut wanted, none, none, &mut time) > 0
    }
}

/// Asks the terminal for its background. It has to give what is typed at once, without a line end,
/// and nobody else may read from it.
#[cfg(unix)]
pub(crate) fn ask_terminal() -> Answer {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};
    /// Also enough for a computer on the other side of the world.
    const LIMIT: Duration = Duration::from_millis(1000);
    let mut options = std::fs::OpenOptions::new();
    let Ok(mut terminal) = options.read(true).write(true).open("/dev/tty") else {
        return Answer::default();
    };
    let asked = terminal.write_all(b"\x1b]11;?\x1b\\\x1b[c");
    if asked.and_then(|()| terminal.flush()).is_err() {
        return Answer::default();
    }
    let (start, mut came) = (Instant::now(), Vec::new());
    while !is_complete(&came) {
        let left = LIMIT.saturating_sub(start.elapsed());
        if left.is_zero() || !can_read(terminal.as_raw_fd(), left) {
            break;
        }
        let mut part = [0; 256];
        match terminal.read(&mut part) {
            Ok(n) if n > 0 => came.extend_from_slice(&part[..n]),
            _ => break,
        }
    }
    read_answer(&came)
}

/// Windows has no way to wait for such an answer that also works in older consoles.
#[cfg(not(unix))]
pub(crate) fn ask_terminal() -> Answer {
    Answer::default()
}

/// The background, by asking the terminal if the theme depends on it.
pub(crate) fn look() -> Answer {
    if is_light_by_variable() {
        return Answer {
            is_light: Some(true),
            ..Default::default()
        };
    }
    ask_terminal()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminals_tell_their_background() {
        let answer = |text: &str| read_answer(text.as_bytes());
        for (text, is_light) in [
            ("\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b[?62;4c", Some(true)),
            ("\x1b]11;rgb:fdfd/f6f6/e3e3\x07\x1b[?1;2c", Some(true)),
            ("\x1b]11;rgb:1e/1e/2e\x07\x1b[?1;2c", Some(false)),
            (
                "\x1b]11;rgba:0000/2b2b/3636/ffff\x07\x1b[?1;2c",
                Some(false),
            ),
            ("\x1b[?1;2c", None),
            ("\x1b]11;nonsense\x07\x1b[?1;2c", None),
            ("\x1b]11;rgb:ff", None),
            ("", None),
        ] {
            assert_eq!(answer(text).is_light, is_light, "{text:?}");
        }
        // Nothing that the user typed is lost.
        let typed = answer("fix \x1b]11;rgb:0/0/0\x07thé\r\x1b[?1;2c b\x1b[Aug");
        assert_eq!(typed.typed, "fix thé bug");
        assert!(is_complete(b"abc\x1b[?1;2c") && !is_complete(b"\x1b]11;rgb:cc/cc/cc\x07"));
        assert!(is_light_number("0;15") && is_light_number("0;default;15"));
        assert!(!is_light_number("15;0") && !is_light_number("x"));
    }

    #[test]
    fn a_theme_replaces_the_usual_colors() {
        let text = "\x1b[1;31m[error]\x1b[0m no\r\x1b[2K \x1b[36mx";
        assert_eq!(Theme::Dark.text(text.into()), text);
        assert_eq!(
            Theme::Light.text(text.into()),
            "\x1b[1;38;5;124m[error]\x1b[0m no\r\x1b[2K \x1b[38;5;24mx"
        );
        for theme in Theme::ALL {
            assert_eq!(Theme::parse(theme.as_str()), Some(theme));
            let json = serde_json::to_value(theme).unwrap();
            assert_eq!(json, theme.as_str());
        }
        assert_eq!(Theme::parse("pink"), None);
        assert_eq!(Theme::Auto.on(true), Theme::Light);
        assert_eq!(Theme::DarkColorblind.on(true), Theme::DarkColorblind);
    }

    /// Red, green and blue of a color with a number from 16 on.
    fn parts(number: u8) -> [f64; 3] {
        if number >= 232 {
            return [f64::from(8 + (number - 232) * 10); 3];
        }
        let level = |n: u8| if n == 0 { 0.0 } else { f64::from(55 + n * 40) };
        let n = number - 16;
        [level(n / 36), level(n / 6 % 6), level(n % 6)]
    }

    /// By the rules for websites (WCAG), where text needs 4.5 to be easy to read.
    fn contrast(a: Color, b: Color) -> f64 {
        let light = |color: Color| {
            let Color::Indexed(number) = color else {
                panic!("{color:?}")
            };
            let part = |value: f64| match value / 255.0 {
                v if v <= 0.04045 => v / 12.92,
                v => ((v + 0.055) / 1.055).powf(2.4),
            };
            let [red, green, blue] = parts(number).map(part);
            0.2126 * red + 0.7152 * green + 0.0722 * blue
        };
        let (a, b) = (light(a), light(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn all_colors_are_easy_to_read() {
        let (white, black) = (Color::Indexed(231), Color::Indexed(16));
        for theme in [Theme::Light, Theme::LightColorblind] {
            for usual in [
                Color::Green,
                Color::Red,
                Color::Yellow,
                Color::Blue,
                Color::Magenta,
                Color::Cyan,
                Color::DarkGray,
            ] {
                let found = contrast(theme.color(usual), white);
                assert!(found >= 4.5, "{theme:?} {usual:?}: {found}");
                let (fg, bg) = theme.cell(Color::Black, usual);
                assert!(contrast(fg, bg) >= 4.5, "{theme:?} on {usual:?}");
            }
        }
        for usual in [Color::Green, Color::Red] {
            assert!(contrast(Theme::DarkColorblind.color(usual), black) >= 4.5);
        }
    }
}
