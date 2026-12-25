use crate::llm::types::ToolDefinition;
use crate::tools::{Tool, ToolContext, ToolOutput};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub struct ApplyPatchTool;

impl Tool for ApplyPatchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "apply_patch".into(),
            description: "Apply a multi-file patch using `*** Begin Patch` (`*** Add File:`, `*** Update File:`, `*** Delete File:`) or standard unified diff (`--- a/...`, `+++ b/...`, `@@ ... @@`). All-or-nothing: no file is written unless every hunk matches.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "patch": { "type": "string", "description": "Patch content" }
                },
                "required": ["patch"]
            }),
        }
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(patch) = args.get("patch").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: patch");
        };
        let ops = if patch.contains("*** Begin Patch") {
            parse_structured(patch)
        } else {
            parse_unified(patch)
        };
        match ops.and_then(|ops| apply_ops(ops, ctx)) {
            Ok(summary) => ToolOutput::ok(summary),
            Err(e) => ToolOutput::err(format!("{e:#}")),
        }
    }
}

#[derive(Debug, Default)]
struct Hunk {
    /// 0-indexed line the hunk header points at, when the format provides one.
    hint: Option<usize>,
    old: Vec<String>,
    new: Vec<String>,
}

impl Hunk {
    fn is_empty(&self) -> bool {
        self.old.is_empty() && self.new.is_empty()
    }

    fn push(&mut self, line: &str) {
        if let Some(rest) = line.strip_prefix('-') {
            self.old.push(rest.to_string());
        } else if let Some(rest) = line.strip_prefix('+') {
            self.new.push(rest.to_string());
        } else {
            // Models often emit blank context lines without the leading space.
            let rest = line.strip_prefix(' ').unwrap_or(line);
            self.old.push(rest.to_string());
            self.new.push(rest.to_string());
        }
    }
}

#[derive(Debug)]
enum FileOp {
    Add { path: String, content: String },
    Delete { path: String },
    Update { path: String, hunks: Vec<Hunk> },
}

/// Parses hunk bodies until `is_end` matches, returning the index of the first unconsumed line.
fn parse_hunks(
    lines: &[&str],
    mut i: usize,
    is_end: impl Fn(usize) -> bool,
) -> Result<(Vec<Hunk>, usize)> {
    let mut hunks: Vec<Hunk> = Vec::new();
    while i < lines.len() && !is_end(i) {
        let line = lines[i];
        if line.starts_with("@@") {
            hunks.push(Hunk {
                hint: parse_hunk_hint(line),
                ..Default::default()
            });
        } else if line.is_empty() {
            // Blank separators before the next header are not context.
            let next = (i..lines.len()).find(|&j| !lines[j].is_empty() || is_end(j));
            let trailing = next.is_none_or(|j| is_end(j) || lines[j].starts_with("@@"));
            if !trailing {
                if let Some(h) = hunks.last_mut() {
                    h.push(line);
                }
            }
        } else if line.starts_with([' ', '+', '-']) {
            if hunks.is_empty() {
                hunks.push(Hunk::default());
            }
            hunks.last_mut().unwrap().push(line);
        } else if !line.starts_with('\\') {
            bail!("unexpected line in patch hunk (expected ' ', '+', '-' or '@@'): {line}");
        }
        i += 1;
    }
    hunks.retain(|h| !h.is_empty());
    Ok((hunks, i))
}

/// Reads the original start line from `@@ -12,3 +12,4 @@`.
fn parse_hunk_hint(header: &str) -> Option<usize> {
    let old = header.strip_prefix("@@ -")?.split_whitespace().next()?;
    let mut parts = old.split(',');
    let start: usize = parts.next()?.parse().ok()?;
    let count: usize = parts.next().map_or(Some(1), |c| c.parse().ok())?;
    // With a zero count the header names the line *before* the insertion point.
    Some(if count == 0 {
        start
    } else {
        start.saturating_sub(1)
    })
}

