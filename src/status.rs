//! The line at the bottom of the terminal that says what the agent is doing, and for how long.

use crate::llm::types::ToolCall;
use serde::Serialize;
use std::io::{IsTerminal, Write};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// What the agent spends its time on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Activity {
    /// The model was asked and has sent nothing yet.
    Waiting,
    Thinking,
    Answering,
    /// The model is writing a tool call, which takes long for a large file.
    PreparingTool,
    RunningTool,
    Planning,
    Compacting,
    CheckingEdits,
    /// The turn failed. A turn that succeeds or is stopped says so with an event of its own.
    Idle,
}

impl Activity {
    /// Words for the user, or nothing when what happens is on the screen anyway.
    pub fn label(self, detail: &str) -> Option<String> {
        Some(match self {
            Self::Waiting => format!("Waiting for {detail}"),
            Self::Thinking => "Thinking".into(),
            Self::PreparingTool | Self::RunningTool => detail.to_string(),
            Self::Planning => format!("Planning with {detail}"),
            Self::Compacting => "Summarizing the conversation".into(),
            Self::CheckingEdits => "Checking the edited code".into(),
            Self::Answering | Self::Idle => return None,
        })
    }
}

/// `12s`, or `2m 5s`; nothing in the first second.
pub(crate) fn seconds(time: Duration) -> String {
    match time.as_secs() {
        0 => String::new(),
        s @ 1..60 => format!(" {s}s"),
        s => format!(" {}m {}s", s / 60, s % 60),
    }
}

/// What the model is doing while it writes a call of this tool.
pub(crate) fn preparing(tool: &str) -> &'static str {
    match tool {
        "edit_file" | "write_file" | "apply_patch" => "Writing code",
        "bash" | "task_start" => "Preparing a command",
        "code_execute" => "Writing a script",
        "subagent" | "subagents_parallel" => "Briefing a subagent",
        "task_plan" => "Planning",
        _ => "Choosing the next step",
    }
}

/// What a tool call does, such as `Reading src/main.rs`.
pub(crate) fn running(calls: &[ToolCall]) -> String {
    let [call] = calls else {
        return format!("Running {} tools", calls.len());
    };
    let (verb, arg) = match call.name.as_str() {
        "read_file" => ("Reading", "path"),
        "edit_file" | "write_file" => ("Editing", "path"),
        "apply_patch" => ("Editing files", ""),
        "list_dir" => ("Looking through", "path"),
        "glob_files" => ("Finding", "pattern"),
        "grep_search" => ("Searching for", "pattern"),
        "repo_map" => ("Mapping the project", ""),
        "bash" | "task_start" => ("Running", "command"),
        "code_execute" => ("Running a script", ""),
        "diagnostics" | "lsp_diagnostics" => ("Checking the code", ""),
        "web_fetch" => ("Reading", "url"),
        "browser" => match call.arguments["action"].as_str() {
            Some("open") => ("Opening", "url"),
            _ => ("Using the browser", ""),
        },
        "web_search" => ("Searching the web for", "query"),
        "subagent" => ("A subagent is working", ""),
        "subagents_parallel" => ("Subagents are working", ""),
        "task_plan" => ("Planning", ""),
        "ask_user" => ("Asking you", ""),
        name => return format!("Using {name}"),
    };
    match call.arguments[arg].as_str().and_then(|a| a.lines().next()) {
        Some(value) if !arg.is_empty() => format!("{verb} {value}"),
        _ if arg.is_empty() => verb.to_string(),
        _ => format!("Using {}", call.name),
    }
}

/// Shortens text so that it stays on one line of the terminal. Characters that may be two columns
/// wide count as two.
pub(crate) fn fit(text: &str, columns: usize) -> String {
    let mut left = columns;
    let mut out = String::new();
    for c in text.chars().filter(|c| !c.is_control()) {
        let width = if c.is_ascii() { 1 } else { 2 };
        if left < width + 2 {
            return out + "…";
        }
        left -= width;
        out.push(c);
    }
    out
}

/// When a note is printed where a line cannot be kept up to date.
fn note_after(notes: u64) -> Duration {
    Duration::from_secs(match notes {
        0 => 10,
        1 => 30,
        n => (n - 1) * 60,
    })
}

/// Whether text for this place may have colors: a terminal, unless the user wants none.
fn has_colors(is_terminal: bool) -> bool {
    is_terminal && !no_color()
}

/// See <https://no-color.org>.
pub(crate) fn no_color() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
}

/// The text without its colors, if the place it goes to should have none.
pub(crate) fn styled(text: String, to_stdout: bool) -> String {
    let is_terminal = match to_stdout {
        true => std::io::stdout().is_terminal(),
        false => std::io::stderr().is_terminal(),
    };
    match has_colors(is_terminal) {
        true => crate::theme::styled(text),
        false => without_styles(&text),
    }
}

