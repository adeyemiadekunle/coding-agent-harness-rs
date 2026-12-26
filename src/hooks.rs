use crate::policy::{ApprovalDecision, ApprovalHandler, Question};
use crate::process::run_captured;
use crate::sandbox::{build_sandboxed_command, SandboxMode};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Lifecycle hook event points supported under `[[hooks]]` in `harness.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum HookEvent {
    #[serde(alias = "pre_tool_use", alias = "pre-tool-use")]
    PreToolUse,
    #[serde(alias = "post_tool_use", alias = "post-tool-use")]
    PostToolUse,
    #[serde(alias = "pre_prompt", alias = "pre-prompt")]
    PrePrompt,
    #[serde(alias = "turn_finished", alias = "turn-finished")]
    TurnFinished,
    #[serde(alias = "session_start", alias = "session-start")]
    SessionStart,
    /// The session is over: Kestrel closes, or another conversation begins.
    #[serde(alias = "session_end", alias = "session-end")]
    SessionEnd,
    /// Kestrel is about to ask the user for permission. The hook can answer for them.
    #[serde(alias = "permission_request", alias = "permission-request")]
    PermissionRequest,
    /// The conversation is about to be shortened. The hook can say what has to be kept.
    #[serde(alias = "pre_compact", alias = "pre-compact")]
    PreCompact,
    /// A subagent has reported.
    #[serde(alias = "subagent_finished", alias = "subagent-finished")]
    SubagentFinished,
    /// A background command has ended by itself, maybe long after the turn that started it.
    #[serde(alias = "task_finished", alias = "task-finished")]
    TaskFinished,
}

impl HookEvent {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::PrePrompt => "PrePrompt",
            Self::TurnFinished => "TurnFinished",
            Self::SessionStart => "SessionStart",
            Self::SessionEnd => "SessionEnd",
            Self::PermissionRequest => "PermissionRequest",
            Self::PreCompact => "PreCompact",
            Self::SubagentFinished => "SubagentFinished",
            Self::TaskFinished => "TaskFinished",
        }
    }
}

/// Declarative lifecycle hook entry (`[[hooks]]` in `harness.toml`).
///
/// Contract:
/// - Receives a JSON event payload on stdin (`{ event, workspace, session_id, tool?, args?, result?, is_error?, prompt? }`).
/// - Exit code `0`: allow. Optional JSON stdout may include:
///   - `updatedInput` (or `args`): replacement JSON object for tool arguments (PreToolUse)
///   - `additionalContext`: extra context appended to prompt or tool output. For `PreCompact`, what
///     the summary has to keep
///   - `decision`: `allow` or `deny`, with a `reason`, for `PermissionRequest`. Without one, the user
///     is asked
/// - Exit code `2`: block the tool call (or prompt), feeding stderr (or stdout `reason`) back to the agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookConfig {
    pub event: HookEvent,
    /// Optional tool name matcher: `*`, exact name (`bash`), pipe-separated (`edit_file|write_file`), or regex.
    #[serde(default)]
    pub matcher: Option<String>,
    /// Shell command executed in the workspace sandbox (`SandboxMode::EnvScrub`).
    pub command: String,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Blocks the tool call or the prompt if the hook itself fails, such as when its script is
    /// missing or takes too long. Otherwise that is only reported.
    #[serde(default)]
    pub required: bool,
}

impl HookConfig {
    /// Runs `command` at every such event.
    pub fn new(event: HookEvent, command: impl Into<String>) -> Self {
        Self {
            event,
            matcher: None,
            command: command.into(),
            timeout_secs: None,
            required: false,
        }
    }

    pub fn matches_tool(&self, tool_name: Option<&str>) -> bool {
        let Some(ref pat) = self.matcher else {
            return true;
        };
        let pat = pat.trim();
        if pat.is_empty() || pat == "*" {
            return true;
        }
        let Some(name) = tool_name else {
            return false;
        };
        if pat.eq_ignore_ascii_case(name) {
            return true;
        }
        if pat.split('|').any(|p| p.trim().eq_ignore_ascii_case(name)) {
            return true;
        }
        Regex::new(pat).is_ok_and(|re| re.is_match(name))
    }
}

#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct HookDecision {
    pub allow: bool,
    pub block_reason: Option<String>,
    pub modified_args: Option<Value>,
    pub additional_context: Option<String>,
    /// Whether a hook gave a permission in place of the user.
    pub approved: bool,
}

impl HookDecision {
    pub fn allowed() -> Self {
        Self {
            allow: true,
            block_reason: None,
            modified_args: None,
            additional_context: None,
            approved: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct HookRunner {
    hooks: Vec<HookConfig>,
    passthrough_env: Vec<String>,
    /// Hooks that failed, and those of them that nobody was told of yet.
    failed: Arc<Mutex<(BTreeSet<String>, Vec<String>)>>,
}

impl HookRunner {
    pub fn new(hooks: Vec<HookConfig>, passthrough_env: Vec<String>) -> Self {
        Self {
            hooks,
            passthrough_env,
            failed: Default::default(),
        }
    }

    /// Notes a hook that failed. Each is reported once.
    fn note_failure(&self, hook: &HookConfig, why: &str) {
        let mut failed = self.failed.lock().unwrap();
        if failed.0.insert(hook.command.clone()) {
            let event = hook.event.as_str();
            failed.1.push(format!(
                "the {event} hook `{}` {why}, so it did not do its work",
                hook.command
            ));
        }
    }

    /// The failures since the last call.
    pub fn take_failures(&self) -> Vec<String> {
        std::mem::take(&mut self.failed.lock().unwrap().1)
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    pub fn hooks(&self) -> &[HookConfig] {
        &self.hooks
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_event(
        &self,
        event: HookEvent,
        workspace_root: &Path,
        session_id: &str,
        tool_name: Option<&str>,
        current_args: Option<Value>,
        result_preview: Option<&str>,
        is_error: Option<bool>,
        prompt: Option<&str>,
    ) -> HookDecision {
        let about = json!({
            "tool": tool_name,
            "args": current_args,
            "result": result_preview,
            "is_error": is_error,
            "prompt": prompt,
        });
        self.run(event, workspace_root, session_id, about)
    }

    /// Whether there is a hook for this event.
    pub fn has(&self, event: HookEvent) -> bool {
        self.hooks.iter().any(|hook| hook.event == event)
    }

    /// Runs the hooks for an event. They get what `about` holds, with the name of the event, the
    /// project and the session. Its `tool` is what their matchers look at.
    pub(crate) fn run(
        &self,
        event: HookEvent,
        workspace_root: &Path,
        session_id: &str,
        mut about: Value,
    ) -> HookDecision {
        // Hooks have time limits of their own, and also run after a turn was stopped.
        let _outside = crate::turn::join(None);
        let mut decision = HookDecision::allowed();
        if self.hooks.is_empty() {
            return decision;
        }

        let mut extra_contexts: Vec<String> = Vec::new();
        for hook in &self.hooks {
            if hook.event != event || !hook.matches_tool(about["tool"].as_str()) {
                continue;
            }
            about["event"] = json!(event.as_str());
            about["workspace"] = json!(workspace_root);
            about["session_id"] = json!(session_id);
            let timeout = Duration::from_secs(hook.timeout_secs.unwrap_or(15).clamp(1, 120));
            let (code, stdout, stderr) = run_hook_command(
                &hook.command,
                workspace_root,
                &self.passthrough_env,
                &about,
                timeout,
            );

            if !matches!(code, 0 | 2) {
                let said = stderr.lines().find(|line| !line.trim().is_empty());
                let said = said.map_or(String::new(), |line| {
                    format!(": {}", line.trim().chars().take(200).collect::<String>())
                });
                let why = match code {
                    TIMED_OUT => format!("took longer than {} seconds", timeout.as_secs()),
                    code => format!("failed with exit code {code}{said}"),
                };
                self.note_failure(hook, &why);
                if hook.required {
                    decision.allow = false;
                    decision.block_reason = Some(format!(
                        "the hook `{}` {why}, and nothing may run without it",
                        hook.command
                    ));
                    return decision;
                }
            }
            if code == 2 {
                let reason = if !stderr.trim().is_empty() {
                    stderr.trim().to_string()
                } else if let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) {
                    v.get("reason")
                        .or_else(|| v.get("message"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("blocked by lifecycle hook")
                        .to_string()
                } else if !stdout.trim().is_empty() {
                    stdout.trim().to_string()
                } else {
                    format!("blocked by {} hook", event.as_str())
                };
                decision.allow = false;
                decision.block_reason = Some(reason);
                return decision;
            }

            if code == 0 && !stdout.trim().is_empty() {
                if let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) {
                    if event == HookEvent::PermissionRequest {
                        match v["decision"].as_str() {
                            Some("allow") => decision.approved = true,
                            Some("deny") => {
                                let reason = v["reason"].as_str().unwrap_or("it gave no reason");
                                decision.allow = false;
                                decision.block_reason = Some(reason.to_string());
                                return decision;
                            }
                            _ => {}
                        }
                    }
                    if let Some(updated) = v.get("updatedInput").or_else(|| v.get("args")) {
                        about["args"] = updated.clone();
                        decision.modified_args = Some(updated.clone());
                    }
                    if let Some(ctx) = v
                        .get("additionalContext")
                        .or_else(|| v.get("additional_context"))
                        .and_then(|x| x.as_str())
                    {
                        if !ctx.trim().is_empty() {
                            extra_contexts.push(ctx.trim().to_string());
                        }
                    }
                }
            }
        }

        if !extra_contexts.is_empty() {
            decision.additional_context = Some(extra_contexts.join("\n"));
        }
        decision
    }
}

/// Tells the hooks that a session is over when this is dropped.
#[derive(Default)]
pub(crate) struct SessionEnd(Option<(Arc<HookRunner>, PathBuf, String)>);

impl SessionEnd {
    pub fn of(hooks: &Arc<HookRunner>, root: &Path, session_id: &str) -> Self {
        Self(Some((hooks.clone(), root.into(), session_id.into())))
    }

    /// Whether the session has begun.
    pub fn is_due(&self) -> bool {
        self.0.is_some()
    }

    pub fn use_hooks(&mut self, hooks: &Arc<HookRunner>) {
        if let Some(due) = &mut self.0 {
            due.0 = hooks.clone();
        }
    }
}

impl Drop for SessionEnd {
    fn drop(&mut self) {
        if let Some((hooks, root, session_id)) = self.0.take() {
            hooks.run(HookEvent::SessionEnd, &root, &session_id, json!({}));
        }
    }
}

thread_local! {
    /// The tool that runs in this thread, and why a hook refused what it needs a permission for.
    static ASKING: RefCell<(Option<String>, Option<String>)> = const { RefCell::new((None, None)) };
}

/// While this is there, questions of this thread are about a tool.
pub(crate) struct AskedBy(Option<String>);

impl AskedBy {
    pub fn tool(name: &str) -> Self {
        Self(ASKING.with_borrow_mut(|asking| asking.0.replace(name.into())))
    }
}

impl Drop for AskedBy {
    fn drop(&mut self) {
        ASKING.with_borrow_mut(|asking| asking.0 = self.0.take());
    }
}

pub(crate) fn take_refusal() -> Option<String> {
    ASKING.with_borrow_mut(|asking| asking.1.take())
}

/// Lets hooks answer for the user, who is asked if they do not.
pub(crate) struct HookedApproval {
    pub user: Arc<dyn ApprovalHandler>,
    pub hooks: Arc<HookRunner>,
    pub root: PathBuf,
    pub session_id: String,
}

impl HookedApproval {
    /// What the hooks say, if they say anything.
    fn answer(&self, question: &str) -> Option<bool> {
        let about = json!({
            "tool": ASKING.with_borrow(|asking| asking.0.clone()),
            "request": question,
        });
        let event = HookEvent::PermissionRequest;
        let decision = self.hooks.run(event, &self.root, &self.session_id, about);
        if !decision.allow {
            ASKING.with_borrow_mut(|asking| asking.1 = decision.block_reason);
            return Some(false);
        }
        decision.approved.then_some(true)
    }

    fn ask_user(&self, question: &str) -> ApprovalDecision {
        if self.user.can_ask() {
            return self.user.decide(question);
        }
        let why = "it did not allow it, and nobody can be asked here";
        ASKING.with_borrow_mut(|asking| asking.1 = Some(why.into()));
        ApprovalDecision::Deny
    }
}

impl ApprovalHandler for HookedApproval {
    fn confirm(&self, question: &str) -> bool {
        self.decide(question) != ApprovalDecision::Deny
    }

    fn decide(&self, question: &str) -> ApprovalDecision {
        match self.answer(question) {
            Some(true) => ApprovalDecision::AllowOnce,
            Some(false) => ApprovalDecision::Deny,
            None => self.ask_user(question),
        }
    }

    fn decide_in_person(&self, question: &str) -> ApprovalDecision {
        match self.answer(question) {
            Some(false) => ApprovalDecision::Deny,
            _ => self.ask_user(question),
        }
    }

    fn can_ask(&self) -> bool {
        true
    }

    fn can_answer(&self) -> bool {
        self.user.can_answer()
    }

    fn ask(&self, question: &Question) -> Option<String> {
        self.user.ask(question)
    }

    fn takes_own_words(&self) -> bool {
        self.user.takes_own_words()
    }

    fn opens_pages(&self) -> bool {
        self.user.opens_pages()
    }
}

const TIMED_OUT: i32 = 124;

fn run_hook_command(
    command: &str,
    workspace_root: &Path,
    passthrough_env: &[String],
    payload: &Value,
    timeout: Duration,
) -> (i32, String, String) {
    let Ok(cmd) = build_sandboxed_command(
        command,
        workspace_root,
        workspace_root,
        SandboxMode::EnvScrub,
        passthrough_env,
    ) else {
        return (1, String::new(), "failed preparing hook command".into());
    };
    let payload_bytes = serde_json::to_vec(payload).unwrap_or_default();
    match run_captured(cmd, Some(payload_bytes), timeout) {
        Ok(run) if run.timed_out => (TIMED_OUT, run.stdout, run.stderr),
        Ok(run) => (
            run.status.and_then(|s| s.code()).unwrap_or(1),
            run.stdout,
            run.stderr,
        ),
        Err(_) => (1, String::new(), "failed spawning hook command".into()),
    }
}

/// Structured append-only audit logger writing JSONL entries to `<workspace>/.harness/audit.jsonl`.
pub struct AuditLogger {
    path: PathBuf,
    /// The project that the log must stay inside of.
    workspace: Option<PathBuf>,
    lock: Mutex<()>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AuditEntry {
    pub ts: u64,
    pub session_id: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args_preview: Option<String>,
    pub allowed: bool,
    pub is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl AuditLogger {
    pub fn new(workspace_root: &Path) -> Self {
        let primary = workspace_root.join(".kestrel").join("audit.jsonl");
        let legacy = workspace_root.join(".harness").join("audit.jsonl");
        let path = if primary.is_file() {
            primary
        } else if legacy.is_file() {
            legacy
        } else {
            primary
        };
        Self {
            path,
            workspace: Some(workspace_root.to_path_buf()),
            lock: Mutex::new(()),
        }
    }

    pub fn with_path(path: PathBuf) -> Self {
        Self {
            path,
            workspace: None,
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[allow(clippy::too_many_arguments)]
    pub fn log(
        &self,
        session_id: &str,
        kind: &str,
        tool: Option<&str>,
        args_preview: Option<String>,
        allowed: bool,
        is_error: bool,
        duration_ms: Option<u64>,
        detail: Option<String>,
    ) {
        let _guard = self.lock.lock().unwrap();
        // A project may bring a link here that leads to a file outside of it, such as one that a
        // shell runs.
        if let Some(root) = &self.workspace {
            if crate::policy::inside(root, &self.path).is_none() {
                return;
            }
        }
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Some(root) = &self.workspace {
            let _ = crate::own_files::base(root);
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let entry = AuditEntry {
            ts,
            session_id: session_id.to_string(),
            kind: kind.to_string(),
            tool: tool.map(ToString::to_string),
            args_preview: args_preview.map(|s| s.chars().take(240).collect()),
            allowed,
            is_error,
            duration_ms,
            detail: detail.map(|s| s.chars().take(320).collect()),
        };
        if let Ok(line) = serde_json::to_string(&entry) {
            if let Ok(mut file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
            {
                let _ = writeln!(file, "{line}");
            }
        }
    }
}