fn parse_structured(patch: &str) -> Result<Vec<FileOp>> {
    let lines: Vec<&str> = patch.lines().collect();
    let mut ops = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            let mut content = String::new();
            while i < lines.len() && !lines[i].starts_with("*** ") {
                content.push_str(lines[i].strip_prefix('+').unwrap_or(lines[i]));
                content.push('\n');
                i += 1;
            }
            ops.push(FileOp::Add {
                path: path.trim().to_string(),
                content,
            });
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            ops.push(FileOp::Delete {
                path: path.trim().to_string(),
            });
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            let (hunks, next) = parse_hunks(&lines, i, |j| lines[j].starts_with("*** "))?;
            i = next;
            ops.push(FileOp::Update {
                path: path.trim().to_string(),
                hunks,
            });
        } else if line.starts_with("*** Move to:") {
            bail!("`*** Move to:` is not supported; add the new file and delete the old one");
        }
    }
    if ops.is_empty() {
        bail!("no file operations found in patch");
    }
    Ok(ops)
}

fn parse_unified(patch: &str) -> Result<Vec<FileOp>> {
    let lines: Vec<&str> = patch.lines().collect();
    // `--- ` alone is ambiguous: removing the line `-- note` is also spelled `--- note`.
    let is_file_header = |j: usize| {
        lines[j].starts_with("--- ") && lines.get(j + 1).is_some_and(|l| l.starts_with("+++ "))
    };
    let ends_file = |j: usize| {
        is_file_header(j) || lines[j].starts_with("diff --git ") || lines[j].starts_with("Index: ")
    };
    let clean = |raw: &str, prefix: &str| {
        // Drop the optional tab-separated timestamp, then git's a/ or b/ prefix.
        let path = raw.split('\t').next().unwrap_or("").trim();
        path.strip_prefix(prefix).unwrap_or(path).to_string()
    };

    let mut ops = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if !is_file_header(i) {
            i += 1;
            continue;
        }
        let old_path = clean(&lines[i][4..], "a/");
        let new_path = clean(&lines[i + 1][4..], "b/");
        let (hunks, next) = parse_hunks(&lines, i + 2, ends_file)?;
        i = next;
        if new_path == "/dev/null" {
            ops.push(FileOp::Delete { path: old_path });
        } else if old_path == "/dev/null" {
            let mut content = String::new();
            for line in hunks.iter().flat_map(|h| &h.new) {
                content.push_str(line);
                content.push('\n');
            }
            ops.push(FileOp::Add {
                path: new_path,
                content,
            });
        } else if old_path != new_path {
            bail!("renames are not supported in unified diffs ({old_path} -> {new_path})");
        } else {
            ops.push(FileOp::Update {
                path: new_path,
                hunks,
            });
        }
    }
    if ops.is_empty() {
        bail!("no unified diff headers (`---` / `+++`) found");
    }
    Ok(ops)
}

