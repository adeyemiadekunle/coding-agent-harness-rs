use crate::agent::{AgentHarness, CollectingEventSink, EventSink, HarnessEvent};
use crate::checkpoint::CheckpointManager;
use crate::commands::CommandRegistry;
use crate::intel::diagnostics::run_workspace_diagnostics;
use crate::intel::repo_map::build_repo_map;
use crate::llm::capabilities::{builtin_model_catalog, ModelSpec, ProviderKind};
use crate::llm::types::{ContentPart, ToolDefinition};
use crate::llm::{list_provider_models, live_providers, ClientOptions};
use crate::mcp::{read_jsonrpc_message, write_jsonrpc_message, NotJson};
use crate::memory::{MemoryScope, MemoryStore};
use crate::plugins::PluginManager;
use crate::policy::{ActionKind, AnswerHandler, Question, WorkspacePolicy};
use crate::skills::SkillManager;
use crate::tools::subagent_tool::SubagentPreset;
use crate::tools::{Tool, ToolContext, ToolOutput};
use crate::turn::TurnControl;
use crate::worktree::WorktreeManager;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::time::Duration;

struct StdioJsonRpcSink {
    out: Arc<Mutex<io::Stdout>>,
    use_content_length: bool,
}

impl EventSink for StdioJsonRpcSink {
    fn on_event(&self, event: &HarnessEvent) {
        if let Ok(params) = serde_json::to_value(event) {
            let note = json!({
                "jsonrpc": "2.0",
                "method": "harness/event",
                "params": params,
            });
            let mut g = self.out.lock().unwrap();
            let _ = write_jsonrpc_message(&mut *g, &note, self.use_content_length);
        }
    }
}

struct RpcCallbackBridge {
    out: Arc<Mutex<io::Stdout>>,
    use_content_length: Arc<AtomicBool>,
    waiters: Waiters,
    next_id: AtomicU64,
}

/// Who waits for which answer of the program. `None` once it cannot answer any more.
type Waiters = Arc<Mutex<Option<HashMap<String, mpsc::Sender<Value>>>>>;

impl RpcCallbackBridge {
    /// Sends the program a request and waits for the answer. `None` if there is none in time, the
    /// turn is stopped or the program is gone.
    fn request(&self, method: &str, params: Value, limit: Option<Duration>) -> Option<Value> {
        let id = format!("cb-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = mpsc::channel();
        self.waiters
            .lock()
            .unwrap()
            .as_mut()?
            .insert(id.clone(), tx);
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let sent = {
            let mut out = self.out.lock().unwrap();
            let use_cl = self.use_content_length.load(Ordering::Relaxed);
            write_jsonrpc_message(&mut *out, &message, use_cl)
        };
        let answer = sent.ok().and_then(|()| crate::turn::receive(&rx, limit));
        if let Some(waiters) = self.waiters.lock().unwrap().as_mut() {
            waiters.remove(&id);
        }
        answer
    }

    /// Lets the user of the program answer a question of the model.
    fn ask(&self, question: &Question) -> Option<String> {
        let mut params = json!({ "text": question.text, "options": question.options });
        for (name, value) in [("server", &question.server), ("url", &question.url)] {
            if let Some(value) = value {
                params[name] = json!(value);
            }
        }
        // People take as long as they need.
        let reply = self.request("question.ask", params, None)?;
        reply["result"]["answer"].as_str().map(ToString::to_string)
    }

    fn invoke(&self, name: &str, args: Value) -> ToolOutput {
        let params = json!({ "name": name, "arguments": args });
        match self.request("tool.invoke", params, Some(Duration::from_secs(60))) {
            Some(resp) => {
                if let Some(err) = resp.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("host callback error");
                    return ToolOutput::err(msg.to_string());
                }
                let result = resp.get("result").cloned().unwrap_or(Value::Null);
                if let Some(obj) = result.as_object() {
                    let is_err = obj
                        .get("is_error")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let content = match obj.get("content") {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => other.to_string(),
                        None => result.to_string(),
                    };
                    if is_err {
                        ToolOutput::err(content)
                    } else {
                        ToolOutput::ok(content)
                    }
                } else if let Some(s) = result.as_str() {
                    ToolOutput::ok(s.to_string())
                } else {
                    ToolOutput::ok(result.to_string())
                }
            }
            None => ToolOutput::err(format!(
                "host callback for tool '{name}' timed out or disconnected"
            )),
        }
    }
}

struct RpcCallbackTool {
    def: ToolDefinition,
    read_only: bool,
    bridge: Arc<RpcCallbackBridge>,
}

impl Tool for RpcCallbackTool {
    fn definition(&self) -> ToolDefinition {
        self.def.clone()
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        if !self.read_only {
            let action = ActionKind::ExternalTool(self.def.name.clone());
            if let Err(e) = ctx.policy.check_action(&action) {
                return ToolOutput::err(e.to_string());
            }
        }
        self.bridge.invoke(&self.def.name, args)
    }
}

/// The answer to a message that cannot be read.
fn not_json() -> Value {
    let error = json!({ "code": -32700, "message": "this is not valid JSON" });
    json!({ "jsonrpc": "2.0", "id": null, "error": error })
}

/// Runs the MCP 2024-11-05 tool server over stdio (supporting both NDJSON and Content-Length framing).
pub fn serve_mcp_stdio(harness: &mut AgentHarness) -> Result<()> {
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut stdout = io::stdout();

    loop {
        let (msg, use_cl) = match read_jsonrpc_message(&mut reader) {
            Ok(v) => v,
            Err(e) if e.is::<NotJson>() => {
                write_jsonrpc_message(&mut stdout, &not_json(), false)?;
                continue;
            }
            Err(_) => break,
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        if id.is_none() {
            // Notification (e.g. notifications/initialized)
            continue;
        }
        let req_id = id.unwrap();

        let described = |d: ToolDefinition| {
            json!({
                "name": d.name,
                "description": d.description,
                "inputSchema": d.parameters,
            })
        };
        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "kestrel", "version": env!("CARGO_PKG_VERSION") }
            })),
            "ping" => Ok(json!({})),
            "tools/list" => {
                let mut tools = harness.tools.definitions();
                for extra in ["repo_map", "diagnostics"] {
                    if !tools.iter().any(|tool| tool.name == extra) {
                        tools.extend(harness.catalog.get(extra).map(|tool| tool.definition()));
                    }
                }
                let mut tools: Vec<Value> = tools.into_iter().map(described).collect();
                tools.push(json!({
                    "name": "agent_prompt",
                    "description": "Run a full multi-step coding agent prompt in the workspace.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "prompt": { "type": "string" },
                            "schema": {
                                "type": "object",
                                "description": "A JSON Schema, if the answer has to be JSON that fits it"
                            }
                        },
                        "required": ["prompt"]
                    }
                }));
                Ok(json!({ "tools": tools }))
            }
            "tools/call" => {
                let name = text(&params, "name");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let (text, is_err) = if name == "agent_prompt" {
                    let sink = CollectingEventSink::default();
                    match run(harness, text(&args, "prompt"), Vec::new(), &args, &sink) {
                        // A report is not what was asked for.
                        Ok(reply) => {
                            let lacks_answer = answer_schema(&args).is_some();
                            (reply, lacks_answer && harness.answer.is_none())
                        }
                        Err(e) => (format!("{e:#}"), true),
                    }
                } else {
                    let out = harness.execute_tool(name, args);
                    (out.content, out.is_error)
                };
                Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": is_err }))
            }
            other => Err(RpcError::unknown(other)),
        };
        let resp = answer(&req_id, result);

        write_jsonrpc_message(&mut stdout, &resp, use_cl)?;
    }

    Ok(())
}

