use crate::paths::PathExt;
use crate::sandbox::SandboxMode;
use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{self, BufRead, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// Reads files, and changes and runs nothing.
    ReadOnly,
    /// Changes files in the workspace and runs commands, without asking.
    #[default]
    #[serde(alias = "yolo")] // An old name for the same behavior, still found in config files.
    WorkspaceWrite,
    /// Asks before each change and command.
    Interactive,
}

impl PermissionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::Interactive => "interactive",
        }
    }
}

#[derive(Debug, Clone)]
pub enum ActionKind {
    ReadFile(PathBuf),
    WriteFile(PathBuf),
    ShellCommand(String),
    /// A side-effecting tool implemented outside the harness (MCP server, webhook, SDK host).
    ExternalTool(String),
}

pub trait ApprovalHandler: Send + Sync {
    fn confirm(&self, action_summary: &str) -> bool;

    /// Whether there is somebody to ask.
    fn can_ask(&self) -> bool {
        true
    }
}

#[derive(Debug, Default)]
pub struct AutoApprovalHandler {
    pub allow: bool,
}

impl ApprovalHandler for AutoApprovalHandler {
    fn confirm(&self, _action_summary: &str) -> bool {
        self.allow
    }
}

#[derive(Debug, Default)]
pub struct StdinApprovalHandler;

impl ApprovalHandler for StdinApprovalHandler {
    fn can_ask(&self) -> bool {
        io::IsTerminal::is_terminal(&io::stdin())
    }

    fn confirm(&self, action_summary: &str) -> bool {
        let _hold = crate::status::hold();
        eprint!("[approval] Allow {action_summary}? [y/N]: ");
        let _ = io::stderr().flush();
        let _reading = crate::process::TERMINAL_INPUT.lock().unwrap();
        #[cfg(unix)]
        if io::IsTerminal::is_terminal(&io::stdin()) {
            while !crate::process::line_ready(std::time::Duration::from_millis(100)) {
                if crate::turn::stopped() {
                    return false;
                }
            }
        }
        let mut line = String::new();
        if io::stdin().lock().read_line(&mut line).is_ok() {
            let trimmed = line.trim().to_ascii_lowercase();
            return trimmed == "y" || trimmed == "yes";
        }
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    AllowOnce,
    AlwaysAllowCategory,
    Deny,
}

pub struct ApprovalRequest {
    pub action_summary: String,
    pub reply_tx: mpsc::Sender<ApprovalDecision>,
}

/// Non-stdin channel-based approval handler used by interactive UIs (such as the `ratatui` TUI)
/// to display a modal confirmation dialog without blocking or corrupting raw terminal mode.
pub struct ChannelApprovalHandler {
    req_tx: Mutex<mpsc::Sender<ApprovalRequest>>,
    always_allowed: Mutex<HashSet<String>>,
}

impl ChannelApprovalHandler {
    pub fn new(req_tx: mpsc::Sender<ApprovalRequest>) -> Self {
        Self {
            req_tx: Mutex::new(req_tx),
            always_allowed: Mutex::new(HashSet::new()),
        }
    }

    /// "Always allow" category. External tools and skills each have their own, so approving one
    /// never approves the others.
    pub fn category_for_summary(summary: &str) -> String {
        if summary.starts_with("use external tool ") || summary.starts_with("load skill ") {
            return summary.to_ascii_lowercase();
        }
        summary
            .split_whitespace()
            .next()
            .unwrap_or("action")
            .to_ascii_lowercase()
    }
}

impl ApprovalHandler for ChannelApprovalHandler {
    fn confirm(&self, action_summary: &str) -> bool {
        let cat = Self::category_for_summary(action_summary);
        if self.always_allowed.lock().unwrap().contains(&cat) {
            return true;
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        let req = ApprovalRequest {
            action_summary: action_summary.to_string(),
            reply_tx,
        };
        if self.req_tx.lock().unwrap().send(req).is_err() {
            return false;
        }
        match crate::turn::receive(&reply_rx, None) {
            Some(ApprovalDecision::AllowOnce) => true,
            Some(ApprovalDecision::AlwaysAllowCategory) => {
                self.always_allowed.lock().unwrap().insert(cat);
                true
            }
            Some(ApprovalDecision::Deny) | None => false,
        }
    }
}

#[derive(Clone)]
pub struct WorkspacePolicy {
    pub workspace_root: PathBuf,
    pub canonical_root: PathBuf,
    pub mode: PermissionMode,
    pub sandbox_mode: SandboxMode,
    pub sandbox_passthrough_env: Vec<String>,
    pub approval: Arc<dyn ApprovalHandler>,
}

impl WorkspacePolicy {
    pub fn new(workspace_root: PathBuf, mode: PermissionMode) -> Result<Self> {
        let canonical_root = workspace_root.canonical().with_context(|| {
            format!(
                "failed to canonicalize workspace {}",
                workspace_root.display()
            )
        })?;
        Ok(Self {
            workspace_root,
            canonical_root,
            mode,
            sandbox_mode: SandboxMode::Auto,
            sandbox_passthrough_env: Vec::new(),
            approval: Arc::new(StdinApprovalHandler),
        })
    }