/// Applies hunks by whole-line comparison, preserving line endings and the final newline.
fn apply_hunks(original: &str, hunks: &[Hunk]) -> Result<String> {
    let ends_with_newline = original.is_empty() || original.ends_with('\n');
    // Each line with its own ending, as a file can have both kinds.
    let mut lines: Vec<(String, &str)> = original
        .split_inclusive('\n')
        .map(|line| {
            let text = line.strip_suffix('\n').unwrap_or(line);
            match text.strip_suffix('\r') {
                Some(text) if line.ends_with('\n') => (text.to_string(), "\r\n"),
                _ => (text.to_string(), "\n"),
            }
        })
        .collect();
    let mut cursor = 0usize;
    let mut shift = 0isize;

    for hunk in hunks {
        let hint = hunk
            .hint
            .map(|h| (h as isize + shift).clamp(0, lines.len() as isize) as usize);
        let at = if hunk.old.is_empty() {
            hint.unwrap_or(lines.len())
        } else {
            let matches: Vec<usize> = lines
                .windows(hunk.old.len())
                .enumerate()
                .filter(|(_, w)| w.iter().map(|(text, _)| text).eq(&hunk.old))
                .map(|(idx, _)| idx)
                .collect();
            match hint {
                Some(h) => matches.iter().min_by_key(|m| m.abs_diff(h)),
                None => matches.iter().find(|m| **m >= cursor).or(matches.first()),
            }
            .copied()
            .ok_or_else(|| anyhow!("patch hunk did not match:\n{}", hunk.old.join("\n")))?
        };
        // A line that stays keeps its ending, and a new one gets that of the line before it.
        let mut old = lines[at..at + hunk.old.len()].iter();
        let mut ending = match at.checked_sub(1).or(Some(at)).and_then(|n| lines.get(n)) {
            Some((_, ending)) => *ending,
            None => "\n",
        };
        if let Some((_, first)) = old.as_slice().first() {
            ending = first;
        }
        let new: Vec<(String, &str)> = hunk
            .new
            .iter()
            .map(|text| {
                if let Some(n) = old.as_slice().iter().position(|(known, _)| known == text) {
                    ending = old.nth(n).map_or(ending, |(_, own)| own);
                }
                (text.clone(), ending)
            })
            .collect();
        lines.splice(at..at + hunk.old.len(), new);
        cursor = at + hunk.new.len();
        shift += hunk.new.len() as isize - hunk.old.len() as isize;
    }

    let last = lines.len().saturating_sub(1);
    let mut out = String::new();
    for (n, (text, ending)) in lines.iter().enumerate() {
        out.push_str(text);
        if n < last || ends_with_newline {
            out.push_str(ending);
        }
    }
    Ok(out)
}

