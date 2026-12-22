use crate::llm::types::ToolDefinition;
use crate::policy::ActionKind;
use crate::sandbox::build_sandboxed_command;
use crate::tools::{truncate_output, Tool, ToolContext, ToolOutput};
use serde_json::{json, Value};
use std::io::Read;
use std::process::Stdio;
use std::time::{Duration, Instant};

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

        let mut cmd_builder = match build_sandboxed_command(
            cmd,
            &cwd,
            &ctx.policy.canonical_root,
            ctx.policy.sandbox_mode,
            &ctx.policy.sandbox_passthrough_env,
        ) {
            Ok(c) => c,
            Err(e) => return ToolOutput::err(e.to_string()),
        };

        let mut child = match cmd_builder
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => return ToolOutput::err(format!("failed spawning command: {e}")),
        };

        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();

        std::thread::scope(|s| {
            let out_handle = s.spawn(move || {
                let mut buf = Vec::new();
                if let Some(ref mut p) = stdout_pipe {
                    let _ = p.read_to_end(&mut buf);
                }
                String::from_utf8_lossy(&buf).to_string()
            });
            let err_handle = s.spawn(move || {
                let mut buf = Vec::new();
                if let Some(ref mut p) = stderr_pipe {
                    let _ = p.read_to_end(&mut buf);
                }
                String::from_utf8_lossy(&buf).to_string()
            });

            let deadline = Instant::now() + Duration::from_secs(timeout_secs);
            let mut timed_out = false;
            let status = loop {
                match child.try_wait() {
                    Ok(Some(st)) => break Some(st),
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            timed_out = true;
                            let _ = child.kill();
                            break child.wait().ok();
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => break None,
                }
            };

            let stdout_str = out_handle.join().unwrap_or_default();
            let stderr_str = err_handle.join().unwrap_or_default();

            let code = status.and_then(|s| s.code()).unwrap_or(-1);
            let mut combined = String::new();
            if timed_out {
                combined.push_str(&format!("[timed out after {timeout_secs}s]\n"));
            }
            if !stdout_str.trim().is_empty() {
                combined.push_str(&stdout_str);
            }
            if !stderr_str.trim().is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str("[stderr]\n");
                combined.push_str(&stderr_str);
            }
            if combined.trim().is_empty() {
                combined = "(no output)".into();
            }

            let truncated = truncate_output(&combined, 24_000, 400);
            let formatted = format!("exit_code: {code}\n{truncated}");
            if timed_out || code != 0 {
                ToolOutput {
                    content: formatted,
                    is_error: true,
                    extra_parts: Vec::new(),
                }
            } else {
                ToolOutput::ok(formatted)
            }
        })
    }
}
