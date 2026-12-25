use crate::llm::types::ToolDefinition;
use crate::policy::ActionKind;
use crate::secrets::{check_overwrite, visible_text};
use crate::tools::{truncate_output, Tool, ToolContext, ToolOutput};
use kestrel_core::shown::ShownFile;
use kestrel_core::vm::MAX_STRING_BYTES;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

/// How `read_file` shows the numbers of lines. They cost about a third of the tokens of a file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum LineNumbers {
    /// `  12 | text`
    #[default]
    Full,
    /// The number, a tab and the text, which is about a tenth less.
    Short,
}

pub struct ReadFileTool;

impl Tool for ReadFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "read_file".into(),
            description: "Read a file from the workspace. Adds 1-indexed line numbers, except inside scripts. Supports optional start_line/end_line, images, PDFs (as text) and Jupyter notebooks (as cells and their outputs).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to file relative to workspace" },
                    "start_line": { "type": "integer", "description": "1-indexed start line (optional)" },
                    "end_line": { "type": "integer", "description": "1-indexed inclusive end line (optional)" }
                },
                "required": ["path"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        read_file(&args, ctx, false)
    }

    // A script that writes back what it read must not add line numbers or lose the middle.
    fn for_scripts(&self) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(ReadExactFile))
    }
}

/// `read_file` as scripts get it: the exact text, complete and without line numbers.
struct ReadExactFile;

impl Tool for ReadExactFile {
    fn definition(&self) -> ToolDefinition {
        ReadFileTool.definition()
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        read_file(&args, ctx, true)
    }
}

fn read_file(args: &Value, ctx: &ToolContext, exact: bool) -> ToolOutput {
    let Some(raw_path) = args.get("path").and_then(|v| v.as_str()) else {
        return ToolOutput::err("missing required argument: path");
    };
    let path = match ctx.policy.resolve_workspace_path(raw_path) {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(e.to_string()),
    };
    if let Err(e) = ctx.policy.check_action(&ActionKind::ReadFile(path.clone())) {
        return ToolOutput::err(e.to_string());
    }
    if !path.is_file() {
        return ToolOutput::err(format!("not a file: {}", path.display()));
    }

    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => return ToolOutput::err(format!("failed reading {}: {e}", path.display())),
    };

    if is_named_like_an_image(&path) {
        match crate::images::from_bytes(&bytes) {
            Ok(image) => {
                return ToolOutput {
                    content: format!("Read image {raw_path} ({} bytes)", bytes.len()),
                    is_error: false,
                    extra_parts: vec![image],
                }
            }
            // It may stand in for the image, as Git LFS does it.
            Err(_) if std::str::from_utf8(&bytes).is_ok() => {}
            Err(why) => {
                return ToolOutput::err(format!("the image {raw_path} cannot be shown: {why}"))
            }
        }
    }

    ctx.opened(&path);
    ctx.checkpoints.mark_seen(&path, &bytes);
    match shown_file(&path, &bytes, exact) {
        Some(Ok(shown)) => return read_shown(args, ctx, raw_path, &shown, exact),
        Some(Err(why)) => {
            return ToolOutput::err(format!("the PDF {raw_path} cannot be read: {why}"))
        }
        None => {}
    }
    if bytes.iter().take(4096).any(|&b| b == 0) {
        return ToolOutput::err(format!(
            "file {} appears to be binary ({} bytes)",
            raw_path,
            bytes.len()
        ));
    }

    if exact && std::str::from_utf8(&bytes).is_err() {
        return ToolOutput::err(format!(
            "{raw_path} is not UTF-8, so a script cannot get its exact text. Change it with a \
                 command instead."
        ));
    }
    if exact && bytes.len() > MAX_STRING_BYTES {
        return ToolOutput::err(format!(
            "{raw_path} has {} bytes, more than a script can hold. Read parts of it with a command.",
            bytes.len()
        ));
    }
    let text = visible_text(&path, String::from_utf8_lossy(&bytes).into_owned());
    read_lines(args, ctx, raw_path, &text, exact)
}

/// A PDF or a notebook as text.
fn shown_file(path: &Path, bytes: &[u8], exact: bool) -> Option<Result<ShownFile, String>> {
    if kestrel_core::pdf::is_pdf(bytes) {
        return Some(kestrel_core::pdf::read(bytes));
    }
    // A script can work with the JSON, and may want to write it back.
    if exact {
        return None;
    }
    let notebook = crate::notebooks::parse(path, std::str::from_utf8(bytes).ok()?)?;
    Some(Ok(notebook.shown()))
}

