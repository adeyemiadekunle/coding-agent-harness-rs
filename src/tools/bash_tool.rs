use crate::llm::types::ToolDefinition;
use crate::policy::{ActionKind, PermissionMode};
use crate::process::run_captured;
use crate::project_changes::Change;
use crate::sandbox::build_sandboxed_command;
use crate::tools::{truncate_output, Tool, ToolContext, ToolOutput};
use regex::Regex;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

pub struct BashTool;

/// Whether a command looks meant to edit files, or says that it did.
fn claims_edits(command: &str, output: &str) -> bool {
    static RE: OnceLock<[Regex; 4]> = OnceLock::new();
    let [harmless, edits, program, says_so] = RE.get_or_init(|| {
        [
            r"\d?>&\d|[&\d]?>>?\s*/dev/\w+|[-=]>",
            r#"(?x) \bsed\s+(-\w+\s+)*-\w*i | \bperl\s+-\w*i | \btee\b | \bpatch\b | \bgit\s+apply\b
             | \.write(_text|_bytes|lines)?\( | writeFile | \bopen\([^)]*,\s*(mode=)?['"][wa+]
             | (^|[^>])>>?\s*["']?[\w$~-]*[./]"#,
            r"\b(python3?|node|ruby|perl|php|sh|bash|deno|bun|npx)\b",
            r"(?i)\b(updated|modified|replaced|rewrote|rewritten|migrated|wrote)\b",
        ]
        .map(|re| Regex::new(re).expect("valid"))
    });
    edits.is_match(&harmless.replace_all(command, ""))
        || program.is_match(command) && says_so.is_match(output)
}

fn describe_changes(changes: &[(PathBuf, Change)], root: &Path) -> String {
    const SHOWN: usize = 12;
    let mut names: Vec<String> = changes
        .iter()
        .take(SHOWN)
        .map(|(path, change)| {
            let name = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
            match change {
                Change::Created => format!("{name} (new)"),
                Change::Edited => name.into_owned(),
                Change::Deleted => format!("{name} (deleted)"),
            }
        })
        .collect();
    if changes.len() > SHOWN {
        names.push(format!("and {} more", changes.len() - SHOWN));
    }
    format!(
        "[{} project file(s) changed while this ran: {}]",
        changes.len(),
        names.join(", ")
    )
}

impl Tool for BashTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bash".into(),
            description: "Run a shell command in the workspace: tests, builds, git and other programs. To read, search or change files, use the tools for that. For a server or watcher, use task_start.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to run via sh -c" },
                    "timeout_secs": { "type": "integer", "description": "Timeout in seconds (default 60)" },
                    "working_dir": { "type": "string", "description": "Optional subdirectory inside workspace" }
                },
                "required": ["command"]
            }),
        }
    }

    fn runs_alongside(&self, _args: &Value, ctx: &ToolContext) -> bool {
        // Questions for approval have to come one at a time.
        ctx.policy.mode == PermissionMode::WorkspaceWrite
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(cmd) = args.get("command").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: command");
        };
        if let Err(e) = ctx
            .policy
            .check_action(&ActionKind::ShellCommand(cmd.to_string()))
        {
            return ToolOutput::err(e.to_string());
        }

        let cwd = match args.get("working_dir").and_then(|v| v.as_str()) {
            Some(dir) => match ctx.policy.resolve_workspace_path(dir) {
                Ok(p) => p,
                Err(e) => return ToolOutput::err(e.to_string()),
            },
            None => ctx.policy.canonical_root.clone(),
        };
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(60)
            .clamp(1, 600);

        let command = match build_sandboxed_command(
            cmd,
            &cwd,
            &ctx.policy.canonical_root,
            ctx.policy.sandbox_mode,
            &ctx.policy.sandbox_passthrough_env,
        ) {
            Ok(c) => c,
            Err(e) => return ToolOutput::err(e.to_string()),
        };
        let root = &ctx.policy.canonical_root;
        let before = ctx.checkpoints.project_state(root);
        let run = match run_captured(command, None, Duration::from_secs(timeout_secs)) {
            Ok(r) => r,
            Err(e) => return ToolOutput::err(format!("failed spawning command: {e}")),
        };

        let mut combined = String::new();
        if run.timed_out {
            combined.push_str(&format!("[timed out after {timeout_secs}s]\n"));
        }
        if run.stopped {
            combined.push_str("[ended early: the user stopped the turn]\n");
        }
        if run.killed_leftovers {
            combined.push_str(
                "[background processes left by this command were stopped; use task_start for long-running processes]\n",
            );
        }
        if !run.stdout.trim().is_empty() {
            combined.push_str(&run.stdout);
        }
        if !run.stderr.trim().is_empty() {
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str("[stderr]\n");
            combined.push_str(&run.stderr);
        }
        if combined.trim().is_empty() {
            combined = "(no output)".into();
        }

        let mut content = format!(
            "exit_code: {}\n{}",
            run.code(),
            truncate_output(&combined, 24_000, 400)
        );
        let changes = before.and_then(|b| ctx.checkpoints.mark_changed_since(&b, root));
        if changes.is_none() {
            ctx.checkpoints.mark_unwatched_command();
        }
        match changes {
            Some(changes) if !changes.is_empty() => {
                content.push_str(&format!("\n{}", describe_changes(&changes, root)));
            }
            Some(_) if run.success() && claims_edits(cmd, &combined) => content.push_str(
                "\n[no project file changed, whatever the output says. Files that Git ignores are \
                 not checked. If this was meant to edit code, what it looks for does not match the \
                 files: read one of them, and use edit_file with the exact text.]",
            ),
            _ => {}
        }

        ToolOutput {
            content,
            is_error: !run.success(),
            extra_parts: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::claims_edits;

    #[test]
    fn commands_meant_to_edit_are_recognised() {
        for command in [
            "sed -i '' 's/a/b/' x.py",
            "sed -E -i.bak s/a/b/ x.py",
            "perl -pi -e 's/a/b/' x",
            "echo hi > notes.md",
            "cat >> src/a.rs <<'E'\nfn a() {}\nE",
            "python3 -c \"open('a.py', 'w')\"",
            "node -e \"fs.writeFileSync('a', '')\"",
        ] {
            assert!(claims_edits(command, ""), "{command}");
        }
        for command in [
            "cargo test 2>&1 | tail -5",
            "grep -rn 'x' src > /dev/null 2>&1",
            "awk '$1 > 5' data.csv",
            "grep 'fn a() -> ./b' src",
            "python3 -c \"open('a.py').read()\"",
        ] {
            assert!(!claims_edits(command, "ok"), "{command}");
        }
        assert!(claims_edits("python3 fix.py", "Updated a.py"));
        assert!(!claims_edits("cat CHANGELOG.md", "Updated a.py"));
    }
}
