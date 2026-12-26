use crate::llm::types::ToolDefinition;
use crate::policy::{ActionKind, WorkspacePolicy};
use crate::process::run_captured;
use crate::tools::search_tools::walk_files;
use crate::tools::{truncate_output, Tool, ToolContext, ToolOutput};
use crate::verify::{checks_for, CARGO_CHECK};
use anyhow::{Context, Result};
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

const CHECK_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct DiagnosticEntry {
    pub file: String,
    pub line: usize,
    pub col: usize,
    pub severity: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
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

/// `src/a.ts(3,5): error TS2322: message`
fn tsc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([^\s(][^(]*)\((\d+),(\d+)\):\s*(error|warning)\s+(.+)$").unwrap()
    })
}

/// `vet: ./main.go:3:5: message`, where every finding is an error.
fn go_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:vet: )?(\S+\.go):(\d+):(\d+):()\s*(.+)$").unwrap())
}

pub fn run_workspace_diagnostics(
    policy: &WorkspacePolicy,
    custom_cmd: Option<&str>,
) -> Result<DiagnosticsReport> {
    let root = &policy.canonical_root;
    if let Some(cmd) = custom_cmd {
        return run_check(policy, cmd, root);
    }
    let reports = policy.roots().map(|root| check_folder(policy, root));
    let reports: Vec<_> = reports.collect::<Result<_>>()?;
    reports
        .into_iter()
        .flatten()
        .reduce(DiagnosticsReport::merge)
        .context("no Cargo, TypeScript, Go or Python code to check here; pass `command`")
}

fn check_folder(policy: &WorkspacePolicy, root: &Path) -> Result<Vec<DiagnosticsReport>> {
    let files: Vec<PathBuf> = ["Cargo.toml", "tsconfig.json", "go.mod"]
        .iter()
        .map(|name| root.join(name))
        .filter(|path| path.is_file())
        .map(|path| match path.file_name().and_then(|n| n.to_str()) {
            Some("tsconfig.json") => root.join("index.ts"),
            _ => path,
        })
        .chain(
            walk_files(root, false, false)
                .filter(|e| e.path().extension().is_some_and(|x| x == "py"))
                .map(|e| e.into_path())
                .take(200),
        )
        .collect();
    let mut reports = Vec::new();
    for check in checks_for(root, &files) {
        reports.push(run_check(policy, &check.command, &check.dir)?);
    }
    Ok(reports)
}

impl DiagnosticsReport {
    fn merge(mut self, other: Self) -> Self {
        self.command.push('\n');
        self.command.push_str(&other.command);
        self.clean &= other.clean;
        self.error_count += other.error_count;
        self.warning_count += other.warning_count;
        self.diagnostics.extend(other.diagnostics);
        self.raw_excerpt.push('\n');
        self.raw_excerpt.push_str(&other.raw_excerpt);
        self
    }
}

/// Runs one check command in `dir`.
pub fn run_check(policy: &WorkspacePolicy, cmd: &str, dir: &Path) -> Result<DiagnosticsReport> {
    let report = run_once(policy, cmd, dir)?;
    // Without a network, dependencies that only the tests need may be missing. The code itself can
    // still be checked.
    if cmd == CARGO_CHECK && !report.clean && report.diagnostics.is_empty() {
        return run_once(policy, cmd.trim_end_matches(" --all-targets"), dir);
    }
    Ok(report)
}

/// Compilers may use colors even when no one looks, such as with `CARGO_TERM_COLOR=always`.
fn without_colors(text: &str) -> String {
    let mut parts = text.split("\x1b[");
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        // The code ends with its first letter.
        let end = part.find(|c: char| ('@'..='~').contains(&c));
        out.push_str(end.map_or("", |end| &part[end + 1..]));
    }
    out
}

fn run_once(policy: &WorkspacePolicy, cmd: &str, dir: &Path) -> Result<DiagnosticsReport> {
    // Checks run compilers and build scripts, so they need the same approval as `bash`.
    policy.check_action(&ActionKind::ShellCommand(cmd.to_string()))?;

    let command = policy.shell(cmd, dir, false)?;
    let run = run_captured(command, None, CHECK_TIMEOUT)?;
    let status_ok = run.success();
    let mut combined = without_colors(&format!("{}\n{}", run.stdout, run.stderr));
    if run.timed_out {
        combined.push_str("\n[timed out]");
    }

    let mut diagnostics = Vec::new();
    let mut error_count = 0usize;
    let mut warning_count = 0usize;

    for line in combined.lines() {
        let line = line.trim();
        let caps = [diag_re(), tsc_re(), go_re()]
            .iter()
            .find_map(|re| re.captures(line));
        if let Some(caps) = caps {
            let sev = caps
                .get(4)
                .map(|m| m.as_str())
                .filter(|s| !s.is_empty())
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
        command: cmd.to_string(),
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
            description: "Run compiler/typechecker diagnostics (auto-detecting Cargo, TypeScript, Go, or Python, or custom command) and return structured errors/warnings.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Optional custom check command" }
                }
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        false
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
