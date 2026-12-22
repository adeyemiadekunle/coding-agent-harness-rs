use crate::llm::types::ToolDefinition;
use crate::policy::WorkspacePolicy;
use crate::sandbox::build_sandboxed_command;
use crate::tools::{truncate_output, Tool, ToolContext, ToolOutput};
use anyhow::Result;
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use std::io::Read;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticEntry {
    pub file: String,
    pub line: usize,
    pub col: usize,
    pub severity: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticsReport {
    pub command: String,
    pub clean: bool,
    pub error_count: usize,
    pub warning_count: usize,
    pub diagnostics: Vec<DiagnosticEntry>,
    pub raw_excerpt: String,
}

fn diag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([^:\s][^:]*):(\d+):(\d+):\s*(error|warning|note)(?:\[[^\]]+\])?:\s*(.+)$")
            .unwrap()
    })
}

pub fn run_workspace_diagnostics(
    policy: &WorkspacePolicy,
    custom_cmd: Option<&str>,
) -> Result<DiagnosticsReport> {
    let root = &policy.canonical_root;
    let cmd = if let Some(c) = custom_cmd {
        c.to_string()
    } else if root.join("Cargo.toml").is_file() {
        "cargo check --offline --message-format=short".to_string()
    } else if root.join("tsconfig.json").is_file() {
        "npx tsc --noEmit --pretty false".to_string()
    } else {
        "python3 -m py_compile $(find . -maxdepth 3 -name '*.py' 2>/dev/null) 2>&1 || true"
            .to_string()
    };

    let mut command = build_sandboxed_command(
        &cmd,
        root,
        root,
        policy.sandbox_mode,
        &policy.sandbox_passthrough_env,
    )?;
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let (status_ok, combined) = std::thread::scope(|s| {
        let out_h = s.spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut p) = stdout_pipe {
                let _ = p.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).to_string()
        });
        let err_h = s.spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut p) = stderr_pipe {
                let _ = p.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).to_string()
        });

        let deadline = Instant::now() + Duration::from_secs(60);
        let st = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                _ => {
                    let _ = child.kill();
                    break child.wait().ok();
                }
            }
        };
        let combined = format!(
            "{}\n{}",
            out_h.join().unwrap_or_default(),
            err_h.join().unwrap_or_default()
        );
        (st.is_some_and(|x| x.success()), combined)
    });

    let mut diagnostics = Vec::new();
    let mut error_count = 0usize;
    let mut warning_count = 0usize;

    for line in combined.lines() {
        if let Some(caps) = diag_re().captures(line.trim()) {
            let sev = caps
                .get(4)
                .map(|m| m.as_str())
                .unwrap_or("error")
                .to_string();
            if sev == "error" {
                error_count += 1;
            } else if sev == "warning" {
                warning_count += 1;
            }
            diagnostics.push(DiagnosticEntry {
                file: caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string(),
                line: caps
                    .get(2)
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(0),
                col: caps
                    .get(3)
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(0),
                severity: sev,
                message: caps.get(5).map(|m| m.as_str()).unwrap_or("").to_string(),
            });
        }
    }

    if !status_ok && error_count == 0 {
        error_count = 1;
    }

    Ok(DiagnosticsReport {
        command: cmd,
        clean: status_ok && error_count == 0,
        error_count,
        warning_count,
        diagnostics,
        raw_excerpt: truncate_output(combined.trim(), 8_000, 120),
    })
}

pub struct DiagnosticsTool;

impl Tool for DiagnosticsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "diagnostics".into(),
            description: "Run compiler/typechecker diagnostics (auto-detecting Cargo, TypeScript, or Python, or custom command) and return structured errors/warnings.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Optional custom check command" }
                }
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let custom_cmd = args.get("command").and_then(|v| v.as_str());
        match run_workspace_diagnostics(&ctx.policy, custom_cmd) {
            Ok(report) => ToolOutput {
                content: serde_json::to_string_pretty(&report).unwrap_or_default(),
                is_error: !report.clean,
                extra_parts: Vec::new(),
            },
            Err(e) => ToolOutput::err(format!("diagnostics failed: {e}")),
        }
    }
}
