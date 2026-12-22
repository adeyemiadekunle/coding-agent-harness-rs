use crate::llm::types::{ContentPart, ToolDefinition};
use crate::policy::ActionKind;
use crate::tools::{truncate_output, Tool, ToolContext, ToolOutput};
use base64::Engine;
use serde_json::{json, Value};
use std::path::Path;

pub struct ReadFileTool;

impl Tool for ReadFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "read_file".into(),
            description: "Read a file from the workspace with 1-indexed line numbers. Supports optional start_line/end_line and image files.".into(),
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

        if let Some(mime) = detect_image_mime(&path) {
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            return ToolOutput {
                content: format!("Read image {} ({} bytes, {mime})", raw_path, bytes.len()),
                is_error: false,
                extra_parts: vec![ContentPart::Image {
                    media_type: mime.to_string(),
                    data_base64: b64,
                }],
            };
        }

        if bytes.iter().take(4096).any(|&b| b == 0) {
            return ToolOutput::err(format!(
                "file {} appears to be binary ({} bytes)",
                raw_path,
                bytes.len()
            ));
        }

        let text = String::from_utf8_lossy(&bytes);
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

        if total == 0 {
            return ToolOutput::ok(format!("File {raw_path} is empty (0 lines)."));
        }
        if start > total {
            return ToolOutput::err(format!(
                "start_line {start} exceeds total lines ({total}) in {raw_path}"
            ));
        }

        let mut numbered = String::new();
        for (idx, line) in lines
            .iter()
            .enumerate()
            .take(end.min(total))
            .skip(start - 1)
        {
            numbered.push_str(&format!("{:>4} | {}\n", idx + 1, line));
        }
        ToolOutput::ok(truncate_output(&numbered, 32_000, 500))
    }
}

fn detect_image_mime(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

pub struct WriteFileTool;

impl Tool for WriteFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write_file".into(),
            description: "Create or overwrite a file in the workspace.".into(),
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
        if let Err(e) = ctx
            .policy
            .check_action(&ActionKind::WriteFile(path.clone()))
        {
            return ToolOutput::err(e.to_string());
        }
        if let Err(e) = ctx.checkpoints.record_before_write(&path) {
            return ToolOutput::err(e.to_string());
        }
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return ToolOutput::err(format!("failed creating parent dirs: {e}"));
            }
        }
        if let Err(e) = std::fs::write(&path, content.as_bytes()) {
            return ToolOutput::err(format!("failed writing {}: {e}", path.display()));
        }
        let line_count = content.lines().count();
        ToolOutput::ok(format!(
            "Wrote {} ({} bytes, {} lines).",
            raw_path,
            content.len(),
            line_count
        ))
    }
}

pub struct EditFileTool;

impl Tool for EditFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "edit_file".into(),
            description: "Perform an exact search-and-replace edit on an existing file. Fails if old_string is not found or matches multiple times unless replace_all is true.".into(),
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
        if let Err(e) = ctx
            .policy
            .check_action(&ActionKind::WriteFile(path.clone()))
        {
            return ToolOutput::err(e.to_string());
        }
        let original = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => return ToolOutput::err(format!("failed reading {}: {e}", path.display())),
        };

        let count = original.matches(old_str).count();
        if count == 0 {
            let first_line = old_str.lines().next().unwrap_or("").trim();
            let hints: Vec<String> = original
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
            return ToolOutput::err(format!("old_string not found in {raw_path}.{hint_msg}"));
        }
        if count > 1 && !replace_all {
            return ToolOutput::err(format!(
                "old_string matched {count} times in {raw_path}; include more surrounding context or set replace_all=true"
            ));
        }

        if let Err(e) = ctx.checkpoints.record_before_write(&path) {
            return ToolOutput::err(e.to_string());
        }

        let updated = if replace_all {
            original.replace(old_str, new_str)
        } else {
            original.replacen(old_str, new_str, 1)
        };

        if let Err(e) = std::fs::write(&path, updated.as_bytes()) {
            return ToolOutput::err(format!("failed writing {}: {e}", path.display()));
        }
        ToolOutput::ok(format!(
            "Updated {raw_path} ({} replacement(s)).",
            if replace_all { count } else { 1 }
        ))
    }
}