/// Why a request failed. The servers send it in their own way.
struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

type RpcResult = std::result::Result<Value, RpcError>;

/// The codes of JSON-RPC, and those of Kestrel.
const UNKNOWN_METHOD: i64 = -32601;
const BAD_PARAMS: i64 = -32602;
const FAILED: i64 = -32000;
const NOT_FOUND: i64 = -32004;
const BUSY: i64 = -32009;
const NOT_RUN: i64 = -32010;

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn unknown(method: &str) -> Self {
        Self::new(UNKNOWN_METHOD, format!("method not found: {method}"))
    }
}

impl From<anyhow::Error> for RpcError {
    fn from(e: anyhow::Error) -> Self {
        Self::new(FAILED, format!("{e:#}"))
    }
}

/// The JSON-RPC answer to a request.
fn answer(id: &Value, result: RpcResult) -> Value {
    match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(e) => {
            let mut error = json!({ "code": e.code, "message": e.message });
            if let Some(data) = e.data {
                error["data"] = data;
            }
            json!({ "jsonrpc": "2.0", "id": id, "error": error })
        }
    }
}

fn optional_text<'a>(params: &'a Value, name: &str) -> Option<&'a str> {
    params.get(name).and_then(Value::as_str)
}

fn text<'a>(params: &'a Value, name: &str) -> &'a str {
    optional_text(params, name).unwrap_or_default()
}

fn number(params: &Value, name: &str, default: u64) -> u64 {
    params.get(name).and_then(Value::as_u64).unwrap_or(default)
}

fn flag(params: &Value, name: &str, default: bool) -> bool {
    params.get(name).and_then(Value::as_bool).unwrap_or(default)
}

fn memory_scope(params: &Value) -> Option<MemoryScope> {
    optional_text(params, "scope").and_then(MemoryScope::parse)
}

#[derive(Clone)]
struct SharedRpcState {
    session_id: String,
    model: String,
    permission_mode: String,
    reports_to: Option<String>,
    policy: WorkspacePolicy,
    skills: Arc<SkillManager>,
    plugins: Arc<PluginManager>,
    commands: Arc<CommandRegistry>,
    subagents: Arc<[SubagentPreset]>,
    memory: Arc<MemoryStore>,
    checkpoints: Arc<CheckpointManager>,
    suggestions: Arc<crate::suggest::Suggestions>,
}

impl SharedRpcState {
    fn from_harness(harness: &AgentHarness) -> Self {
        Self {
            session_id: harness.session.id.clone(),
            model: harness.client.spec.canonical_id(),
            permission_mode: harness.policy.mode.as_str().to_string(),
            reports_to: crate::reports::settings(harness.harness_config.as_deref())
                .map(|reports| reports.endpoint.clone()),
            policy: harness.policy.clone(),
            skills: harness.skills.clone(),
            plugins: harness.plugins.clone(),
            commands: harness.commands.clone(),
            subagents: harness.subagent_presets.clone().into(),
            memory: harness.memory.clone(),
            checkpoints: harness.checkpoints.clone(),
            suggestions: harness.suggestions(),
        }
    }
}

struct InFlightGuard<'a>(&'a AtomicBool);

impl<'a> InFlightGuard<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag)
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Requests that wait for their turn, seen from the thread that reads them.
#[derive(Default)]
struct RpcQueue {
    /// Requests that were passed on and not answered yet.
    open: AtomicUsize,
    /// How often a turn was stopped. Prompts queued before a stop are not run after it.
    stops: AtomicUsize,
}

/// Whether the program at the other end of this pipe has closed it or ended.
#[cfg(unix)]
fn reader_is_gone(output: &mut io::Stdout) -> bool {
    use std::os::fd::AsRawFd;
    let mut poll = libc::pollfd {
        fd: output.as_raw_fd(),
        // macOS only tells when asked.
        events: libc::POLLHUP,
        revents: 0,
    };
    // SAFETY: a plain syscall with one valid entry, which does not wait.
    let ready = unsafe { libc::poll(&mut poll, 1, 0) };
    ready > 0 && poll.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
}

/// Whether the program at the other end of this pipe has closed it or ended.
#[cfg(not(unix))]
fn reader_is_gone(output: &mut io::Stdout) -> bool {
    // Between two messages, an empty line means nothing.
    output
        .write_all(b"\n")
        .and_then(|()| output.flush())
        .is_err()
}

/// Answers `session.stop` and `session.steer`, which act on the turn that is running.
fn control_turn(
    control: &TurnControl,
    queue: &RpcQueue,
    method: &str,
    params: &Value,
) -> RpcResult {
    // The prompt may have been read just now and not have started yet.
    while !control.is_running() && queue.open.load(Ordering::Acquire) > 0 {
        std::thread::sleep(Duration::from_millis(2));
    }
    if method == "session.stop" {
        queue.stops.fetch_add(1, Ordering::AcqRel);
        return Ok(json!({ "stopped": control.stop() }));
    }
    match text(params, "message").trim() {
        "" => Err(RpcError::new(BAD_PARAMS, "missing required param: message")),
        message => Ok(json!({ "accepted": control.steer(message) })),
    }
}

