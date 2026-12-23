use crate::llm::types::ToolDefinition;
use crate::policy::{ActionKind, PermissionMode};
use crate::process::run_captured;
use crate::sandbox::build_sandboxed_command;
use crate::tools::{truncate_output, Tool, ToolContext, ToolOutput};
use serde_json::{json, Value};
use std::time::Duration;

pub struct BashTool;

impl Tool for BashTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bash".into(),
            description: "Execute a shell command in the workspace directory with timeout and output capture.".into(),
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

        ToolOutput {
            content: format!(
                "exit_code: {}\n{}",
                run.code(),
                truncate_output(&combined, 24_000, 400)
            ),
            is_error: !run.success(),
            extra_parts: Vec::new(),
        }
    }
}