fn read_shown(
    args: &Value,
    ctx: &ToolContext,
    raw_path: &str,
    shown: &ShownFile,
    exact: bool,
) -> ToolOutput {
    let line = |key: &str| args.get(key).and_then(Value::as_u64);
    // Pictures cost much, so they are shown only one at a time.
    let only = line("start_line").filter(|line_no| line("end_line") == Some(*line_no));
    let picture = shown.pictures.iter().find(|p| Some(p.line as u64) == only);
    let mut out = read_lines(args, ctx, raw_path, &shown.text, exact);
    match picture.map(|picture| crate::images::from_base64(&picture.data)) {
        Some(Ok(image)) => out.extra_parts.push(image),
        Some(Err(why)) => return ToolOutput::err(format!("this picture cannot be shown: {why}")),
        None => {}
    }
    out
}

fn read_lines(
    args: &Value,
    ctx: &ToolContext,
    raw_path: &str,
    text: &str,
    exact: bool,
) -> ToolOutput {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let start = args
        .get("start_line")
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).max(1))
        .unwrap_or(1);
    let end = args
        .get("end_line")
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).min(total.max(1)))
        .unwrap_or(total);

    if exact && total == 0 {
        return ToolOutput::ok(text.to_string());
    }
    if total == 0 {
        return ToolOutput::ok(format!("File {raw_path} is empty (0 lines)."));
    }
    if start > total {
        return ToolOutput::err(format!(
            "start_line {start} exceeds total lines ({total}) in {raw_path}"
        ));
    }

    if exact {
        let wanted = end.saturating_sub(start - 1);
        let lines = text.split_inclusive('\n').skip(start - 1).take(wanted);
        return ToolOutput::ok(lines.collect::<String>());
    }
    let shown = &lines[start - 1..end.min(total).max(start - 1)];
    ToolOutput::ok(numbered_with_gap(shown, start, ctx.line_numbers))
}

/// Numbers the lines. If there are too many to show, leaves some out in the middle, and says which.
fn numbered_with_gap(lines: &[&str], first: usize, style: LineNumbers) -> String {
    const MAX_BYTES: usize = 32_000;
    const MAX_LINES: usize = 500;
    let all = number_lines(lines, first, style);
    if all.len() <= MAX_BYTES && lines.len() <= MAX_LINES {
        return all;
    }
    // As many whole lines as fit, from one end.
    let fitting = |sizes: &mut dyn Iterator<Item = usize>, share: usize| {
        let mut left = MAX_BYTES * share / 10;
        sizes
            .take(MAX_LINES * share / 10)
            .take_while(|size| {
                let fits = *size <= left;
                left = left.saturating_sub(*size);
                fits
            })
            .count()
    };
    // The number and the end of the line count too.
    let sizes = || lines.iter().map(|line| line.len() + 8);
    let head = fitting(&mut sizes(), 6);
    let tail = fitting(&mut sizes().rev(), 4).min(lines.len() - head);
    let gap = head..lines.len() - tail;
    if head == 0 || gap.is_empty() {
        // Single lines are too long.
        return truncate_output(&all, MAX_BYTES, MAX_LINES);
    }
    let (from, to) = (first + gap.start, first + gap.end - 1);
    format!(
        "{}\n[... lines {from} to {to} are not shown. To see them, read this file with start_line {from} \
         ...]\n\n{}",
        number_lines(&lines[..gap.start], first, style),
        number_lines(&lines[gap.end..], first + gap.end, style)
    )
}

pub(crate) fn number_lines(lines: &[&str], first: usize, style: LineNumbers) -> String {
    let numbered = lines.iter().zip(first..);
    numbered
        .map(|(line, n)| match style {
            LineNumbers::Full => format!("{n:>4} | {line}\n"),
            LineNumbers::Short => format!("{n}\t{line}\n"),
        })
        .collect()
}

fn is_named_like_an_image(path: &Path) -> bool {
    let kind = path.extension().and_then(|kind| kind.to_str());
    let known = ["png", "jpg", "jpeg", "gif", "webp"];
    kind.is_some_and(|kind| known.iter().any(|k| kind.eq_ignore_ascii_case(k)))
}

pub struct WriteFileTool;

