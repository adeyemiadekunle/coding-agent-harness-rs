use crate::checkpoint::Undone;
use crate::codemode::vm::{describe_failed_calls, CodeModeVm, VmLimits};
use crate::llm::types::ToolDefinition;
use crate::tools::{truncate_output, Tool, ToolContext, ToolOutput};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

pub struct CodeExecuteTool;

impl Tool for CodeExecuteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "code_execute".into(),
            description: "Run a short JavaScript script that calls tools as `tools.<name>(args)`, several at once with `parallel([...])`. Use it to call a tool for many items or to filter large results: only what it returns or logs reaches you. To change code, use edit_file.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "JavaScript to run" },
                    "atomic": { "type": "boolean", "description": "Roll back all file writes if the script fails (default true)" },
                    "dry_run": { "type": "boolean", "description": "Preview diffs and automatically roll back all file writes (default false)" }
                },
                "required": ["code"]
            }),
        }
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(code) = args.get("code").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: code");
        };
        let atomic = args.get("atomic").and_then(|v| v.as_bool()).unwrap_or(true);
        let dry_run = args
            .get("dry_run")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let idle_before = ctx.checkpoints.idle_write_count();
        let use_savepoint = atomic || dry_run;
        if use_savepoint {
            ctx.checkpoints.begin_savepoint();
        }

        let limits = VmLimits::default();
        let max_output_bytes = limits.max_output_bytes;
        let saved_vm_state = if dry_run {
            Some(ctx.vm_state.lock().unwrap().clone())
        } else {
            None
        };
        match CodeModeVm::execute_with_images(code, ctx, limits) {
            Ok((report, images)) => {
                let mut sections = Vec::new();
                let mut changes = None;
                if dry_run {
                    if let Some(prev_state) = saved_vm_state {
                        *ctx.vm_state.lock().unwrap() = prev_state;
                    }
                    let diffs = ctx.checkpoints.savepoint_diff_preview();
                    let rolled = match ctx.checkpoints.roll_back() {
                        Ok(rolled) => rolled,
                        Err(e) => return ToolOutput::err(format!("dry_run rollback failed: {e}")),
                    };
                    sections.push(format!(
                        "[dry_run: rolled back {} file change(s)]\n{}",
                        rolled.restored.len(),
                        if diffs.is_empty() {
                            "(no file changes)".into()
                        } else {
                            diffs.join("\n")
                        }
                    ));
                    sections.extend(copies_of(&rolled));
                } else if atomic {
                    changes = ctx.checkpoints.savepoint_changes();
                    if let Err(e) = ctx.checkpoints.commit_savepoint() {
                        return ToolOutput::err(format!("failed committing savepoint: {e}"));
                    }
                }

                if !report.logs.is_empty() {
                    sections.push(format!("logs:\n{}", report.logs.join("\n")));
                }
                if !report.return_value.is_null() {
                    let ret_str = serde_json::to_string_pretty(&report.return_value)
                        .unwrap_or_else(|_| report.return_value.to_string());
                    sections.push(format!("return:\n{ret_str}"));
                } else if sections.is_empty() {
                    sections.push("return: null".into());
                }
                sections.push(format!(
                    "[codemode: {} tool call(s), {} AST steps, {} us]",
                    report.tool_calls_executed, report.steps_executed, report.elapsed_us
                ));

                let mut text = truncate_output(&sections.join("\n\n"), max_output_bytes, 300);
                let idle = ctx.checkpoints.idle_write_count() - idle_before;
                if idle > 0 {
                    text.push_str(&format!(
                        "\n\n[{idle} write(s) changed nothing: the file already had exactly that content]"
                    ));
                }
                if let Some(changes) = changes {
                    text.push_str(&format!("\n\n{changes}"));
                }
                if let Some(failed) = describe_failed_calls(&report.failed_calls) {
                    text.push_str(&format!("\n\n{failed}"));
                }
                ToolOutput {
                    content: text,
                    is_error: false,
                    extra_parts: images,
                }
            }
            Err(err) => {
                let rollback_note = if use_savepoint {
                    match ctx.checkpoints.roll_back() {
                        Ok(rolled) => {
                            let copies = copies_of(&rolled).map(|note| format!("\n{note}"));
                            format!(
                                "\n[atomic rollback: reverted {} file(s)]{}",
                                rolled.restored.len(),
                                copies.unwrap_or_default()
                            )
                        }
                        Err(e) => format!("\n[atomic rollback FAILED: {e}]"),
                    }
                } else {
                    String::new()
                };
                let err = truncate_output(&err.to_string(), max_output_bytes, 300);
                let hint = if err.contains("unterminated string literal") {
                    "\nCheck the quotes and backslashes in it. To write a long file, call the \
                     write_file tool directly instead of putting the file into a script."
                } else if looks_like_python(code) {
                    "\nThis looks like Python, but scripts are JavaScript. To change files, call \
                     edit_file directly. To run Python, use the bash tool."
                } else {
                    ""
                };
                ToolOutput::err(format!(
                    "CodeMode execution error: {err}{hint}{rollback_note}"
                ))
            }
        }
    }
}

/// Says where the files are that changed while a command of the script ran, as the user may have
/// written them.
fn copies_of(rolled: &Undone) -> Option<String> {
    let copies = rolled.copies.as_ref()?.display();
    let files = rolled.during_commands.iter();
    let files: Vec<_> = files.take(5).map(|p| p.display().to_string()).collect();
    Some(format!(
        "[these changed while a command ran and were put back too: {}. If the user changed them, \
         copies are in {copies}]",
        files.join(", ")
    ))
}

fn looks_like_python(code: &str) -> bool {
    static PYTHON: OnceLock<Regex> = OnceLock::new();
    let python = r"(?m)^\s*(import [\w.]+$|from [\w.]+ import |def \w+\(.*:$|(for|if|while|with|elif) .*:$|(else|try):$)";
    PYTHON
        .get_or_init(|| Regex::new(python).expect("valid"))
        .is_match(code)
}
