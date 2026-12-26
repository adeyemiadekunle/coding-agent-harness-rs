use crate::llm::types::ToolDefinition;
use crate::paths::PathExt;
use crate::tools::{truncate_output, Tool, ToolContext, ToolOutput};
use globset::{Glob, GlobMatcher};
use ignore::{DirEntry, WalkBuilder};
use regex::Regex;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Walks `root` in name order, leaving out build output, dependencies and what Git ignores.
pub(crate) fn walk(root: &Path, include_hidden: bool, include_ignored: bool) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .standard_filters(false)
        .hidden(!include_hidden)
        .follow_links(false)
        .sort_by_file_name(|a, b| a.cmp(b));
    if !include_ignored {
        // Inside a repository, rules above it do not count. That matters for worktrees, which sit
        // in a folder that their parent repository ignores.
        let in_repository = root.ancestors().any(|dir| dir.join(".git").exists());
        builder
            .parents(true)
            .git_ignore(true)
            .git_exclude(true)
            .ignore(true)
            .require_git(in_repository);
    }
    builder.filter_entry(move |e| {
        let name = e.file_name().to_string_lossy();
        // A folder the model asked for by name is always searched.
        e.depth() == 0
            || !(matches!(name.as_ref(), ".git" | ".kestrel" | ".harness")
                || (!include_ignored && matches!(name.as_ref(), "target" | "node_modules")))
    });
    builder
}

pub(crate) fn walk_files(
    root: &Path,
    include_hidden: bool,
    include_ignored: bool,
) -> impl Iterator<Item = DirEntry> {
    walk(root, include_hidden, include_ignored)
        .build()
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
}

/// Where to search: in the folder or file that was asked for, or in everything that is worked in.
fn searched(args: &Value, ctx: &ToolContext) -> anyhow::Result<Vec<PathBuf>> {
    let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let mut roots = vec![ctx.policy.resolve_workspace_path(path)?];
    if matches!(path, "" | "." | "./") {
        roots.extend(ctx.policy.folders.iter().cloned());
    }
    Ok(roots)
}

/// The files below each of these folders, with the folder.
fn all_files(
    roots: &[PathBuf],
    include_hidden: bool,
    include_ignored: bool,
) -> impl Iterator<Item = (&PathBuf, DirEntry)> {
    roots.iter().flat_map(move |root| {
        walk_files(root, include_hidden, include_ignored).map(move |entry| (root, entry))
    })
}

/// Whether to look at dotfiles too: when asked to, or when the pattern or folder names one.
fn include_hidden(args: &Value, pattern: &str) -> bool {
    let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let names_one = |text: &str| {
        text.split(['/', '\\', '{', ',']).any(|part| {
            part.starts_with('.') && part.trim_start_matches('.').starts_with(|c| c != '/')
        })
    };
    args.get("include_hidden").and_then(Value::as_bool) == Some(true)
        || names_one(pattern)
        || names_one(path)
}

fn glob(pattern: &str) -> Result<GlobMatcher, globset::Error> {
    let pattern = pattern.strip_prefix("./").unwrap_or(pattern);
    Ok(Glob::new(pattern)?.compile_matcher())
}

fn include_ignored(args: &Value) -> bool {
    args.get("include_ignored").and_then(Value::as_bool) == Some(true)
}

pub struct ListDirTool;

