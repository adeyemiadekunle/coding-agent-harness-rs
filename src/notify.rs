//! Tells the user that Kestrel is done or needs an answer, if they are doing something else.

use serde::{Deserialize, Serialize};
use std::io::IsTerminal;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How the user learns that Kestrel is done or needs an answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Notify {
    /// A notification on the desktop, and the sound of the terminal.
    #[default]
    Desktop,
    /// Only the sound of the terminal.
    Bell,
    Off,
}

/// Whoever typed something this recently is still looking.
const AWAY_AFTER: Duration = Duration::from_secs(10);

struct State {
    how: Notify,
    /// When the user last typed something.
    seen: Instant,
    /// Whether the terminal has the focus, if it tells.
    focus: Option<bool>,
}

impl State {
    fn is_away(&self) -> bool {
        self.focus
            .map_or(self.seen.elapsed() > AWAY_AFTER, |focus| !focus)
    }
}

/// Nothing is sent until [`start`], so programs with Kestrel inside stay quiet.
static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with_state<T>(change: impl FnOnce(&mut State) -> T) -> Option<T> {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.as_mut().map(change)
}

pub fn start(how: Notify) {
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(State {
        how,
        seen: Instant::now(),
        focus: None,
    });
}

/// The user has typed something.
pub(crate) fn seen() {
    with_state(|state| state.seen = Instant::now());
}

/// The terminal has gained or lost the focus.
pub(crate) fn focus(has: bool) {
    with_state(|state| state.focus = Some(has));
}

/// Sounds the bell of the terminal, unless the user does not want it.
pub(crate) fn ring() {
    if with_state(|state| state.how != Notify::Off) == Some(true) {
        let _ = crate::clipboard::tell_terminal("\x07");
    }
}

/// Shows a notification, if the user wants it and is not looking.
pub(crate) fn show(text: &str) {
    if with_state(|state| state.how == Notify::Desktop && state.is_away()) != Some(true) {
        return;
    }
    // It can have the name of a folder in it.
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    match way(|name| std::env::var(name).ok(), std::env::consts::OS) {
        Way::Terminal(sequence) => {
            let _ = crate::clipboard::tell_terminal(&sequence(&text));
        }
        Way::Program(program, args) => {
            let child = Command::new(program)
                .args(args)
                .arg(text)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            if let Ok(mut child) = child {
                std::thread::spawn(move || child.wait());
            }
        }
        Way::None => {}
    }
}

/// For the commands that write one line after the other: a sound and a notification, if the user
/// is not looking.
pub(crate) fn tell(text: &str) {
    if std::io::stderr().is_terminal() && with_state(|state| state.is_away()) == Some(true) {
        ring();
        show(text);
        // The next one only comes after they have been away for a while again.
        seen();
    }
}

/// A `kestrel run` in a terminal has ended.
pub fn run_ended() {
    tell("Kestrel is done");
}

enum Way {
    /// What to send to the terminal, which shows the notification. This works over SSH too.
    Terminal(fn(&str) -> String),
    /// A program that takes the text as its last argument.
    Program(&'static str, &'static [&'static str]),
    None,
}

fn way(variable: impl Fn(&str) -> Option<String>, os: &str) -> Way {
    let value = |name: &str| variable(name).unwrap_or_default();
    let is_set = |name: &str| !value(name).is_empty();
    // These keep what they do not know from the terminal around them.
    let is_nested = is_set("TMUX") || is_set("STY");
    if !is_nested {
        let (program, term) = (value("TERM_PROGRAM"), value("TERM"));
        if term == "xterm-kitty" {
            return Way::Terminal(|text| format!("\x1b]99;;{text}\x1b\\"));
        }
        if ["iTerm.app", "WezTerm", "ghostty"].contains(&program.as_str())
            || term == "xterm-ghostty"
        {
            return Way::Terminal(|text| format!("\x1b]9;{text}\x07"));
        }
        if term.starts_with("foot") || term.starts_with("rxvt-unicode") {
            return Way::Terminal(|text| format!("\x1b]777;notify;Kestrel;{text}\x1b\\"));
        }
    }
    if is_set("SSH_CONNECTION") || is_set("SSH_TTY") {
        // A program would show it on the other computer.
        return Way::None;
    }
    match os {
        // The text is an argument, so nothing in it runs as a part of the script.
        "macos" => Way::Program(
            "/usr/bin/osascript",
            &[
                "-e",
                "on run argv",
                "-e",
                "display notification (item 1 of argv) with title \"Kestrel\"",
                "-e",
                "end run",
                "--",
            ],
        ),
        "linux" if is_set("DISPLAY") || is_set("WAYLAND_DISPLAY") => {
            Way::Program("notify-send", &["--app-name=Kestrel", "--", "Kestrel"])
        }
        _ => Way::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chosen(set: &[(&str, &str)], os: &str) -> String {
        let find = |name: &str| set.iter().find(|(n, _)| *n == name);
        match way(|name| find(name).map(|(_, value)| value.to_string()), os) {
            Way::Terminal(sequence) => sequence("hi"),
            Way::Program(name, _) => name.into(),
            Way::None => String::new(),
        }
    }

    #[test]
    fn each_terminal_is_told_in_its_own_way() {
        let ssh = ("SSH_TTY", "/dev/pts/1");
        let iterm = ("TERM_PROGRAM", "iTerm.app");
        assert_eq!(chosen(&[iterm], "macos"), "\x1b]9;hi\x07");
        assert_eq!(
            chosen(&[("TERM", "xterm-ghostty"), ssh], "linux"),
            "\x1b]9;hi\x07"
        );
        assert_eq!(
            chosen(&[("TERM", "xterm-kitty")], "linux"),
            "\x1b]99;;hi\x1b\\"
        );
        assert_eq!(
            chosen(&[("TERM", "foot")], "linux"),
            "\x1b]777;notify;Kestrel;hi\x1b\\"
        );
        let apple = ("TERM_PROGRAM", "Apple_Terminal");
        assert_eq!(chosen(&[apple], "macos"), "/usr/bin/osascript");
        assert_eq!(
            chosen(&[iterm, ("TMUX", "x")], "macos"),
            "/usr/bin/osascript"
        );
        assert_eq!(chosen(&[ssh], "macos"), "");
        assert_eq!(chosen(&[("DISPLAY", ":0")], "linux"), "notify-send");
        assert_eq!(chosen(&[], "linux"), "");
        assert_eq!(chosen(&[], "windows"), "");
    }

    #[test]
    fn nobody_is_told_what_they_can_see() {
        let mut state = State {
            how: Notify::Desktop,
            seen: Instant::now(),
            focus: None,
        };
        assert!(!state.is_away());
        state.focus = Some(false);
        assert!(state.is_away());
        state.focus = Some(true);
        state.seen = Instant::now().checked_sub(AWAY_AFTER * 2).unwrap();
        assert!(!state.is_away());
        state.focus = None;
        assert!(state.is_away());
    }
}