impl Tool for WriteFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write_file".into(),
            description: "Create a file, or replace all of its content. To change part of a file, use edit_file. Write a Jupyter notebook as cells that each start with a line `# %% cell [code]` or `# %% cell [markdown]`.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Target file path relative to workspace" },
                    "content": { "type": "string", "description": "Full file contents to write" }
                },
                "required": ["path", "content"]
            }),
        }
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(raw_path) = args.get("path").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: path");
        };
        let Some(content) = args.get("content").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: content");
        };
        let path = match ctx.policy.resolve_workspace_path(raw_path) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e.to_string()),
        };
        if let Err(e) = ctx.policy.may_write(&path) {
            return ToolOutput::err(e.to_string());
        }
        if ctx.checkpoints.changed_since_seen(&path) {
            return ToolOutput::err(format!(
                "{raw_path} changed after you last read it, so writing it now could undo someone \
                 else's work. Read it again, then keep those changes."
            ));
        }
        if let Err(e) = check_overwrite(&path, content) {
            return ToolOutput::err(e);
        }
        let cells = match crate::notebooks::written_as_cells(&path, content) {
            Some(Ok(json)) => Some(json),
            Some(Err(why)) => return ToolOutput::err(format!("{raw_path} was not written: {why}")),
            None => None,
        };
        let content = cells.as_deref().unwrap_or(content);
        // Not an edit, so nothing is recorded; a model that repeats itself has to notice.
        if std::fs::read(&path).is_ok_and(|now| now == content.as_bytes()) {
            ctx.checkpoints.mark_unchanged(&path, content.as_bytes());
            return ToolOutput::ok(format!(
                "Nothing changed: {raw_path} already has exactly this content."
            ));
        }
        if let Err(e) = ctx.policy.ask_to_write(&path, Some(content)) {
            return ToolOutput::err(e.to_string());
        }
        if let Err(e) = ctx.checkpoints.record_before_write(&path) {
            return ToolOutput::err(e.to_string());
        }
        if let Err(e) = crate::writes::write_checked(&path, content.as_bytes()) {
            return ToolOutput::err(format!("failed writing {}: {e}", path.display()));
        }
        ctx.opened(&path);
        ctx.checkpoints.mark_edited(&path, Some(content.as_bytes()));
        let line_count = content.lines().count();
        ToolOutput::ok(format!(
            "Wrote {} ({} bytes, {} lines).",
            raw_path,
            content.len(),
            line_count
        ))
    }
}

fn with_crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

pub struct EditFileTool;