impl Tool for ListDirTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "list_dir".into(),
            description: "List files and directories under a workspace path.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Directory path (default '.')" },
                    "max_depth": { "type": "integer", "description": "Maximum depth (default 2)" },
                    "include_hidden": { "type": "boolean", "description": "Include dotfiles (default false)" },
                    "include_ignored": { "type": "boolean", "description": "Also search files that .gitignore leaves out (default false)" }
                }
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let raw_path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let max_depth = args.get("max_depth").and_then(|v| v.as_u64()).unwrap_or(2) as usize;
        let include_hidden = args
            .get("include_hidden")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let root = match ctx.policy.resolve_workspace_path(raw_path) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e.to_string()),
        };
        if !root.is_dir() {
            return ToolOutput::err(format!("not a directory: {}", root.display()));
        }

        let mut lines = Vec::new();
        for entry in walk(&root, include_hidden, include_ignored(&args))
            .max_depth(Some(max_depth))
            .build()
            .flatten()
        {
            if entry.depth() == 0 {
                continue;
            }
            let rel = entry
                .path()
                .strip_prefix(&root)
                .unwrap_or(entry.path())
                .slashed();
            let suffix = if entry.file_type().is_some_and(|t| t.is_dir()) {
                "/"
            } else {
                ""
            };
            lines.push(format!("{rel}{suffix}"));
            if lines.len() >= 500 {
                lines.push("... (truncated at 500 entries)".into());
                break;
            }
        }

        if lines.is_empty() {
            ToolOutput::ok("(empty directory)")
        } else {
            ToolOutput::ok(truncate_output(&lines.join("\n"), 24_000, 500))
        }
    }
}

pub struct GlobFilesTool;

impl Tool for GlobFilesTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "glob_files".into(),
            description:
                "Find files matching a glob pattern (e.g. `**/*.rs`, `src/**/*.{ts,tsx}`).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob pattern" },
                    "path": { "type": "string", "description": "Base directory (default '.')" },
                    "include_hidden": { "type": "boolean", "description": "Also search dotfiles (default: only if the pattern names one)" },
                    "include_ignored": { "type": "boolean", "description": "Also search files that .gitignore leaves out (default false)" }
                },
                "required": ["pattern"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(pattern_str) = args.get("pattern").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: pattern");
        };
        let roots = match searched(&args, ctx) {
            Ok(roots) => roots,
            Err(e) => return ToolOutput::err(e.to_string()),
        };

        let pattern = match glob(pattern_str) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(format!("invalid glob pattern: {e}")),
        };

        let find = |hidden: bool| {
            all_files(&roots, hidden, include_ignored(&args))
                .filter_map(|(root, entry)| {
                    let path = entry.path().strip_prefix(root).unwrap_or(entry.path());
                    let rel = path.slashed();
                    let is_match = pattern.is_match(&rel) || rel == pattern_str;
                    is_match.then(|| match *root == roots[0] {
                        true => rel,
                        // Of another folder, which only its full path names.
                        false => entry.path().slashed(),
                    })
                })
                .take(301)
                .collect::<Vec<_>>()
        };
        let hidden = include_hidden(&args, pattern_str);
        let mut matches = find(hidden);
        if matches.len() > 300 {
            matches[300] =
                "[stopped at 300 files; there may be more, so narrow the pattern]".into();
        }
        if !matches.is_empty() {
            return ToolOutput::ok(matches.join("\n"));
        }
        let mut none = format!("No files matched '{pattern_str}'.");
        if !hidden && !find(true).is_empty() {
            none.push_str(
                " Some dotfiles or files in dot folders do: set include_hidden to see them.",
            );
        }
        ToolOutput::ok(none)
    }
}

pub struct GrepSearchTool;