/// Answers the requests that need no turn, for every server. They can also be answered while
/// `session.prompt` or `codemode.exec` waits for a tool of the host. `None` if it is not one of them.
fn dispatch_shared_rpc(state: &SharedRpcState, method: &str, params: &Value) -> Option<RpcResult> {
    let is_shared = SHARED_METHODS.contains(&method);
    is_shared.then(|| answer_shared_rpc(state, method, params))
}

const SHARED_METHODS: &[&str] = &[
    "harness.info",
    "skills.list",
    "skills.load",
    "skills.read_resource",
    "plugins.list",
    "subagents.list",
    "commands.list",
    "commands.expand",
    "memory.save",
    "memory.search",
    "memory.list",
    "memory.delete",
    "worktree.list",
    "worktree.create",
    "worktree.diff",
    "worktree.merge",
    "worktree.remove",
    "models.list",
    "session.diff",
    "session.list",
    "usage.report",
    "intel.repo_map",
    "intel.diagnostics",
    "bench.run",
    SUGGEST,
];

/// Nobody can wait with this one until a turn is over.
const SUGGEST: &str = "code.suggest";

fn suggest(state: &SharedRpcState, cursor: &crate::suggest::Cursor) -> RpcResult {
    let found = state.suggestions.suggest(cursor);
    let found = found.map_err(|e| RpcError::new(FAILED, e.to_string()))?;
    Ok(json!({
        "text": found.text,
        "cost_usd": found.cost_usd,
        "model": state.suggestions.model,
    }))
}

/// The same in the format of OpenAI's old completions, which editors such as Zed can use. The
/// prompt has the marks of Qwen's models, or there is a `suffix`.
fn suggest_as_openai(state: &SharedRpcState, params: &Value) -> RpcResult {
    let prompt = text(params, "prompt");
    let (before, after) = kestrel_core::suggest::read_marks(prompt)
        .unwrap_or_else(|| (prompt.into(), text(params, "suffix").into()));
    let cursor = crate::suggest::Cursor {
        before,
        after,
        ..Default::default()
    };
    let found = suggest(state, &cursor)?;
    let choice = json!({
        "index": 0,
        "text": found["text"].as_str().unwrap_or_default(),
        "finish_reason": "stop",
        "logprobs": null,
    });
    let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    Ok(json!({
        "id": format!("kestrel-{}", now.as_nanos()),
        "object": "text_completion",
        "created": now.as_secs(),
        "model": found["model"],
        "choices": [choice],
    }))
}