impl Tool for EditFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "edit_file".into(),
            description: "Replace exact text in an existing file. old_string must appear in it once, unless replace_all is true; include enough lines around the change to make it unique, without line numbers. Edit a Jupyter notebook the way read_file shows it; a new cell starts with a line `# %% cell [code]` or `# %% cell [markdown]`.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path relative to workspace" },
                    "old_string": { "type": "string", "description": "Exact existing text to replace" },
                    "new_string": { "type": "string", "description": "Replacement text" },
                    "replace_all": { "type": "boolean", "description": "Replace all occurrences (default false)" }
                },
                "required": ["path", "old_string", "new_string"]
            }),
        }
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(raw_path) = args.get("path").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: path");
        };
        let Some(old_str) = args.get("old_string").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: old_string");
        };
        let Some(new_str) = args.get("new_string").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: new_string");
        };
        let replace_all = args
            .get("replace_all")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let path = match ctx.policy.resolve_workspace_path(raw_path) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e.to_string()),
        };
        if let Err(e) = ctx.policy.may_write(&path) {
            return ToolOutput::err(e.to_string());
        }
        let original = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => return ToolOutput::err(format!("failed reading {}: {e}", path.display())),
        };

        if old_str.is_empty() {
            return ToolOutput::err("old_string must not be empty; use write_file to create files");
        }
        let notebook = crate::notebooks::parse(&path, &original);
        // What is not in a cell, such as the metadata, can be changed as JSON.
        let cells = notebook.as_ref().map(|notebook| notebook.shown().text);
        let cells = cells.filter(|text| text.contains(old_str) || !original.contains(old_str));
        let current = cells.as_ref().unwrap_or(&original);
        // read_file does not show line endings, so the model writes `\n` for files that use `\r\n`.
        let all_crlf = current.contains("\r\n") && !current.replace("\r\n", "").contains('\n');
        let (old_crlf, new_crlf) = (with_crlf(old_str), with_crlf(new_str));
        let (old_str, new_str) = if all_crlf || !current.contains(old_str) {
            (old_crlf.as_str(), new_crlf.as_str())
        } else {
            (old_str, new_str)
        };
        let count = current.matches(old_str).count();
        if count == 0 {
            let first_line = old_str.lines().next().unwrap_or("").trim();
            let visible = visible_text(&path, current.clone());
            let hints: Vec<String> = visible
                .lines()
                .enumerate()
                .filter(|(_, l)| !first_line.is_empty() && l.contains(first_line))
                .take(3)
                .map(|(i, l)| format!("  line {}: {}", i + 1, l.trim()))
                .collect();
            let hint_msg = if hints.is_empty() {
                String::new()
            } else {
                format!("\nNear matches for first line:\n{}", hints.join("\n"))
            };
            let hint_msg = if new_str.trim().len() >= 8 && visible.contains(new_str) {
                "\nThe file already contains new_string, so this edit seems to be done.".into()
            } else {
                hint_msg
            };
            return ToolOutput::err(format!("old_string not found in {raw_path}.{hint_msg}"));
        }
        if count > 1 && !replace_all {
            return ToolOutput::err(format!(
                "old_string matched {count} times in {raw_path}; include more surrounding context or set replace_all=true"
            ));
        }

        if old_str == new_str {
            return ToolOutput::err(format!(
                "old_string and new_string are the same, so {raw_path} was not changed."
            ));
        }
        let was_current = !ctx.checkpoints.changed_since_seen(&path);
        if let Err(e) = check_overwrite(&path, new_str) {
            return ToolOutput::err(e);
        }
        let updated = if replace_all {
            current.replace(old_str, new_str)
        } else {
            current.replacen(old_str, new_str, 1)
        };
        let updated = match notebook.filter(|_| cells.is_some()) {
            Some(notebook) => match notebook.with_text(&updated) {
                Ok(json) if json == original => {
                    return ToolOutput::err(format!(
                        "{raw_path} was not changed: what a cell put out cannot be edited, only the cells."
                    ));
                }
                Ok(json) => json,
                Err(why) => {
                    return ToolOutput::err(format!("{raw_path} was not changed: {why}"));
                }
            },
            None => updated,
        };
        if let Err(e) = ctx.policy.ask_to_write(&path, Some(&updated)) {
            return ToolOutput::err(e.to_string());
        }
        // The answer may have taken a while.
        if ctx.policy.mode == crate::policy::PermissionMode::Interactive
            && std::fs::read_to_string(&path).ok().as_deref() != Some(original.as_str())
        {
            return ToolOutput::err(format!(
                "{raw_path} changed while the user was asked. Read it again."
            ));
        }
        if let Err(e) = ctx.checkpoints.record_before_write(&path) {
            return ToolOutput::err(e.to_string());
        }

        if let Err(e) = crate::writes::write_checked(&path, updated.as_bytes()) {
            return ToolOutput::err(format!("failed writing {}: {e}", path.display()));
        }
        ctx.opened(&path);
        ctx.checkpoints
            .mark_edited(&path, was_current.then_some(updated.as_bytes()));
        let note = match cells {
            Some(_) => {
                " Outputs of the cells that changed are gone, as they came from the old code."
            }
            None => "",
        };
        ToolOutput::ok(format!(
            "Updated {raw_path} ({} replacement(s)).{note}",
            if replace_all { count } else { 1 }
        ))
    }
}

pub use crate::tools::patch::ApplyPatchTool;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorter_line_numbers_keep_every_line_and_say_where_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let text: String = (1..=1200).map(|n| format!("\tline {n}\n")).collect();
        std::fs::write(dir.path().join("a.txt"), &text).unwrap();
        let policy = crate::policy::WorkspacePolicy::new(
            dir.path().into(),
            crate::policy::PermissionMode::ReadOnly,
        );
        let mut ctx = ToolContext::new(policy.unwrap());
        let mut read = |style, args: Value| {
            ctx.line_numbers = style;
            ReadFileTool.execute(args, &ctx).content
        };
        let part = json!({ "path": "a.txt", "start_line": 8, "end_line": 11 });
        assert_eq!(
            read(LineNumbers::Full, part.clone()),
            "   8 | \tline 8\n   9 | \tline 9\n  10 | \tline 10\n  11 | \tline 11\n"
        );
        assert_eq!(
            read(LineNumbers::Short, part.clone()),
            "8\t\tline 8\n9\t\tline 9\n10\t\tline 10\n11\t\tline 11\n"
        );
        let all = read(LineNumbers::Short, json!({ "path": "a.txt" }));
        let after = all.split("...]\n\n").nth(1).unwrap();
        assert!(after.starts_with("1001\t\tline 1001\n"), "{after}");
    }
}