fn without_styles(text: &str) -> String {
    let mut parts = text.split("\x1b[");
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let end = part.find(|c: char| c.is_ascii_alphabetic());
        match end {
            Some(end) if part[end..].starts_with('m') => out.push_str(&part[end + 1..]),
            // Something else, such as clearing the line.
            _ => out.extend(["\x1b[", part]),
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Style {
    /// One line that changes in place.
    Live,
    /// A new line now and then, for output that is not a terminal or that the user types into.
    Notes,
}

impl Style {
    pub(crate) fn for_stderr() -> Self {
        let dumb = std::env::var("TERM").is_ok_and(|t| t == "dumb");
        if std::io::stderr().is_terminal() && !dumb {
            Self::Live
        } else {
            Self::Notes
        }
    }
}

struct Doing {
    label: String,
    since: Instant,
    style: Style,
    notes: u64,
}

#[derive(Default)]
struct Line {
    doing: Option<Doing>,
    /// Whether the line is on the screen now.
    drawn: bool,
    /// How many others are writing to the terminal.
    held: usize,
    frame: usize,
}

impl Line {
    fn erase(&mut self) {
        if std::mem::take(&mut self.drawn) {
            eprint!("\r\x1b[2K");
            let _ = std::io::stderr().flush();
        }
    }

    /// Brings the screen up to date, and says how long that will do.
    fn draw(&mut self) -> Option<Duration> {
        const FRAMES: [char; 8] = ['⣾', '⣽', '⣻', '⢿', '⡿', '⣟', '⣯', '⣷'];
        let doing = self.doing.as_mut().filter(|_| self.held == 0)?;
        let time = doing.since.elapsed();
        if doing.style == Style::Notes {
            let due = note_after(doing.notes);
            if time >= due {
                say_err!(
                    "\x1b[2m[{}…{}]\x1b[0m",
                    fit(&doing.label, 100),
                    seconds(time)
                );
                doing.notes += 1;
            }
            return Some(note_after(doing.notes).saturating_sub(time));
        }
        // Most tools take less than this, and a line that flashes by only distracts.
        const PATIENCE: Duration = Duration::from_millis(200);
        if time < PATIENCE {
            return Some(PATIENCE - time);
        }
        let columns = crossterm::terminal::size().map_or(80, |(w, _)| w as usize);
        let seconds = seconds(time);
        let label = fit(&doing.label, columns.saturating_sub(5 + seconds.len()));
        self.frame += 1;
        let frame = FRAMES[self.frame % FRAMES.len()];
        write_err!("\r\x1b[2K\x1b[36m{frame}\x1b[0m \x1b[2m{label}…{seconds}\x1b[0m");
        let _ = std::io::stderr().flush();
        self.drawn = true;
        Some(Duration::from_millis(120))
    }
}

/// A process has one terminal, so there is one line.
fn line() -> (MutexGuard<'static, Line>, &'static Condvar) {
    static SHARED: OnceLock<(Mutex<Line>, Condvar)> = OnceLock::new();
    let (line, changed) = SHARED.get_or_init(|| {
        std::thread::spawn(|| {
            let (mut line, changed) = self::line();
            loop {
                line = match line.draw() {
                    Some(wait) => changed.wait_timeout(line, wait).unwrap().0,
                    None => changed.wait(line).unwrap(),
                };
            }
        });
        Default::default()
    });
    (line.lock().unwrap(), changed)
}

/// Shows what the agent does from now on, or nothing.
pub(crate) fn show(label: Option<String>, style: Style) {
    let (mut line, changed) = line();
    line.erase();
    line.doing = label.map(|label| Doing {
        label,
        since: Instant::now(),
        style,
        notes: 0,
    });
    changed.notify_all();
}

/// Keeps the line off the screen while something else is written there.
pub(crate) struct Hold(());

pub(crate) fn hold() -> Hold {
    let (mut line, _) = line();
    line.erase();
    line.held += 1;
    Hold(())
}

impl Drop for Hold {
    fn drop(&mut self) {
        let (mut line, changed) = line();
        line.held -= 1;
        changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "1".into(),
            name: name.into(),
            arguments,
            thought_signature: None,
        }
    }

    #[test]
    fn tool_calls_are_described_in_words() {
        for (name, args, expected) in [
            ("read_file", json!({"path": "a.rs"}), "Reading a.rs"),
            (
                "bash",
                json!({"command": "cargo test\nls"}),
                "Running cargo test",
            ),
            ("bash", json!({}), "Using bash"),
            ("code_execute", json!({"code": "x"}), "Running a script"),
            ("ask_user", json!({"question": "Why?"}), "Asking you"),
            ("mcp__x__y", json!({"path": "a"}), "Using mcp__x__y"),
        ] {
            assert_eq!(running(&[call(name, args)]), expected);
        }
        let two = [call("bash", json!({})), call("bash", json!({}))];
        assert_eq!(running(&two), "Running 2 tools");
    }

    #[test]
    fn the_line_fits_the_terminal_and_cannot_control_it() {
        assert_eq!(fit("short", 20), "short");
        assert_eq!(fit("a\x1b[2Jb\n", 20), "a[2Jb");
        for text in ["x".repeat(50), "漢".repeat(50)] {
            let columns: usize = fit(&text, 20)
                .chars()
                .map(|c| if c.is_ascii() || c == '…' { 1 } else { 2 })
                .sum();
            assert!(columns <= 20, "{columns}");
        }
        assert_eq!(fit("anything", 0), "…");
    }

    #[test]
    fn times_and_notes() {
        let at = |s| seconds(Duration::from_secs(s));
        assert_eq!([at(0), at(9), at(125)], ["", " 9s", " 2m 5s"]);
        let due: Vec<u64> = (0..5).map(|n| note_after(n).as_secs()).collect();
        assert_eq!(due, [10, 30, 60, 120, 180]);
    }

    #[test]
    fn styles_can_be_left_out() {
        let text = "\x1b[1;31m[error]\x1b[0m no\r\x1b[2K end";
        assert_eq!(without_styles(text), "[error] no\r\x1b[2K end");
    }
}