impl Tool for GrepSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "grep_search".into(),
            description: "Search file contents in the workspace using a regular expression. PDFs are searched only if `path` or `include` names them.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Regex pattern to search" },
                    "path": { "type": "string", "description": "Directory or file path (default '.')" },
                    "include": { "type": "string", "description": "Optional glob filter for file names, or for paths if it has a '/' (e.g. '*.{js,ts}', 'src/**/*.rs')" },
                    "context_lines": { "type": "integer", "description": "Context lines before/after match (default 0)" },
                    "include_hidden": { "type": "boolean", "description": "Also search dotfiles (default: only if `include` or `path` names one)" },
                    "include_ignored": { "type": "boolean", "description": "Also search files that .gitignore leaves out (default false)" }
                },
                "required": ["pattern"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(pattern_str) = args.get("pattern").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: pattern");
        };
        let re = match Regex::new(pattern_str) {
            Ok(r) => r,
            Err(e) => return ToolOutput::err(format!("invalid regex '{pattern_str}': {e}")),
        };
        let roots = match searched(&args, ctx) {
            Ok(roots) => roots,
            Err(e) => return ToolOutput::err(e.to_string()),
        };
        let include_pat = match args.get("include").and_then(|v| v.as_str()) {
            Some(s) => match glob(s) {
                Ok(p) => Some(p),
                Err(e) => return ToolOutput::err(format!("invalid include glob: {e}")),
            },
            None => None,
        };
        let context = args
            .get("context_lines")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;

        let include = args.get("include").and_then(Value::as_str).unwrap_or("");
        let search = |hidden: bool, only_hidden: bool| {
            let mut results = Vec::new();
            for (root, entry) in all_files(&roots, hidden, include_ignored(&args)) {
                let is_hidden = || {
                    let below = entry.path().strip_prefix(root).unwrap_or(entry.path());
                    let mut parts = below.components();
                    parts.any(|part| part.as_os_str().to_string_lossy().starts_with('.'))
                };
                if only_hidden && !is_hidden() {
                    continue;
                }
                let file_name = entry.file_name().to_string_lossy();
                if let Some(ref pat) = include_pat {
                    let below = |dir: &Path| {
                        entry
                            .path()
                            .strip_prefix(dir)
                            .is_ok_and(|rel| pat.is_match(rel.slashed()))
                    };
                    let named = if include.contains('/') {
                        below(root) || below(&ctx.policy.canonical_root)
                    } else {
                        pat.is_match(&*file_name) || include == file_name
                    };
                    if !named {
                        continue;
                    }
                }
                let Ok(bytes) = std::fs::read(entry.path()) else {
                    continue;
                };
                let json = std::str::from_utf8(&bytes).unwrap_or_default();
                let notebook = crate::notebooks::parse(entry.path(), json);
                let text = if kestrel_core::pdf::is_pdf(&bytes) {
                    // Reading them all takes long, so only if they are asked for.
                    let is_wanted = root.is_file() || include.to_ascii_lowercase().contains("pdf");
                    match is_wanted.then(|| kestrel_core::pdf::read(&bytes)) {
                        Some(Ok(shown)) => shown.text,
                        _ => continue,
                    }
                } else if let Some(notebook) = notebook {
                    notebook.shown().text
                } else if bytes.iter().take(2048).any(|&b| b == 0) {
                    continue;
                } else {
                    crate::secrets::visible_text(
                        entry.path(),
                        String::from_utf8_lossy(&bytes).into_owned(),
                    )
                };
                let lines: Vec<&str> = text.lines().collect();
                let rel = entry
                    .path()
                    .strip_prefix(&ctx.policy.canonical_root)
                    .unwrap_or(entry.path())
                    .slashed();

                for (idx, line) in lines.iter().enumerate() {
                    if re.is_match(line) {
                        if context == 0 {
                            results.push(format!("{rel}:{}: {line}", idx + 1));
                        } else {
                            let lo = idx.saturating_sub(context);
                            let hi = (idx + context + 1).min(lines.len());
                            for (c_idx, c_line) in lines.iter().enumerate().take(hi).skip(lo) {
                                let marker = if c_idx == idx { ":" } else { "-" };
                                results.push(format!("{rel}{}{}: {c_line}", marker, c_idx + 1));
                            }
                            results.push("--".into());
                        }
                        if results.len() >= 200 {
                            break;
                        }
                    }
                }
                if results.len() >= 200 {
                    results.push(
                    "[stopped at 200 lines; there may be more, so narrow the pattern or the path]"
                        .into(),
                );
                    break;
                }
            }

            results
        };
        let hidden = include_hidden(&args, include);
        let results = search(hidden, false);
        if results.is_empty() {
            let mut none = format!("No matches for /{pattern_str}/.");
            if !hidden && !search(true, true).is_empty() {
                none.push_str(" There are some in dotfiles: set include_hidden to see them.");
            }
            ToolOutput::ok(none)
        } else {
            ToolOutput::ok(truncate_output(&results.join("\n"), 24_000, 250))
        }
    }
}
