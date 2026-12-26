//! Lets the user write a message in the editor of their choice.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The editor as a command, which gets the file as its last argument.
fn command(chosen: Option<String>, file: &Path) -> Command {
    let chosen = chosen.filter(|chosen| !chosen.trim().is_empty());
    let standard = if cfg!(windows) { "notepad" } else { "vi" };
    let chosen = chosen.unwrap_or_else(|| standard.into());
    // It may have options, as in `code --wait`, or spaces in its path.
    if cfg!(windows) || Path::new(&chosen).is_file() {
        let is_program = Path::new(&chosen).is_file();
        let mut words = if is_program {
            vec![chosen.as_str()]
        } else {
            chosen.split_whitespace().collect()
        }
        .into_iter();
        let mut command = Command::new(words.next().unwrap_or(standard));
        command.args(words).arg(file);
        return command;
    }
    let mut command = Command::new("sh");
    let script = format!("{chosen} \"$1\"");
    command.args(["-c", &script, "sh"]).arg(file);
    command
}

/// Opens a text in `$VISUAL`, `$EDITOR` or the usual editor, and returns it as it was saved.
pub(crate) fn edit(text: &str) -> Result<String> {
    let chosen = ["VISUAL", "EDITOR"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|chosen| !chosen.trim().is_empty());
    edit_with(chosen, text)
}

struct Private(PathBuf);

impl Drop for Private {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn edit_with(chosen: Option<String>, text: &str) -> Result<String> {
    // A folder that only the user can read, as the editor may keep more files next to this one.
    let dir = Private(std::env::temp_dir().join(format!(
        "kestrel-message-{}",
        crate::own_files::fresh_name()
    )));
    crate::own_files::new_dir(&dir.0)?;
    let file = dir.0.join("message.md");
    std::fs::write(&file, text)?;
    let mut command = command(chosen, &file);
    let name = command.get_program().to_string_lossy().into_owned();
    let status = command
        .status()
        .with_context(|| format!("the editor `{name}` could not be started; set EDITOR"))?;
    if !status.success() {
        anyhow::bail!("the editor ended with an error, so the message stays as it was");
    }
    let text = std::fs::read(&file).context("the message could not be read")?;
    let text = String::from_utf8_lossy(&text).replace("\r\n", "\n");
    Ok(text.trim_end().to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_message_goes_through_the_editor() {
        let with = |editor: &str| edit_with(Some(editor.into()), "one");
        assert_eq!(
            with("f() { printf ' two\\n' >> \"$1\"; }; f").unwrap(),
            "one two"
        );
        assert!(with("false").is_err());
        assert!(with("no-such-editor-here").is_err());
    }
}
