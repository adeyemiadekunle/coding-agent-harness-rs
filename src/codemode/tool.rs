use crate::codemode::vm::{CodeModeVm, VmLimits};
use crate::llm::types::ToolDefinition;
use crate::tools::{truncate_output, Tool, ToolContext, ToolOutput};
use serde_json::{json, Value};

pub struct CodeExecuteTool;

impl Tool for CodeExecuteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "code_execute".into(),
            description: "Execute a programmatic JS/TS-subset script in a sandboxed VM with access to `tools.<name>(args)`, `parallel([...])`, `search_tools(q)`, loops, and filtering. Only `return` and `console.log` enter context.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "Programmatic script to execute" },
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
        match CodeModeVm::execute(code, ctx, limits) {
            Ok(report) => {
                let mut sections = Vec::new();
                if dry_run {
                    if let Some(prev_state) = saved_vm_state {
                        *ctx.vm_state.lock().unwrap() = prev_state;
                    }
                    let diffs = ctx.checkpoints.savepoint_diff_preview();
                    let rolled = match ctx.checkpoints.rollback_savepoint() {
                        Ok(rolled) => rolled,
                        Err(e) => return ToolOutput::err(format!("dry_run rollback failed: {e}")),
                    };
                    sections.push(format!(
                        "[dry_run: rolled back {} file change(s)]\n{}",
                        rolled.len(),
                        if diffs.is_empty() {
                            "(no file changes)".into()
                        } else {
                            diffs.join("\n")
                        }
                    ));
                } else if atomic {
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

                ToolOutput::ok(truncate_output(
                    &sections.join("\n\n"),
                    max_output_bytes,
                    300,
                ))
            }
            Err(err) => {
                let rollback_note = if use_savepoint {
                    match ctx.checkpoints.rollback_savepoint() {
                        Ok(rolled) => {
                            format!("\n[atomic rollback: reverted {} file(s)]", rolled.len())
                        }
                        Err(e) => format!("\n[atomic rollback FAILED: {e}]"),
                    }
                } else {
                    String::new()
                };
                ToolOutput::err(format!("CodeMode execution error: {err}{rollback_note}"))
            }
        }
    }
}