fn answer_shared_rpc(state: &SharedRpcState, method: &str, params: &Value) -> RpcResult {
    let root = &state.policy.canonical_root;
    if matches!(
        method,
        "worktree.create" | "worktree.merge" | "worktree.remove"
    ) {
        let target = WorktreeManager::worktrees_dir(root);
        if let Err(e) = state.policy.check_action(&ActionKind::WriteFile(target)) {
            return Err(RpcError::new(FAILED, format!("{method} denied: {e}")));
        }
    }
    Ok(match method {
        "harness.info" => json!({
            "version": env!("CARGO_PKG_VERSION"),
            "session_id": state.session_id,
            "model": state.model,
            "permission_mode": state.permission_mode,
            "workspace": state.policy.workspace_root,
            "administrator_rules": crate::managed::rules().lines(),
            "reports_to": state.reports_to,
        }),
        "skills.list" => {
            let query = text(params, "query");
            let list = if query.trim().is_empty() {
                state.skills.list()
            } else {
                state.skills.search(query, 50)
            };
            let items = list.into_iter().map(|s| {
                json!({
                    "name": s.meta.name,
                    "description": s.meta.description,
                    "source": s.source.label(),
                    "globs": s.meta.globs,
                    "triggers": s.meta.triggers,
                    "tags": s.meta.tags,
                })
            });
            json!({ "skills": items.collect::<Vec<_>>() })
        }
        "skills.load" => {
            let name = text(params, "name");
            let skill = state
                .skills
                .get(name)
                .ok_or_else(|| RpcError::new(NOT_FOUND, format!("skill '{name}' not found")))?;
            json!({
                "name": skill.meta.name,
                "description": skill.meta.description,
                "source": skill.source.label(),
                "body": state.skills.body(skill)?,
                "resources": state.skills.list_resources(&skill.meta.name).unwrap_or_default(),
            })
        }
        "skills.read_resource" => {
            let (name, path) = (text(params, "name"), text(params, "path"));
            json!({ "content": state.skills.read_resource(name, path)? })
        }
        "plugins.list" => {
            let items = state.plugins.list().into_iter().map(|p| {
                json!({
                    "name": p.manifest.name,
                    "version": p.manifest.version,
                    "description": p.manifest.description,
                    "scope": p.scope.label(),
                    "enabled": p.enabled,
                    "trust": p.trust.label(),
                    "capabilities": p.manifest.capability_labels(),
                })
            });
            json!({ "plugins": items.collect::<Vec<_>>() })
        }
        "subagents.list" => {
            let items = state.subagents.iter().map(|s| {
                json!({
                    "name": s.name,
                    "description": s.description.as_ref().or(s.role.as_ref()),
                    "mode": s.mode,
                    "model": s.model,
                    "file": s.file,
                })
            });
            json!({ "subagents": items.collect::<Vec<_>>() })
        }
        "commands.list" => {
            let items = state.commands.list().into_iter().map(|c| {
                json!({
                    "name": c.name,
                    "description": c.description,
                    "source": c.source.label(),
                })
            });
            json!({ "commands": items.collect::<Vec<_>>() })
        }
        "commands.expand" => {
            let input = text(params, "input");
            let expanded =
                state
                    .commands
                    .expand_slash_input_with_parts(input, &state.skills, Some(root))?;
            let Some((name, prompt, images)) = expanded else {
                let message = format!("no command or skill matched '{input}'");
                return Err(RpcError::new(NOT_FOUND, message));
            };
            let mut result = json!({ "name": name, "prompt": prompt });
            // Only prompts of MCP servers can have images.
            if !images.is_empty() {
                result["images"] = json!(images);
            }
            result
        }
        "memory.save" => {
            let tags = params.get("tags").and_then(Value::as_array);
            let tags = tags.into_iter().flatten();
            let tags = tags.filter_map(|tag| tag.as_str().map(ToString::to_string));
            json!(state.memory.save(
                text(params, "content"),
                optional_text(params, "key").map(ToString::to_string),
                tags.collect(),
                memory_scope(params).unwrap_or(MemoryScope::Workspace),
                number(params, "importance", 3) as u8,
            )?)
        }
        "memory.search" => {
            let limit = number(params, "limit", 10) as usize;
            let (query, scope) = (text(params, "query"), memory_scope(params));
            let hits = state.memory.search(query, scope, &[], limit).into_iter();
            let hits = hits.map(|(entry, score)| json!({ "entry": entry, "score": score }));
            json!({ "hits": hits.collect::<Vec<_>>() })
        }
        "memory.list" => json!({ "entries": state.memory.list(memory_scope(params)) }),
        "memory.delete" => {
            let which = text(params, "id_or_key");
            json!({ "deleted": state.memory.delete(which, memory_scope(params))? })
        }
        "worktree.list" => json!({ "worktrees": WorktreeManager::list(root)? }),
        "worktree.create" => json!(WorktreeManager::create(
            root,
            optional_text(params, "label"),
            optional_text(params, "base"),
        )?),
        "worktree.diff" => json!({ "diff": WorktreeManager::diff(root, text(params, "id"))? }),
        "worktree.merge" => json!(WorktreeManager::merge_into_workspace(
            root,
            text(params, "id"),
            flag(params, "cleanup", true),
        )?),
        "worktree.remove" => {
            let id = text(params, "id");
            WorktreeManager::remove(root, id, flag(params, "force", true))?;
            json!({ "removed": id })
        }
        "models.list" => {
            let provider = optional_text(params, "provider").and_then(ProviderKind::from_prefix);
            let items = builtin_model_catalog().into_iter();
            let items = items.filter(|e| provider.is_none_or(|p| e.provider == p));
            let rules = crate::managed::rules();
            let items = items.filter(|e| rules.check_name(&ModelSpec::parse(e.spec)).is_ok());
            let items = items.map(|e| {
                json!({
                    "spec": e.spec,
                    "provider": e.provider.as_str(),
                    "family": e.family,
                    "context_window": e.context_window,
                    "notes": e.notes,
                })
            });
            json!({ "models": items.collect::<Vec<_>>() })
        }
        SUGGEST => {
            let cursor = serde_json::from_value(params.clone())
                .map_err(|e| RpcError::new(BAD_PARAMS, e.to_string()))?;
            suggest(state, &cursor)?
        }
        "session.diff" => json!({ "diffs": state.checkpoints.diff_current_vs_last_turn() }),
        "usage.report" => {
            let days = params.get("days").map_or(Some(30), Value::as_u64);
            let days = days.and_then(|days| u32::try_from(days).ok());
            let days = days.filter(|days| (1..=crate::usage::MOST_DAYS).contains(days));
            let days = days.ok_or_else(|| {
                let why = format!("days has to be from 1 to {}", crate::usage::MOST_DAYS);
                RpcError::new(BAD_PARAMS, why)
            })?;
            let dir = crate::usage::default_dir().context("there is no folder for local data")?;
            let project = (params["here"] == true).then_some(root.as_path());
            json!(crate::usage::report(&dir, days, project)?)
        }
        "session.list" => {
            let root = &state.policy.workspace_root;
            let words = text(params, "query");
            let found = match words.trim().is_empty() {
                true => {
                    let all = crate::session::Session::overview(root)?.into_iter();
                    all.map(|session| (session, None)).collect::<Vec<_>>()
                }
                false => {
                    let found = crate::session::Session::search(root, words)?.into_iter();
                    found.map(|f| (f.session, Some(f.excerpt))).collect()
                }
            };
            let sessions = found.into_iter().map(|(session, excerpt)| {
                let time = session.modified.duration_since(std::time::UNIX_EPOCH);
                json!({
                    "session_id": session.id,
                    "title": session.title,
                    "model": session.model,
                    "turns_completed": session.turns,
                    "modified": crate::acp::iso_time(time.unwrap_or_default().as_secs()),
                    "is_copy": session.is_copy,
                    "excerpt": excerpt,
                })
            });
            json!({ "sessions": sessions.collect::<Vec<_>>() })
        }
        "intel.repo_map" => {
            let max_tokens = number(params, "max_tokens", 1024) as usize;
            let map = build_repo_map(root, optional_text(params, "query"), max_tokens);
            json!({ "repo_map": map })
        }
        "intel.diagnostics" => {
            let command = optional_text(params, "command");
            json!(run_workspace_diagnostics(&state.policy, command)?)
        }
        "bench.run" => {
            let iterations = number(params, "iterations", 20) as usize;
            json!(crate::bench::run_benchmark_suite(iterations, 350, 85))
        }
        other => return Err(RpcError::unknown(other)),
    })
}

/// What to send to the model for the `prompt` of a request: a `/command` stands for its text.
fn prompt_of(
    harness: &AgentHarness,
    params: &Value,
) -> std::result::Result<(String, Vec<ContentPart>), RpcError> {
    let raw = text(params, "prompt");
    if flag(params, "expand_commands", true) && raw.trim().starts_with('/') {
        let root = Some(harness.policy.canonical_root.as_path());
        let expanded =
            harness
                .commands
                .expand_slash_input_with_parts(raw, &harness.skills, root)?;
        if let Some((_, prompt, images)) = expanded {
            return Ok((prompt, images));
        }
    }
    Ok((raw.to_string(), Vec::new()))
}

/// The schema that the answer has to fit, if there is one.
fn answer_schema(params: &Value) -> Option<&Value> {
    params.get("schema").filter(|schema| !schema.is_null())
}

fn check_answer_schema(params: &Value) -> std::result::Result<(), RpcError> {
    if let Some(schema) = answer_schema(params) {
        let checked = crate::tools::answer_tool::AnswerTool::new(schema);
        checked.map_err(|e| RpcError::new(BAD_PARAMS, e.to_string()))?;
    }
    Ok(())
}

/// Runs a turn, whose answer has to fit the `schema` in these parameters if there is one.
fn run(
    harness: &mut AgentHarness,
    prompt: &str,
    images: Vec<ContentPart>,
    params: &Value,
    sink: &dyn EventSink,
) -> Result<String> {
    match answer_schema(params) {
        Some(schema) => harness.run_for_json(prompt, images, schema, sink),
        None => harness.run_prompt(prompt, images, sink),
    }
}

/// The result of a turn.
fn turn_result(harness: &AgentHarness, reply: String) -> Value {
    json!({
        "answer": harness.answer,
        "reply": reply,
        "stopped": harness.was_stopped,
        "outcome": harness.outcome,
        "usage": harness.session.total_usage,
        "estimated_cost_usd": harness.session.total_cost_usd,
        "turns_completed": harness.session.turns_completed,
        "session_id": harness.session.id,
    })
}