/// Resolves, authorises and computes every change before writing any of them.
fn apply_ops(ops: Vec<FileOp>, ctx: &ToolContext) -> Result<String> {
    // `None` marks a deletion. Later operations on the same path see earlier results.
    let mut staged: BTreeMap<PathBuf, Option<String>> = BTreeMap::new();
    let mut summary = Vec::new();

    for op in ops {
        let raw = match &op {
            FileOp::Add { path, .. } | FileOp::Delete { path } | FileOp::Update { path, .. } => {
                path.clone()
            }
        };
        let path = ctx.policy.resolve_workspace_path(&raw)?;
        if !staged.contains_key(&path) {
            ctx.policy.may_write(&path)?;
        }
        let exists = match staged.get(&path) {
            Some(state) => state.is_some(),
            None => path.is_file(),
        };
        match op {
            FileOp::Add { content, .. } => {
                let cells = crate::notebooks::written_as_cells(&path, &content);
                let content = match cells {
                    Some(json) => json.map_err(|why| anyhow!("in {raw}: {why}"))?,
                    None => content,
                };
                staged.insert(path, Some(content));
                summary.push(format!("Added {raw}"));
            }
            FileOp::Delete { .. } => {
                if !exists {
                    bail!("cannot delete {raw}: file does not exist");
                }
                staged.insert(path, None);
                summary.push(format!("Deleted {raw}"));
            }
            FileOp::Update { hunks, .. } => {
                if hunks.is_empty() {
                    bail!("no hunks found for {raw}");
                }
                if !exists {
                    bail!("cannot update {raw}: file does not exist");
                }
                let current = match staged.get(&path) {
                    Some(Some(text)) => text.clone(),
                    _ => std::fs::read_to_string(&path)
                        .with_context(|| format!("failed reading {raw}"))?,
                };
                let notebook = crate::notebooks::parse(&path, &current);
                let in_cells = notebook
                    .as_ref()
                    .map(|all| apply_hunks(&all.shown().text, &hunks));
                let updated = match (notebook, in_cells) {
                    (Some(notebook), Some(Ok(cells))) => notebook
                        .with_text(&cells)
                        .map_err(|why| anyhow!("in {raw}: {why}"))?,
                    // It may be a patch for the JSON.
                    (_, in_cells) => apply_hunks(&current, &hunks)
                        .or_else(|e| in_cells.unwrap_or(Err(e)))
                        .with_context(|| format!("in {raw}"))?,
                };
                staged.insert(path, Some(updated));
                summary.push(format!("Updated {raw}"));
            }
        }
    }

    for (path, content) in &staged {
        if let Some(text) = content {
            crate::secrets::check_overwrite(path, text).map_err(anyhow::Error::msg)?;
        }
    }
    for (path, content) in &staged {
        ctx.policy.ask_to_write(path, content.as_deref())?;
    }
    for path in staged.keys() {
        ctx.checkpoints.record_before_write(path)?;
    }
    for (path, content) in &staged {
        let was_current = !ctx.checkpoints.changed_since_seen(path);
        match content {
            Some(text) => {
                crate::writes::write_checked(path, text.as_bytes())
                    .with_context(|| format!("failed writing {}", path.display()))?;
            }
            None => {
                if path.exists() {
                    std::fs::remove_file(path)
                        .with_context(|| format!("failed deleting {}", path.display()))?;
                }
            }
        }
        let known = content.as_ref().filter(|_| was_current);
        ctx.opened(path);
        ctx.checkpoints
            .mark_edited(path, known.map(|text| text.as_bytes()));
    }
    Ok(summary.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(original: &str, diff: &str) -> Result<String> {
        match parse_unified(diff)?.remove(0) {
            FileOp::Update { hunks, .. } => apply_hunks(original, &hunks),
            other => bail!("unexpected {other:?}"),
        }
    }

    #[test]
    fn removes_lines_that_look_like_diff_headers() {
        let out = update(
            "SELECT 1;\n-- old note\nSELECT 2;\n",
            "--- a/q.sql\n+++ b/q.sql\n@@ -1,3 +1,2 @@\n SELECT 1;\n--- old note\n-SELECT 2;\n+SELECT 22;\n",
        );
        assert_eq!(out.unwrap(), "SELECT 1;\nSELECT 22;\n");
    }

    #[test]
    fn uses_line_hint_and_shift_for_repeated_blocks() {
        let out = update(
            "x\na\nx\nb\nx\n",
            "--- a/f\n+++ b/f\n@@ -1 +1,2 @@\n x\n+first\n@@ -5 +6 @@\n-x\n+last\n",
        );
        assert_eq!(out.unwrap(), "x\nfirst\na\nx\nb\nlast\n");
    }

    #[test]
    fn preserves_crlf_and_missing_final_newline() {
        let diff = "--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n a\n-b\n+B\n";
        assert_eq!(update("a\r\nb\r\n", diff).unwrap(), "a\r\nB\r\n");
        assert_eq!(update("a\nb", diff).unwrap(), "a\nB");
    }

    #[test]
    fn lines_keep_their_own_endings() {
        let diff = "--- a/f\n+++ b/f\n@@ -1,3 +1,4 @@\n a\n-b\n+B\n+B2\n c\n";
        let out = update("a\nb\nc\r\nd\n", diff).unwrap();
        assert_eq!(out, "a\nB\nB2\nc\r\nd\n");
        let out = update("a\r\nb\r\nc", diff).unwrap();
        assert_eq!(out, "a\r\nB\r\nB2\r\nc");
        let add = "--- a/f\n+++ b/f\n@@ -1 +1,2 @@\n a\n+b\n";
        assert_eq!(update("a", add).unwrap(), "a\nb");
    }

    #[test]
    fn never_matches_partial_lines_and_reports_garbage() {
        let diff = "--- a/f\n+++ b/f\n@@ -1 +1 @@\n-foo\n+bar\n";
        assert!(update("xfoo\n", diff).is_err());
        assert!(parse_unified("--- a/f\n+++ b/f\n@@ -1 +1 @@\nfoo\n").is_err());
    }

    #[test]
    fn parses_git_create_and_delete() {
        let ops = parse_unified(
            "diff --git a/n b/n\nnew file mode 100644\n--- /dev/null\n+++ b/n\n@@ -0,0 +1 @@\n+hi\ndiff --git a/o b/o\n--- a/o\n+++ /dev/null\n@@ -1 +0,0 @@\n-bye\n",
        )
        .unwrap();
        assert!(
            matches!(&ops[0], FileOp::Add { path, content } if path == "n" && content == "hi\n")
        );
        assert!(matches!(&ops[1], FileOp::Delete { path } if path == "o"));
    }
}