pub struct ApplyPatchTool;

impl Tool for ApplyPatchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "apply_patch".into(),
            description: "Apply a multi-file patch using `*** Begin Patch` (`*** Add File:`, `*** Update File:`, `*** Delete File:`) or standard unified diff (`--- a/...`, `+++ b/...`, `@@ ... @@`).".into(),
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

        if patch.contains("*** Begin Patch") {
            apply_structured_patch(patch, ctx)
        } else {
            apply_unified_diff(patch, ctx)
        }
    }
}

fn apply_structured_patch(patch: &str, ctx: &ToolContext) -> ToolOutput {
    let lines: Vec<&str> = patch.lines().collect();
    let mut i = 0;
    let mut summary = Vec::new();

    while i < lines.len() {
        let line = lines[i];
        if let Some(raw_path) = line.strip_prefix("*** Add File: ") {
            let raw_path = raw_path.trim();
            i += 1;
            let mut content = String::new();
            while i < lines.len() && !lines[i].starts_with("*** ") {
                let body_line = lines[i].strip_prefix('+').unwrap_or(lines[i]);
                content.push_str(body_line);
                content.push('\n');
                i += 1;
            }
            let path = match ctx.policy.resolve_workspace_path(raw_path) {
                Ok(p) => p,
                Err(e) => return ToolOutput::err(e.to_string()),
            };
            if let Err(e) = ctx
                .policy
                .check_action(&ActionKind::WriteFile(path.clone()))
            {
                return ToolOutput::err(e.to_string());
            }
            if let Err(e) = ctx.checkpoints.record_before_write(&path) {
                return ToolOutput::err(e.to_string());
            }
            if let Some(parent) = path.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    return ToolOutput::err(e.to_string());
                }
            }
            if let Err(e) = std::fs::write(&path, content.as_bytes()) {
                return ToolOutput::err(e.to_string());
            }
            summary.push(format!("Added {raw_path}"));
        } else if let Some(raw_path) = line.strip_prefix("*** Delete File: ") {
            let raw_path = raw_path.trim();
            i += 1;
            let path = match ctx.policy.resolve_workspace_path(raw_path) {
                Ok(p) => p,
                Err(e) => return ToolOutput::err(e.to_string()),
            };
            if let Err(e) = ctx
                .policy
                .check_action(&ActionKind::WriteFile(path.clone()))
            {
                return ToolOutput::err(e.to_string());
            }
            if let Err(e) = ctx.checkpoints.record_before_write(&path) {
                return ToolOutput::err(e.to_string());
            }
            if path.exists() {
                if let Err(e) = std::fs::remove_file(&path) {
                    return ToolOutput::err(e.to_string());
                }
            }
            summary.push(format!("Deleted {raw_path}"));
        } else if let Some(raw_path) = line.strip_prefix("*** Update File: ") {
            let raw_path = raw_path.trim();
            i += 1;
            let path = match ctx.policy.resolve_workspace_path(raw_path) {
                Ok(p) => p,
                Err(e) => return ToolOutput::err(e.to_string()),
            };
            if let Err(e) = ctx
                .policy
                .check_action(&ActionKind::WriteFile(path.clone()))
            {
                return ToolOutput::err(e.to_string());
            }
            let mut content = match std::fs::read_to_string(&path) {
                Ok(s) => s,
                Err(e) => return ToolOutput::err(format!("failed reading {raw_path}: {e}")),
            };
            if let Err(e) = ctx.checkpoints.record_before_write(&path) {
                return ToolOutput::err(e.to_string());
            }

            let mut hunks = Vec::new();
            while i < lines.len() && !lines[i].starts_with("*** ") {
                if lines[i].starts_with("@@") {
                    i += 1;
                    let mut old_block = Vec::new();
                    let mut new_block = Vec::new();
                    while i < lines.len()
                        && !lines[i].starts_with("@@")
                        && !lines[i].starts_with("*** ")
                    {
                        let l = lines[i];
                        if let Some(rest) = l.strip_prefix(' ') {
                            old_block.push(rest);
                            new_block.push(rest);
                        } else if let Some(rest) = l.strip_prefix('-') {
                            old_block.push(rest);
                        } else if let Some(rest) = l.strip_prefix('+') {
                            new_block.push(rest);
                        }
                        i += 1;
                    }
                    hunks.push((old_block.join("\n"), new_block.join("\n")));
                } else {
                    i += 1;
                }
            }
            for (old_b, new_b) in hunks {
                if !old_b.is_empty() && content.contains(&old_b) {
                    content = content.replacen(&old_b, &new_b, 1);
                } else if old_b.is_empty() {
                    content.push_str(&new_b);
                } else {
                    return ToolOutput::err(format!(
                        "patch hunk did not match in {raw_path}:\n{old_b}"
                    ));
                }
            }
            if let Err(e) = std::fs::write(&path, content.as_bytes()) {
                return ToolOutput::err(e.to_string());
            }
            summary.push(format!("Updated {raw_path}"));
        } else {
            i += 1;
        }
    }

    if summary.is_empty() {
        ToolOutput::err("no file operations found in patch")
    } else {
        ToolOutput::ok(summary.join("\n"))
    }
}