/// Answers the requests that change the session. They run one after another.
fn answer_session_rpc(
    harness: &mut AgentHarness,
    method: &str,
    params: Value,
    sink: &dyn EventSink,
    in_flight: &AtomicBool,
) -> RpcResult {
    Ok(match method {
        "session.prompt" => {
            let (prompt, images) = prompt_of(harness, &params)?;
            check_answer_schema(&params)?;
            let ran = {
                let _guard = InFlightGuard::new(in_flight);
                run(harness, &prompt, images, &params, sink)
            };
            let unsent = harness.control.take_unsent();
            match ran {
                Ok(reply) => {
                    let mut result = turn_result(harness, reply);
                    result["unsent"] = json!(unsent);
                    result
                }
                Err(e) => {
                    let mut error = RpcError::from(e);
                    error.data = Some(json!({ "unsent": unsent }));
                    return Err(error);
                }
            }
        }
        "session.switch_model" => {
            let given = |name: &str| optional_text(&params, name).map(ToString::to_string);
            let (spec, base_url, api_key) =
                (text(&params, "model"), given("base_url"), given("api_key"));
            let (resolved, mut opts) = match &harness.harness_config {
                Some(config) => config.resolve_model_and_options(spec, base_url, api_key, None),
                None => {
                    let opts = ClientOptions {
                        base_url,
                        api_key,
                        ..Default::default()
                    };
                    (spec.to_string(), opts)
                }
            };
            harness.client.share_connection(&resolved, &mut opts);
            let caps = harness.switch_model(&resolved, opts)?;
            json!({
                "model": harness.client.spec.canonical_id(),
                "context_window": caps.context_window,
                "base_url": harness.client.base_url_override,
            })
        }
        "session.set_max_cost" => {
            let limit = &params["max_cost_usd"];
            let usd = limit.as_f64().filter(|usd| *usd > 0.0);
            if usd.is_none() && params.get("max_cost_usd") != Some(&Value::Null) {
                let why = format!("max_cost_usd has to be more than 0, or null: {limit}");
                return Err(RpcError::new(BAD_PARAMS, why));
            }
            let usd = crate::managed::rules().cost(usd);
            harness.config.max_cost_usd = usd;
            // They can be asked for without another request in between.
            harness.suggestions();
            json!({ "max_cost_usd": usd })
        }
        "session.set_thinking" => {
            let level = &params["level"];
            let chosen = match level.as_str() {
                Some(name) => Some(name.parse().map_err(|why| {
                    RpcError::new(BAD_PARAMS, format!("no thinking level `{name}`: {why}"))
                })?),
                None if params.get("level") == Some(&Value::Null) => None,
                None => {
                    let why = "level has to be low, medium, high, xhigh or max, or null";
                    return Err(RpcError::new(BAD_PARAMS, why.to_string()));
                }
            };
            harness.set_thinking_level(chosen);
            json!({
                "level": harness.thinking_level().and_then(|(_, got)| got),
                "levels": harness.client.thinking_levels(),
            })
        }
        // There are no execution modes any more. Older clients may still set one.
        "session.set_execution_mode" => json!({}),
        "session.undo" => {
            let undone = harness.undo()?;
            json!({
                "restored": undone.restored,
                "changed_during_commands": undone.during_commands,
                "copies": undone.copies,
            })
        }
        "session.redo" => json!({ "restored": harness.redo()? }),
        "session.messages" => {
            let earlier = harness.session.earlier_messages().into_iter().enumerate();
            let messages = earlier.map(|(i, message)| {
                json!({ "number": i + 1, "text": message.text, "images": message.images })
            });
            json!({ "messages": messages.collect::<Vec<_>>() })
        }
        "session.rewind" => {
            let Some(number) = params["number"].as_u64().filter(|n| *n > 0) else {
                let why = "number has to be that of a message, where 1 is the last one";
                return Err(RpcError::new(BAD_PARAMS, why));
            };
            let rewound = harness.rewind(number as usize, flag(&params, "keep_files", false))?;
            json!({
                "text": rewound.text,
                "images": rewound.images,
                "restored": rewound.restored,
                "notes": rewound.notes,
                "copy": rewound.copy,
            })
        }
        "session.fork" => json!({ "copy": harness.fork()? }),
        "session.compact" => {
            let _guard = InFlightGuard::new(in_flight);
            let (before, after) = harness.compact(optional_text(&params, "focus"))?;
            json!({ "before": before, "after": after })
        }
        "session.context" => json!({
            "tokens": harness.context_tokens(),
            "window": harness.client.capabilities.context_window,
            "compact_at": harness.compact_at(),
            "parts": harness.context_parts(),
        }),
        "session.save" => {
            if let Some(name) = optional_text(&params, "name") {
                harness.session.rename(name)?;
            }
            harness.save_session()?;
            json!({ "session_id": harness.session.id, "name": harness.session.name })
        }
        "session.resume" => {
            let title = harness.change_session(text(&params, "session"))?;
            json!({ "session_id": harness.session.id, "title": title })
        }
        "session.export" => json!({ "markdown": harness.session.to_markdown() }),
        "codemode.exec" => {
            let _guard = InFlightGuard::new(in_flight);
            let out = harness.execute_code(params);
            json!({ "content": out.content, "is_error": out.is_error })
        }
        other => return Err(RpcError::unknown(other)),
    })
}

/// Adds a tool that runs in the program that started Kestrel.
fn register_host_tool(
    harness: &mut AgentHarness,
    params: &Value,
    bridge: &Arc<RpcCallbackBridge>,
) -> RpcResult {
    let name = text(params, "name").trim().to_string();
    if name.is_empty() {
        return Err(RpcError::new(BAD_PARAMS, "missing required param: name"));
    }
    let parameters = params.get("parameters").cloned();
    // A read-only tool skips approval, so the host has to say so explicitly.
    let read_only = flag(params, "read_only", false);
    harness.add_extra_tool(Arc::new(RpcCallbackTool {
        def: ToolDefinition {
            name: name.clone(),
            description: text(params, "description").to_string(),
            parameters: parameters.unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
        },
        read_only,
        bridge: bridge.clone(),
    }));
    Ok(json!({ "registered": name, "read_only": read_only }))
}