    pub fn with_approval(mut self, approval: Arc<dyn ApprovalHandler>) -> Self {
        self.approval = approval;
        self
    }

    /// Resolves a relative or workspace-scoped path and verifies it stays inside `canonical_root`.
    /// Handles not-yet-created files by canonicalizing the deepest existing ancestor.
    pub fn resolve_workspace_path(&self, raw_path: &str) -> Result<PathBuf> {
        let p = Path::new(raw_path);
        let joined = if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.workspace_root.join(p)
        };

        let normalized = lexical_normalize(&joined);
        if let Ok(canon) = normalized.canonical() {
            if !canon.starts_with(&self.canonical_root) {
                bail!(
                    "path '{}' resolves outside workspace root '{}'",
                    raw_path,
                    self.canonical_root.display()
                );
            }
            return Ok(canon);
        }

        // Walk up until an existing ancestor is found, canonicalize it, and verify confinement.
        let mut remainder = Vec::new();
        let mut cursor = normalized.as_path();
        while !cursor.exists() {
            if let Some(name) = cursor.file_name() {
                remainder.push(name.to_os_string());
            }
            match cursor.parent() {
                Some(parent) => cursor = parent,
                None => bail!("cannot resolve path '{}' inside workspace", raw_path),
            }
        }

        let canon_ancestor = cursor
            .canonical()
            .with_context(|| format!("failed to canonicalize ancestor for '{}'", raw_path))?;
        if !canon_ancestor.starts_with(&self.canonical_root) {
            bail!(
                "path '{}' escapes workspace root '{}'",
                raw_path,
                self.canonical_root.display()
            );
        }

        let mut resolved = canon_ancestor;
        for part in remainder.into_iter().rev() {
            resolved.push(part);
        }
        Ok(resolved)
    }

    pub fn check_action(&self, action: &ActionKind) -> Result<()> {
        match action {
            ActionKind::ReadFile(_) => Ok(()),
            ActionKind::WriteFile(path) => match self.mode {
                PermissionMode::ReadOnly => {
                    bail!("write blocked in read-only mode: {}", path.display())
                }
                PermissionMode::WorkspaceWrite => Ok(()),
                PermissionMode::Interactive => {
                    if self
                        .approval
                        .confirm(&format!("write to {}", path.display()))
                    {
                        Ok(())
                    } else {
                        bail!("user denied write to {}", path.display())
                    }
                }
            },
            ActionKind::ExternalTool(name) => match self.mode {
                PermissionMode::ReadOnly => {
                    bail!("external tool '{name}' blocked in read-only mode")
                }
                PermissionMode::WorkspaceWrite => Ok(()),
                PermissionMode::Interactive => {
                    if self.approval.confirm(&format!("use external tool {name}")) {
                        Ok(())
                    } else {
                        bail!("user denied external tool '{name}'")
                    }
                }
            },
            ActionKind::ShellCommand(cmd) => {
                if is_catastrophic_shell_command(cmd) {
                    bail!("blocked catastrophic shell command: {cmd}");
                }
                match self.mode {
                    PermissionMode::ReadOnly => {
                        bail!("shell command blocked in read-only mode: {cmd}")
                    }
                    PermissionMode::WorkspaceWrite => Ok(()),
                    PermissionMode::Interactive => {
                        if self.approval.confirm(&format!("run command `{cmd}`")) {
                            Ok(())
                        } else {
                            bail!("user denied shell command: {cmd}")
                        }
                    }
                }
            }
        }
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            _ => out.push(comp),
        }
    }
    out
}

fn is_catastrophic_shell_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    lower.contains("rm -rf /")
        || lower.contains("rm -fr /")
        || lower.contains(":(){ :|:& };:")
        || lower.contains("mkfs.")
        || (lower.contains("dd ") && lower.contains("of=/dev/"))
}