fn apply_unified_diff(patch: &str, ctx: &ToolContext) -> ToolOutput {
    let lines: Vec<&str> = patch.lines().collect();
    let mut i = 0;
    let mut summary = Vec::new();

    while i < lines.len() {
        if lines[i].starts_with("--- ") && i + 1 < lines.len() && lines[i + 1].starts_with("+++ ") {
            let plus_path = lines[i + 1]
                .strip_prefix("+++ ")
                .unwrap_or("")
                .trim()
                .trim_start_matches("b/")
                .trim_start_matches("a/");
            i += 2;
            let path = match ctx.policy.resolve_workspace_path(plus_path) {
                Ok(p) => p,
                Err(e) => return ToolOutput::err(e.to_string()),
            };
            if let Err(e) = ctx
                .policy
                .check_action(&ActionKind::WriteFile(path.clone()))
            {
                return ToolOutput::err(e.to_string());
            }
            if let Err(e) = ctx.checkpoints.record_before_write(&path) {
                return ToolOutput::err(e.to_string());
            }
            let mut content = std::fs::read_to_string(&path).unwrap_or_default();
            while i < lines.len() && !lines[i].starts_with("--- ") {
                if lines[i].starts_with("@@") {
                    i += 1;
                    let mut old_block = Vec::new();
                    let mut new_block = Vec::new();
                    while i < lines.len()
                        && !lines[i].starts_with("@@")
                        && !lines[i].starts_with("--- ")
                    {
                        let l = lines[i];
                        if let Some(rest) = l.strip_prefix(' ') {
                            old_block.push(rest);
                            new_block.push(rest);
                        } else if let Some(rest) = l.strip_prefix('-') {
                            old_block.push(rest);
                        } else if let Some(rest) = l.strip_prefix('+') {
                            new_block.push(rest);
                        }
                        i += 1;
                    }
                    let old_str = old_block.join("\n");
                    let new_str = new_block.join("\n");
                    if old_str.is_empty() {
                        if !content.is_empty() && !content.ends_with('\n') {
                            content.push('\n');
                        }
                        content.push_str(&new_str);
                        if !new_str.is_empty() {
                            content.push('\n');
                        }
                    } else if content.contains(&old_str) {
                        content = content.replacen(&old_str, &new_str, 1);
                    } else {
                        return ToolOutput::err(format!(
                            "unified diff hunk failed to match in {plus_path}"
                        ));
                    }
                } else {
                    i += 1;
                }
            }
            if let Some(parent) = path.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    return ToolOutput::err(e.to_string());
                }
            }
            if let Err(e) = std::fs::write(&path, content.as_bytes()) {
                return ToolOutput::err(e.to_string());
            }
            summary.push(format!("Patched {plus_path}"));
        } else {
            i += 1;
        }
    }

    if summary.is_empty() {
        ToolOutput::err("no unified diff headers (`---` / `+++`) found")
    } else {
        ToolOutput::ok(summary.join("\n"))
    }
}