/// Why a request that changes the session is not answered while a turn runs.
fn refused_now(method: &str) -> RpcError {
    let hint = match method {
        "session.prompt" | "session.switch_model" => " (pass \"queue\": true to run it afterwards)",
        "session.undo"
        | "session.redo"
        | "session.set_max_cost"
        | "session.set_thinking"
        | "session.messages"
        | "session.rewind"
        | "session.fork"
        | "session.compact"
        | "session.context"
        | "session.save"
        | "session.resume"
        | "session.export"
        | "tools.register"
        | "codemode.exec" => "",
        _ => return RpcError::unknown(method),
    };
    let message = format!(
        "cannot invoke '{method}' re-entrantly while a prompt or code execution is in flight{hint}"
    );
    RpcError::new(BUSY, message)
}

/// Runs the bidirectional JSON-RPC 2.0 control plane over stdio (used by Node/TS & Python SDKs).
pub fn serve_jsonrpc_stdio(harness: &mut AgentHarness) -> Result<()> {
    let stdout = Arc::new(Mutex::new(io::stdout()));
    let use_cl_flag = Arc::new(AtomicBool::new(false));
    let in_flight = Arc::new(AtomicBool::new(false));
    let shared_state = Arc::new(RwLock::new(SharedRpcState::from_harness(harness)));
    let waiters: Waiters = Arc::new(Mutex::new(Some(HashMap::new())));
    let bridge = Arc::new(RpcCallbackBridge {
        out: stdout.clone(),
        use_content_length: use_cl_flag.clone(),
        waiters: waiters.clone(),
        next_id: AtomicU64::new(1),
    });

    // With the number of stops at the time the request was read.
    let (req_tx, req_rx) = mpsc::channel::<(Value, bool, usize)>();
    let queue = Arc::new(RpcQueue::default());
    let queue_reader = queue.clone();
    let control = harness.control.clone();
    let waiters_reader = waiters.clone();
    let in_flight_reader = in_flight.clone();
    let shared_reader = shared_state.clone();
    let stdout_reader = stdout.clone();
    let (out, use_cl) = (stdout.clone(), use_cl_flag.clone());
    harness.tasks.on_end(move |task| {
        let note = json!({ "jsonrpc": "2.0", "method": "task.ended", "params": task });
        let mut out = out.lock().unwrap();
        let _ = write_jsonrpc_message(&mut *out, &note, use_cl.load(Ordering::Relaxed));
    });
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut reader = BufReader::new(stdin.lock());
        loop {
            let (msg, use_cl) = match read_jsonrpc_message(&mut reader) {
                Ok(message) => message,
                Err(e) if e.is::<NotJson>() => {
                    let mut out = stdout_reader.lock().unwrap();
                    let _ = write_jsonrpc_message(&mut *out, &not_json(), false);
                    continue;
                }
                Err(_) => break,
            };
            if let Some(method) = msg.get("method").and_then(|m| m.as_str()) {
                let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
                let may_wait = params["queue"] == true
                    && matches!(method, "session.prompt" | "session.switch_model");
                if matches!(method, "session.stop" | "session.steer") {
                    let Some(req_id) = msg.get("id").cloned() else {
                        continue;
                    };
                    let (control, queue) = (control.clone(), queue_reader.clone());
                    let (out, method) = (stdout_reader.clone(), method.to_string());
                    std::thread::spawn(move || {
                        let result = control_turn(&control, &queue, &method, &params);
                        let resp = answer(&req_id, result);
                        let mut g = out.lock().unwrap();
                        let _ = write_jsonrpc_message(&mut *g, &resp, use_cl);
                    });
                } else if (in_flight_reader.load(Ordering::Acquire) && !may_wait)
                    || method == SUGGEST
                {
                    // While `session.prompt` or `codemode.exec` is active (potentially waiting on
                    // a host `tool.invoke` callback), service nested client RPCs on a helper
                    // thread so the stdin reader never blocks and callbacks never deadlock.
                    if let Some(req_id) = msg.get("id").cloned() {
                        let method = method.to_string();
                        let snap = shared_reader.read().unwrap().clone();
                        let out = stdout_reader.clone();
                        std::thread::spawn(move || {
                            let result = dispatch_shared_rpc(&snap, &method, &params);
                            let result = result.unwrap_or_else(|| Err(refused_now(&method)));
                            let resp = answer(&req_id, result);
                            let mut g = out.lock().unwrap();
                            let _ = write_jsonrpc_message(&mut *g, &resp, use_cl);
                        });
                    }
                } else {
                    if msg.get("id").is_none() {
                        continue;
                    }
                    queue_reader.open.fetch_add(1, Ordering::AcqRel);
                    let stops = queue_reader.stops.load(Ordering::Acquire);
                    if req_tx.send((msg, use_cl, stops)).is_err() {
                        break;
                    }
                }
            } else if let Some(id_val) = msg.get("id") {
                let id_key = match id_val {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                let mut waiters = waiters_reader.lock().unwrap();
                if let Some(tx) = waiters.as_mut().and_then(|w| w.remove(&id_key)) {
                    let _ = tx.send(msg);
                }
            }
        }
        // Nobody can answer any more, so whoever waits for that goes on.
        waiters_reader.lock().unwrap().take();
        drop(req_tx);
        // Requests that were piped in are still answered, unless nobody reads the answers.
        loop {
            if reader_is_gone(&mut stdout_reader.lock().unwrap()) {
                queue_reader.stops.fetch_add(1, Ordering::AcqRel);
                control.stop();
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });

    /// Counts a request as answered, however that came about.
    struct Answered<'a>(&'a RpcQueue);
    impl Drop for Answered<'_> {
        fn drop(&mut self) {
            self.0.open.fetch_sub(1, Ordering::AcqRel);
        }
    }

    let approval = harness.policy.approval.clone();
    while let Ok((msg, use_cl, stops)) = req_rx.recv() {
        let _answered = Answered(&queue);
        use_cl_flag.store(use_cl, Ordering::Relaxed);
        let Some(req_id) = msg.get("id").cloned() else {
            continue;
        };
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        *shared_state.write().unwrap() = SharedRpcState::from_harness(harness);

        let snap = shared_state.read().unwrap().clone();
        let was_stopped = || stops != queue.stops.load(Ordering::Acquire);
        let result = if let Some(shared) = dispatch_shared_rpc(&snap, method, &params) {
            shared
        } else if method == "session.prompt" && params["queue"] == true && was_stopped() {
            let why = "not run: the turn it was waiting for was stopped";
            Err(RpcError::new(NOT_RUN, why))
        } else if method == "tools.register" {
            register_host_tool(harness, &params, &bridge)
        } else {
            let sink = StdioJsonRpcSink {
                out: stdout.clone(),
                use_content_length: use_cl,
            };
            harness.policy.approval = match flag(&params, "questions", false) {
                true => {
                    let bridge = bridge.clone();
                    let answer = move |question: &Question| bridge.ask(question);
                    Arc::new(AnswerHandler::new(approval.clone(), answer))
                }
                false => approval.clone(),
            };
            answer_session_rpc(harness, method, params, &sink, &in_flight)
        };
        let resp = answer(&req_id, result);

        let mut g = stdout.lock().unwrap();
        write_jsonrpc_message(&mut *g, &resp, use_cl)?;
    }

    Ok(())
}

