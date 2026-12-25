//! Puts text into the user's clipboard.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use std::io::Write;
use std::process::{Command, Stdio};

/// Programs that take the text on their input, the best one first.
type Programs = &'static [(&'static str, &'static [&'static str])];

/// The programs for this computer. None over SSH, where they would use the clipboard of the other
/// computer.
fn programs(variable: impl Fn(&str) -> Option<String>) -> Programs {
    let is_set = |name: &str| variable(name).is_some_and(|value| !value.is_empty());
    if is_set("SSH_CONNECTION") || is_set("SSH_TTY") {
        &[]
    } else if cfg!(target_os = "macos") {
        &[("/usr/bin/pbcopy", &[])]
    } else if cfg!(windows) {
        // It reads its input in an encoding of its own, so the text comes as Base64.
        &[(
            "powershell",
            &[
                "-NoProfile",
                "-Command",
                "Set-Clipboard -Value ([Text.Encoding]::UTF8.GetString(\
                 [Convert]::FromBase64String([Console]::In.ReadToEnd())))",
            ],
        )]
    } else if is_set("WAYLAND_DISPLAY") {
        &[("wl-copy", &[]), ("xclip", &["-selection", "clipboard"])]
    } else if is_set("DISPLAY") {
        &[
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    } else {
        &[]
    }
}

fn run(program: &str, args: &[&str], text: &str) -> bool {
    let input = match cfg!(windows) {
        true => STANDARD.encode(text).into_bytes(),
        false => text.as_bytes().to_vec(),
    };
    let child = Command::new(program)
        .args(args)
        // Without it, `pbcopy` takes the text for another encoding.
        .env("LC_CTYPE", "UTF-8")
        .stdin(Stdio::piped())
        // Some stay to hand the text out, and must not keep these open.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return false;
    };
    let written = child.stdin.take().map(|mut pipe| pipe.write_all(&input));
    let ended = child.wait().is_ok_and(|status| status.success());
    ended && matches!(written, Some(Ok(())))
}

/// Asks the terminal to do it. Those that do not know this ignore it.
fn for_terminal(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", STANDARD.encode(text))
}

/// Sends a sequence of control characters to the terminal, wherever the output goes.
pub(crate) fn tell_terminal(sequence: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    let mut terminal = std::fs::OpenOptions::new().write(true).open("/dev/tty")?;
    #[cfg(not(unix))]
    let mut terminal = std::io::stdout();
    terminal.write_all(sequence.as_bytes())?;
    terminal.flush()
}

/// Copies a text, and returns what the user should know about how that went, if anything.
pub(crate) fn copy(text: &str) -> Result<Option<&'static str>, String> {
    let programs = programs(|name| std::env::var(name).ok());
    if programs.iter().any(|(name, args)| run(name, args, text)) {
        return Ok(None);
    }
    match tell_terminal(&for_terminal(text)) {
        Ok(()) => Ok(Some(
            "Your terminal was asked to do it. If it is not in the clipboard, your terminal does not \
             allow that; on Linux, `wl-copy` or `xclip` helps.",
        )),
        Err(e) => Err(format!("the clipboard could not be reached: {e}")),
    }
}

/// What `/copy` copies of a reply: all of it, or its last block of code.
pub(crate) fn part_to_copy(reply: Option<&str>, arg: &str) -> Result<String, String> {
    let reply = reply.ok_or("there is no reply to copy yet")?;
    let part = match arg {
        "" => reply.trim().to_string(),
        // Without the end of the last line, or a shell would run it as soon as it is pasted.
        "code" => crate::markdown::last_code(reply)
            .ok_or("the last reply has no block of code")?
            .trim_end()
            .to_string(),
        _ => return Err("use /copy for the last reply, or /copy code for its last code".into()),
    };
    // What is pasted into a terminal should not control it.
    let keep = |c: &char| !c.is_control() || matches!(c, '\n' | '\t');
    Ok(part.chars().filter(keep).collect())
}

/// Copies the reply, or its code, and says so.
pub(crate) fn copy_reply(
    reply: Option<&str>,
    arg: &str,
    copy: impl Fn(&str) -> Result<Option<&'static str>, String>,
) -> Result<String, String> {
    let text = part_to_copy(reply, arg)?;
    let note = copy(&text)?;
    let what = match arg {
        "" => "the last reply",
        _ => "the last code",
    };
    let count = text.lines().count();
    let lines = if count == 1 { "line" } else { "lines" };
    let note = note.map(|note| format!(" {note}")).unwrap_or_default();
    Ok(format!("Copied {what} ({count} {lines}).{note}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_right_part_is_copied() {
        let reply =
            "Two ways:\n```sh\nmake a\n```\nor\n\n  ```\n  make b\n    more\n  ```\n\x1b[31mDone.";
        let copied = |arg: &str| part_to_copy(Some(reply), arg);
        assert_eq!(copied("code").unwrap(), "make b\n  more");
        assert!(copied("").unwrap().ends_with("[31mDone."));
        assert!(!copied("").unwrap().contains('\x1b'));
        assert!(copied("all").unwrap_err().contains("/copy code"));
        assert!(part_to_copy(Some("no code"), "code").is_err());
        assert!(part_to_copy(None, "").is_err());
        let said = copy_reply(Some("one\ntwo"), "", |_| Ok(Some("Look."))).unwrap();
        assert_eq!(said, "Copied the last reply (2 lines). Look.");
    }

    #[test]
    fn over_ssh_the_terminal_copies() {
        assert!(programs(|name| (name == "SSH_TTY").then(|| "/dev/pts/1".into())).is_empty());
        assert_eq!(for_terminal("hé"), "\x1b]52;c;aMOp\x07");
        if cfg!(any(windows, target_os = "macos")) {
            assert_eq!(programs(|_| None).len(), 1);
        } else {
            assert!(programs(|_| None).is_empty());
            let wayland = programs(|name| (name == "WAYLAND_DISPLAY").then(|| "w".into()));
            assert_eq!(wayland[0].0, "wl-copy");
        }
    }

    /// Replaces what is in the clipboard, so it only runs where nobody uses it.
    #[test]
    fn the_system_takes_the_text() {
        if std::env::var_os("KESTREL_TEST_CLIPBOARD").is_none() {
            return;
        }
        let text = "Grüße, 世界 🦅\n\"second\" $line";
        assert_eq!(copy(text), Ok(None));
        let mut read = match cfg!(windows) {
            true => Command::new("powershell"),
            false => Command::new("/usr/bin/pbpaste"),
        };
        if cfg!(windows) {
            let script =
                "[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes((Get-Clipboard -Raw)))";
            read.args(["-NoProfile", "-Command", script]);
        }
        let out = read.env("LC_CTYPE", "UTF-8").output().unwrap().stdout;
        let out = match cfg!(windows) {
            true => STANDARD.decode(out.trim_ascii()).unwrap(),
            false => out,
        };
        assert_eq!(String::from_utf8(out).unwrap(), text);
    }
}