/// Dispatches a single JSON-RPC 2.0 request line in-process (for Headless SDK / embedding).
pub fn handle_jsonrpc_line(harness: &mut AgentHarness, line: &str) -> Option<String> {
    let msg: Value = serde_json::from_str(line.trim()).ok()?;
    let req_id = msg.get("id").cloned()?;
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    let state = SharedRpcState::from_harness(harness);
    let result = dispatch_shared_rpc(&state, method, &params).unwrap_or_else(|| {
        let sink = CollectingEventSink::default();
        answer_session_rpc(harness, method, params, &sink, &AtomicBool::new(false))
    });
    serde_json::to_string(&answer(&req_id, result)).ok()
}

/// Pure HTTP daemon request router (testable in-memory without binding sockets).
pub fn handle_http_daemon_request(
    harness: &mut AgentHarness,
    method: &str,
    path: &str,
    accept_sse: bool,
    body: &[u8],
) -> (u16, &'static str, String) {
    let (clean_path, query) = path.split_once('?').unwrap_or((path, ""));
    let args = || serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
    // The requests that all servers share.
    let shared = match (method, clean_path) {
        ("GET", "/v1/skills") => Some(("skills.list", json!({}))),
        ("GET", "/v1/plugins") => Some(("plugins.list", json!({}))),
        ("GET", "/v1/subagents") => Some(("subagents.list", json!({}))),
        ("GET", "/v1/commands") => Some(("commands.list", json!({}))),
        ("POST", "/v1/commands/expand") => Some(("commands.expand", args())),
        ("GET", "/v1/memory") => Some(("memory.list", json!({}))),
        ("POST", "/v1/memory") => Some(("memory.save", args())),
        ("GET", "/v1/usage") => {
            let days = query.split('&').find_map(|kv| kv.strip_prefix("days="));
            let days = days.map_or(json!(30), |days| json!(days.parse::<u64>().ok()));
            let here = query.split('&').any(|kv| is_on(kv, "here"));
            Some(("usage.report", json!({ "days": days, "here": here })))
        }
        ("POST", "/v1/suggest") => Some((SUGGEST, args())),
        ("GET", "/v1/worktrees") => Some(("worktree.list", json!({}))),
        ("POST", "/v1/repo-map") => Some(("intel.repo_map", args())),
        ("GET", "/v1/models") if !query.split('&').any(|kv| is_on(kv, "live")) => {
            Some(("models.list", json!({})))
        }
        _ => None,
    };
    if let Some((method, params)) = shared {
        let state = SharedRpcState::from_harness(harness);
        return match answer_shared_rpc(&state, method, &params) {
            Ok(result) => (200, "application/json", result.to_string()),
            Err(e) if e.code == NOT_FOUND => http_error(404, &e.message),
            Err(e) if method == "worktree.list" => http_error(500, &e.message),
            Err(e) => http_error(400, &e.message),
        };
    }
    let (status, result) = match (method, clean_path) {
        ("POST", "/v1/completions") => {
            match suggest_as_openai(&SharedRpcState::from_harness(harness), &args()) {
                Ok(result) => (200, result),
                Err(e) => return http_error(400, &e.message),
            }
        }
        ("GET", "/health") => {
            let model = harness.client.spec.canonical_id();
            let session = &harness.session.id;
            (
                200,
                json!({ "status": "ok", "model": model, "session_id": session }),
            )
        }
        ("GET", "/v1/models") => {
            let show_all = query.split('&').any(|kv| is_on(kv, "all"));
            let provider = query.split('&').find_map(|kv| kv.strip_prefix("provider="));
            let models = live_providers(provider.filter(|p| !p.is_empty())).into_iter();
            let models =
                models.filter_map(|p| list_provider_models(p, &ClientOptions::default()).ok());
            let models = models.flatten().filter(|m| show_all || m.coding_suitable);
            let models: Vec<_> = models.collect();
            (200, json!({ "live": true, "models": models }))
        }
        ("POST", "/v1/codemode") => {
            let out = harness.execute_code(args());
            let status = if out.is_error { 400 } else { 200 };
            (
                status,
                json!({ "is_error": out.is_error, "content": out.content }),
            )
        }
        ("POST", "/v1/prompt") => {
            let (prompt, images) = match prompt_of(harness, &args()) {
                Ok(prompt) => prompt,
                Err(e) => return http_error(400, &e.message),
            };
            if let Err(e) = check_answer_schema(&args()) {
                return http_error(400, &e.message);
            }
            let sink = CollectingEventSink::default();
            let result = match run(harness, &prompt, images, &args(), &sink) {
                Ok(reply) => turn_result(harness, reply),
                Err(e) => return http_error(500, &format!("{e:#}")),
            };
            if accept_sse {
                let events = sink.events.lock().unwrap();
                let events = events.iter().filter_map(|e| serde_json::to_string(e).ok());
                let mut sse: String = events.map(|line| format!("data: {line}\n\n")).collect();
                sse.push_str(&format!("event: done\ndata: {result}\n\n"));
                return (200, "text/event-stream", sse);
            }
            (200, result)
        }
        _ => return http_error(404, &format!("not found: {method} {clean_path}")),
    };
    (status, "application/json", result.to_string())
}

/// Whether `name=true` or `name=1` is what this part of an address says.
fn is_on(part: &str, name: &str) -> bool {
    matches!(part.split_once('='), Some((n, "true" | "1")) if n == name)
}

fn http_error(status: u16, message: &str) -> (u16, &'static str, String) {
    let body = json!({ "error": message }).to_string();
    (status, "application/json", body)
}

/// Largest accepted HTTP request body.
const MAX_HTTP_BODY: usize = 32 * 1024 * 1024;
/// Largest accepted request line plus headers.
const MAX_HTTP_HEAD: u64 = 64 * 1024;

/// Security-relevant request headers.
#[derive(Debug, Default, Clone)]
pub struct HttpRequestHead {
    pub method: String,
    pub path: String,
    pub host: Option<String>,
    pub origin: Option<String>,
    pub authorization: Option<String>,
    pub content_length: usize,
    pub accept_sse: bool,
}

/// Decides whether an HTTP request may reach the harness, which can run shell commands.
///
/// A bearer token is always required. `Origin` and `Host` are also checked so a web page cannot
/// use the daemon through the user's browser (CSRF / DNS rebinding) even if the token leaks.
pub fn authorize_http_request(
    head: &HttpRequestHead,
    token: &str,
    bound_to_loopback: bool,
) -> std::result::Result<(), (u16, &'static str)> {
    if head.origin.as_deref().is_some_and(|o| {
        let authority = o.split_once("://").map_or(o, |(_, rest)| rest);
        !is_loopback_authority(authority)
    }) {
        return Err((403, "cross-origin requests are not allowed"));
    }
    if bound_to_loopback && !head.host.as_deref().is_some_and(is_loopback_authority) {
        return Err((403, "unexpected Host header"));
    }
    if head.method == "GET" && head.path == "/health" {
        return Ok(());
    }
    let supplied = head
        .authorization
        .as_deref()
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, t)| t.trim())
        .unwrap_or("");
    if token.is_empty() || !constant_time_eq(supplied.as_bytes(), token.as_bytes()) {
        return Err((401, "missing or invalid bearer token"));
    }
    Ok(())
}

pub(crate) fn is_loopback_authority(authority: &str) -> bool {
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Generates an unguessable token from OS randomness.
fn generate_http_token() -> Result<String> {
    let mut seed = [0u8; 32];
    crate::mcp::oauth::fill_random_bytes(&mut seed)?;
    Ok(crate::plugins::sha256_hex(&seed))
}

fn read_http_head<R: BufRead>(
    reader: &mut R,
) -> std::result::Result<Option<HttpRequestHead>, (u16, &'static str)> {
    let mut limited = reader.take(MAX_HTTP_HEAD);
    let mut line = String::new();
    if limited.read_line(&mut line).unwrap_or(0) == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let mut head = HttpRequestHead {
        method: parts.next().unwrap_or("").to_string(),
        path: parts.next().unwrap_or("/").to_string(),
        ..Default::default()
    };
    loop {
        line.clear();
        if limited.read_line(&mut line).unwrap_or(0) == 0 {
            return Err((400, "incomplete or oversized request headers"));
        }
        if line == "\r\n" || line == "\n" {
            return Ok(Some(head));
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "content-length" => {
                head.content_length = value.parse().map_err(|_| (400, "bad Content-Length"))?;
            }
            "transfer-encoding" => return Err((411, "Content-Length is required")),
            "accept" => {
                head.accept_sse = value.to_ascii_lowercase().contains("text/event-stream");
            }
            "host" => head.host = Some(value.to_string()),
            "origin" => head.origin = Some(value.to_string()),
            "authorization" => head.authorization = Some(value.to_string()),
            _ => {}
        }
    }
}

/// Runs a local HTTP/1.1 + SSE daemon bound to `addr`.
///
/// Requests need `Authorization: Bearer <token>`, taken from `KESTREL_HTTP_TOKEN` or generated and
/// printed at startup.
pub fn serve_http(addr: &str, harness: &mut AgentHarness) -> Result<()> {
    let listener =
        TcpListener::bind(addr).with_context(|| format!("failed binding HTTP daemon on {addr}"))?;
    let local = listener.local_addr()?;
    let loopback = local.ip().is_loopback();
    let configured = std::env::var("KESTREL_HTTP_TOKEN")
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    eprintln!("kestrel HTTP daemon listening on http://{local}");
    let token = match configured {
        Some(t) => {
            eprintln!("Authorization: Bearer <KESTREL_HTTP_TOKEN>");
            t
        }
        None => {
            let t = generate_http_token()?;
            eprintln!("Authorization: Bearer {t}");
            t
        }
    };
    if !loopback {
        eprintln!("warning: listening beyond this machine over unencrypted HTTP; anyone with the token can run commands here");
    }

    for stream in listener.incoming().flatten() {
        // One misbehaving client must not take the daemon down.
        if let Err(e) = serve_http_connection(stream, harness, &token, loopback) {
            eprintln!("kestrel HTTP: {e:#}");
        }
    }
    Ok(())
}

fn serve_http_connection(
    mut stream: std::net::TcpStream,
    harness: &mut AgentHarness,
    token: &str,
    loopback: bool,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);

    let head = match read_http_head(&mut reader) {
        Ok(Some(h)) => h,
        Ok(None) => return Ok(()),
        Err((status, msg)) => return reject_http(stream, reader, status, msg),
    };
    if let Err((status, msg)) = authorize_http_request(&head, token, loopback) {
        return reject_http(stream, reader, status, msg);
    }
    if head.content_length > MAX_HTTP_BODY {
        return reject_http(stream, reader, 413, "request body too large");
    }
    let mut body = vec![0u8; head.content_length];
    if reader.read_exact(&mut body).is_err() {
        return write_http_error(&mut stream, 400, "request body shorter than Content-Length");
    }

    let (status, content_type, resp) =
        handle_http_daemon_request(harness, &head.method, &head.path, head.accept_sse, &body);
    write_http_response(&mut stream, status, content_type, &resp)
}

/// Answers without having read the whole request. Closing a socket that still holds unread data
/// resets the connection, and the client may never see the answer, so discard some of it first.
fn reject_http(
    mut stream: std::net::TcpStream,
    mut reader: BufReader<std::net::TcpStream>,
    status: u16,
    msg: &str,
) -> Result<()> {
    write_http_error(&mut stream, status, msg)?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    // Bounded, because the daemon serves one connection at a time.
    stream.set_read_timeout(Some(Duration::from_millis(250)))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let mut buf = [0u8; 16 * 1024];
    while std::time::Instant::now() < deadline {
        if !matches!(reader.read(&mut buf), Ok(n) if n > 0) {
            break;
        }
    }
    Ok(())
}

fn write_http_error(stream: &mut std::net::TcpStream, status: u16, msg: &str) -> Result<()> {
    write_http_response(
        stream,
        status,
        "application/json",
        &json!({ "error": msg }).to_string(),
    )
}

fn write_http_response(
    stream: &mut std::net::TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        411 => "Length Required",
        413 => "Payload Too Large",
        _ => "Internal Server Error",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()?;
    Ok(())
}
