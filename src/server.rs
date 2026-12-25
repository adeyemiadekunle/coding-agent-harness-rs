use crate::agent::{AgentHarness, CollectingEventSink, EventSink, HarnessEvent};
use crate::checkpoint::CheckpointManager;
use crate::commands::CommandRegistry;
use crate::intel::diagnostics::run_workspace_diagnostics;
use crate::intel::repo_map::build_repo_map;
use crate::llm::capabilities::{builtin_model_catalog, ModelSpec, ProviderKind};
use crate::llm::types::ToolDefinition;
use crate::llm::{has_provider_credentials, list_provider_models, ClientOptions};
use crate::mcp::{read_jsonrpc_message, write_jsonrpc_message};
use crate::memory::{MemoryScope, MemoryStore};
use crate::plugins::PluginManager;
use crate::policy::{ActionKind, WorkspacePolicy};
use crate::skills::SkillManager;
use crate::tools::{Tool, ToolContext, ToolOutput};
use crate::turn::TurnControl;
use crate::worktree::WorktreeManager;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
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
    waiters: Arc<Mutex<HashMap<String, mpsc::Sender<Value>>>>,
    next_id: AtomicU64,
}

impl RpcCallbackBridge {
    fn invoke(&self, name: &str, args: Value) -> ToolOutput {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req_id = format!("cb-{seq}");
        let (tx, rx) = mpsc::channel();
        self.waiters.lock().unwrap().insert(req_id.clone(), tx);

        let req = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "tool.invoke",
            "params": {
                "name": name,
                "arguments": args,
            }
        });
        {
            let mut g = self.out.lock().unwrap();
            let use_cl = self.use_content_length.load(Ordering::Relaxed);
            if let Err(e) = write_jsonrpc_message(&mut *g, &req, use_cl) {
                self.waiters.lock().unwrap().remove(&req_id);
                return ToolOutput::err(format!("failed sending tool.invoke RPC: {e}"));
            }
        }

        match crate::turn::receive(&rx, Some(Duration::from_secs(60))) {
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
            None => {
                self.waiters.lock().unwrap().remove(&req_id);
                ToolOutput::err(format!(
                    "host callback for tool '{name}' timed out or disconnected"
                ))
            }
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

/// Runs the MCP 2024-11-05 tool server over stdio (supporting both NDJSON and Content-Length framing).
pub fn serve_mcp_stdio(harness: &mut AgentHarness) -> Result<()> {
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut stdout = io::stdout();

    loop {
        let (msg, use_cl) = match read_jsonrpc_message(&mut reader) {
            Ok(v) => v,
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

        let resp = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "kestrel",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
            "ping" => json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }),
            "tools/list" => {
                let mut tools_list: Vec<Value> = harness
                    .tools
                    .definitions()
                    .into_iter()
                    .map(|d| {
                        json!({
                            "name": d.name,
                            "description": d.description,
                            "inputSchema": d.parameters,
                        })
                    })
                    .collect();
                for extra in ["repo_map", "diagnostics"] {
                    if !tools_list
                        .iter()
                        .any(|t| t.get("name").and_then(|n| n.as_str()) == Some(extra))
                    {
                        if let Some(tool) = harness.catalog.get(extra) {
                            let d = tool.definition();
                            tools_list.push(json!({
                                "name": d.name,
                                "description": d.description,
                                "inputSchema": d.parameters,
                            }));
                        }
                    }
                }
                tools_list.push(json!({
                    "name": "agent_prompt",
                    "description": "Run a full multi-step coding agent prompt in the workspace.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "prompt": { "type": "string" }
                        },
                        "required": ["prompt"]
                    }
                }));
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": { "tools": tools_list }
                })
            }
            "tools/call" => {
                let name = params.get("name").and_then(|s| s.as_str()).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let (text, is_err) = if name == "agent_prompt" {
                    let p = args.get("prompt").and_then(|s| s.as_str()).unwrap_or("");
                    let sink = CollectingEventSink::default();
                    match harness.run_prompt(p, Vec::new(), &sink) {
                        Ok(reply) => (reply, false),
                        Err(e) => (format!("{e:#}"), true),
                    }
                } else {
                    let out = harness.execute_tool(name, args);
                    (out.content, out.is_error)
                };
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "content": [{ "type": "text", "text": text }],
                        "isError": is_err
                    }
                })
            }
            other => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32601, "message": format!("method not found: {other}") }
            }),
        };

        write_jsonrpc_message(&mut stdout, &resp, use_cl)?;
    }

    Ok(())
}

#[derive(Clone)]
struct SharedRpcState {
    session_id: String,
    model: String,
    permission_mode: String,
    workspace_root: PathBuf,
    canonical_root: PathBuf,
    policy: WorkspacePolicy,
    skills: Arc<SkillManager>,
    plugins: Arc<PluginManager>,
    commands: Arc<CommandRegistry>,
    memory: Arc<MemoryStore>,
    checkpoints: Arc<CheckpointManager>,
}

impl SharedRpcState {
    fn from_harness(harness: &AgentHarness) -> Self {
        Self {
            session_id: harness.session.id.clone(),
            model: harness.client.spec.canonical_id(),
            permission_mode: harness.policy.mode.as_str().to_string(),
            workspace_root: harness.policy.workspace_root.clone(),
            canonical_root: harness.policy.canonical_root.clone(),
            policy: harness.policy.clone(),
            skills: harness.skills.clone(),
            plugins: harness.plugins.clone(),
            commands: harness.commands.clone(),
            memory: harness.memory.clone(),
            checkpoints: harness.checkpoints.clone(),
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
fn control_turn(control: &TurnControl, queue: &RpcQueue, method: &str, params: &Value) -> Value {
    // The prompt may have been read just now and not have started yet.
    while !control.is_running() && queue.open.load(Ordering::Acquire) > 0 {
        std::thread::sleep(Duration::from_millis(2));
    }
    if method == "session.stop" {
        queue.stops.fetch_add(1, Ordering::AcqRel);
        return json!({ "result": { "stopped": control.stop() } });
    }
    match params
        .get("message")
        .and_then(|m| m.as_str())
        .map(str::trim)
    {
        Some(text) if !text.is_empty() => {
            json!({ "result": { "accepted": control.steer(text) } })
        }
        _ => {
            json!({ "error": { "code": -32602, "message": "missing required param: message" } })
        }
    }
}

/// Dispatches thread-safe RPC methods that can execute both on the main loop and re-entrantly
/// while `session.prompt` or `codemode.exec` is awaiting a host `tool.invoke` callback.
/// The answer to `commands.expand`. Only prompts of MCP servers can have images.
fn expanded_command(
    (name, prompt, images): (String, String, Vec<crate::llm::types::ContentPart>),
) -> Value {
    let mut answer = json!({ "name": name, "prompt": prompt });
    if !images.is_empty() {
        answer["images"] = json!(images);
    }
    answer
}

fn dispatch_shared_rpc(
    state: &SharedRpcState,
    req_id: &Value,
    method: &str,
    params: &Value,
) -> Option<Value> {
    if matches!(
        method,
        "worktree.create" | "worktree.merge" | "worktree.remove"
    ) {
        let target = WorktreeManager::worktrees_dir(&state.canonical_root);
        if let Err(e) = state.policy.check_action(&ActionKind::WriteFile(target)) {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32000, "message": format!("{method} denied: {e}") }
            }));
        }
    }
    let resp = match method {
        "harness.info" => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "version": env!("CARGO_PKG_VERSION"),
                "session_id": state.session_id,
                "model": state.model,
                "permission_mode": state.permission_mode,
                "workspace": state.workspace_root,
            }
        }),
        "skills.list" => {
            let query = params.get("query").and_then(|s| s.as_str()).unwrap_or("");
            let list = if query.trim().is_empty() {
                state.skills.list()
            } else {
                state.skills.search(query, 50)
            };
            let items: Vec<Value> = list
                .into_iter()
                .map(|s| {
                    json!({
                        "name": s.meta.name,
                        "description": s.meta.description,
                        "source": s.source.label(),
                        "globs": s.meta.globs,
                        "triggers": s.meta.triggers,
                        "tags": s.meta.tags,
                    })
                })
                .collect();
            json!({ "jsonrpc": "2.0", "id": req_id, "result": { "skills": items } })
        }
        "skills.load" => {
            let name = params.get("name").and_then(|s| s.as_str()).unwrap_or("");
            let found = state.skills.get(name);
            match found.map(|s| (s, state.skills.body(s))) {
                Some((_, Err(e))) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32000, "message": format!("{e:#}") }
                }),
                Some((s, Ok(body))) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "name": s.meta.name,
                        "description": s.meta.description,
                        "source": s.source.label(),
                        "body": body,
                        "resources": state.skills.list_resources(&s.meta.name).unwrap_or_default(),
                    }
                }),
                None => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32004, "message": format!("skill '{name}' not found") }
                }),
            }
        }
        "skills.read_resource" => {
            let name = params.get("name").and_then(|s| s.as_str()).unwrap_or("");
            let path = params.get("path").and_then(|s| s.as_str()).unwrap_or("");
            match state.skills.read_resource(name, path) {
                Ok(content) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": { "content": content }
                }),
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32000, "message": e.to_string() }
                }),
            }
        }
        "plugins.list" => {
            let items: Vec<Value> = state
                .plugins
                .list()
                .into_iter()
                .map(|p| {
                    json!({
                        "name": p.manifest.name,
                        "version": p.manifest.version,
                        "description": p.manifest.description,
                        "scope": p.scope.label(),
                        "enabled": p.enabled,
                        "trust": p.trust.label(),
                        "capabilities": p.manifest.capability_labels(),
                    })
                })
                .collect();
            json!({ "jsonrpc": "2.0", "id": req_id, "result": { "plugins": items } })
        }
        "commands.list" => {
            let items: Vec<Value> = state
                .commands
                .list()
                .into_iter()
                .map(|c| {
                    json!({
                        "name": c.name,
                        "description": c.description,
                        "source": c.source.label(),
                    })
                })
                .collect();
            json!({ "jsonrpc": "2.0", "id": req_id, "result": { "commands": items } })
        }
        "commands.expand" => {
            let input = params.get("input").and_then(|s| s.as_str()).unwrap_or("");
            match state.commands.expand_slash_input_with_parts(
                input,
                &state.skills,
                Some(&state.workspace_root),
            ) {
                Ok(Some(expanded)) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": expanded_command(expanded)
                }),
                Ok(None) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32004, "message": format!("no command or skill matched '{input}'") }
                }),
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32000, "message": format!("{e:#}") }
                }),
            }
        }
        "memory.save" => {
            let content = params.get("content").and_then(|s| s.as_str()).unwrap_or("");
            let key = params
                .get("key")
                .and_then(|s| s.as_str())
                .map(ToString::to_string);
            let tags: Vec<String> = params
                .get("tags")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let scope = params
                .get("scope")
                .and_then(|s| s.as_str())
                .and_then(MemoryScope::parse)
                .unwrap_or(MemoryScope::Workspace);
            let importance = params
                .get("importance")
                .and_then(|v| v.as_u64())
                .unwrap_or(3) as u8;
            match state.memory.save(content, key, tags, scope, importance) {
                Ok(entry) => json!({ "jsonrpc": "2.0", "id": req_id, "result": entry }),
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32000, "message": e.to_string() }
                }),
            }
        }
        "memory.search" => {
            let query = params.get("query").and_then(|s| s.as_str()).unwrap_or("");
            let scope = params
                .get("scope")
                .and_then(|s| s.as_str())
                .and_then(MemoryScope::parse);
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
            let hits: Vec<Value> = state
                .memory
                .search(query, scope, &[], limit)
                .into_iter()
                .map(|(entry, score)| json!({ "entry": entry, "score": score }))
                .collect();
            json!({ "jsonrpc": "2.0", "id": req_id, "result": { "hits": hits } })
        }
        "memory.list" => {
            let scope = params
                .get("scope")
                .and_then(|s| s.as_str())
                .and_then(MemoryScope::parse);
            let entries = state.memory.list(scope);
            json!({ "jsonrpc": "2.0", "id": req_id, "result": { "entries": entries } })
        }
        "memory.delete" => {
            let id_or_key = params
                .get("id_or_key")
                .and_then(|s| s.as_str())
                .unwrap_or("");
            let scope = params
                .get("scope")
                .and_then(|s| s.as_str())
                .and_then(MemoryScope::parse);
            match state.memory.delete(id_or_key, scope) {
                Ok(deleted) => {
                    json!({ "jsonrpc": "2.0", "id": req_id, "result": { "deleted": deleted } })
                }
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32000, "message": e.to_string() }
                }),
            }
        }
        "worktree.list" => match WorktreeManager::list(&state.canonical_root) {
            Ok(wts) => {
                json!({ "jsonrpc": "2.0", "id": req_id, "result": { "worktrees": wts } })
            }
            Err(e) => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32000, "message": e.to_string() }
            }),
        },
        "worktree.create" => {
            let label = params.get("label").and_then(|s| s.as_str());
            let base = params.get("base").and_then(|s| s.as_str());
            match WorktreeManager::create(&state.canonical_root, label, base) {
                Ok(wt) => json!({ "jsonrpc": "2.0", "id": req_id, "result": wt }),
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32000, "message": e.to_string() }
                }),
            }
        }
        "worktree.diff" => {
            let id = params.get("id").and_then(|s| s.as_str()).unwrap_or("");
            match WorktreeManager::diff(&state.canonical_root, id) {
                Ok(diff) => {
                    json!({ "jsonrpc": "2.0", "id": req_id, "result": { "diff": diff } })
                }
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32000, "message": e.to_string() }
                }),
            }
        }
        "worktree.merge" => {
            let id = params.get("id").and_then(|s| s.as_str()).unwrap_or("");
            let cleanup = params
                .get("cleanup")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            match WorktreeManager::merge_into_workspace(&state.canonical_root, id, cleanup) {
                Ok(out) => json!({ "jsonrpc": "2.0", "id": req_id, "result": out }),
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32000, "message": e.to_string() }
                }),
            }
        }
        "worktree.remove" => {
            let id = params.get("id").and_then(|s| s.as_str()).unwrap_or("");
            let force = params
                .get("force")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            match WorktreeManager::remove(&state.canonical_root, id, force) {
                Ok(()) => {
                    json!({ "jsonrpc": "2.0", "id": req_id, "result": { "removed": id } })
                }
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32000, "message": e.to_string() }
                }),
            }
        }
        "models.list" => {
            let provider_filter = params
                .get("provider")
                .and_then(|s| s.as_str())
                .and_then(ProviderKind::from_prefix);
            let items: Vec<Value> = builtin_model_catalog()
                .into_iter()
                .filter(|e| provider_filter.is_none_or(|p| e.provider == p))
                .map(|e| {
                    json!({
                        "spec": e.spec,
                        "provider": e.provider.as_str(),
                        "family": e.family,
                        "context_window": e.context_window,
                        "notes": e.notes,
                    })
                })
                .collect();
            json!({ "jsonrpc": "2.0", "id": req_id, "result": { "models": items } })
        }
        "session.diff" => {
            let diffs = state.checkpoints.diff_current_vs_last_turn();
            json!({ "jsonrpc": "2.0", "id": req_id, "result": { "diffs": diffs } })
        }
        "intel.repo_map" => {
            let query = params.get("query").and_then(|s| s.as_str());
            let max_tokens = params
                .get("max_tokens")
                .and_then(|n| n.as_u64())
                .unwrap_or(1024) as usize;
            let map = build_repo_map(&state.canonical_root, query, max_tokens);
            json!({ "jsonrpc": "2.0", "id": req_id, "result": { "repo_map": map } })
        }
        "intel.diagnostics" => {
            let cmd = params.get("command").and_then(|s| s.as_str());
            match run_workspace_diagnostics(&state.policy, cmd) {
                Ok(rep) => json!({ "jsonrpc": "2.0", "id": req_id, "result": rep }),
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32000, "message": e.to_string() }
                }),
            }
        }
        "bench.run" => {
            let iters = params
                .get("iterations")
                .and_then(|n| n.as_u64())
                .unwrap_or(20) as usize;
            let rep = crate::bench::run_benchmark_suite(iters, 350, 85);
            json!({ "jsonrpc": "2.0", "id": req_id, "result": rep })
        }
        _ => return None,
    };
    Some(resp)
}

/// Runs the bidirectional JSON-RPC 2.0 control plane over stdio (used by Node/TS & Python SDKs).
pub fn serve_jsonrpc_stdio(harness: &mut AgentHarness) -> Result<()> {
    let stdout = Arc::new(Mutex::new(io::stdout()));
    let use_cl_flag = Arc::new(AtomicBool::new(false));
    let in_flight = Arc::new(AtomicBool::new(false));
    let shared_state = Arc::new(RwLock::new(SharedRpcState::from_harness(harness)));
    let waiters: Arc<Mutex<HashMap<String, mpsc::Sender<Value>>>> =
        Arc::new(Mutex::new(HashMap::new()));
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
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut reader = BufReader::new(stdin.lock());
        while let Ok((msg, use_cl)) = read_jsonrpc_message(&mut reader) {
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
                        let mut resp = control_turn(&control, &queue, &method, &params);
                        resp["jsonrpc"] = json!("2.0");
                        resp["id"] = req_id;
                        let mut g = out.lock().unwrap();
                        let _ = write_jsonrpc_message(&mut *g, &resp, use_cl);
                    });
                } else if in_flight_reader.load(Ordering::Acquire) && !may_wait {
                    // While `session.prompt` or `codemode.exec` is active (potentially waiting on
                    // a host `tool.invoke` callback), service nested client RPCs on a helper
                    // thread so the stdin reader never blocks and callbacks never deadlock.
                    if let Some(req_id) = msg.get("id").cloned() {
                        let method = method.to_string();
                        let snap = shared_reader.read().unwrap().clone();
                        let out = stdout_reader.clone();
                        std::thread::spawn(move || {
                            let resp = dispatch_shared_rpc(&snap, &req_id, &method, &params)
                                .unwrap_or_else(|| {
                                    let is_session_mutator = matches!(
                                        method.as_str(),
                                        "session.prompt"
                                            | "session.switch_model"
                                            | "session.undo"
                                            | "tools.register"
                                            | "codemode.exec"
                                    );
                                    let hint = match method.as_str() {
                                        "session.prompt"
                                        | "session.switch_model" => {
                                            " (pass \"queue\": true to run it afterwards)"
                                        }
                                        _ => "",
                                    };
                                    if is_session_mutator {
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": req_id,
                                            "error": {
                                                "code": -32009,
                                                "message": format!("cannot invoke '{method}' re-entrantly while a prompt or code execution is in flight{hint}")
                                            }
                                        })
                                    } else {
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": req_id,
                                            "error": {
                                                "code": -32601,
                                                "message": format!("method not found: {method}")
                                            }
                                        })
                                    }
                                });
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
                if let Some(tx) = waiters_reader.lock().unwrap().remove(&id_key) {
                    let _ = tx.send(msg);
                }
            }
        }
        // Drop all pending callback waiters on EOF so blocked calls unblock promptly.
        waiters_reader.lock().unwrap().clear();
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

    while let Ok((msg, use_cl, stops)) = req_rx.recv() {
        let _answered = Answered(&queue);
        use_cl_flag.store(use_cl, Ordering::Relaxed);
        let Some(req_id) = msg.get("id").cloned() else {
            continue;
        };
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        *shared_state.write().unwrap() = SharedRpcState::from_harness(harness);

        let resp = if let Some(shared_resp) = {
            let snap = shared_state.read().unwrap().clone();
            dispatch_shared_rpc(&snap, &req_id, method, &params)
        } {
            shared_resp
        } else {
            match method {
                "session.prompt"
                    if params["queue"] == true && stops != queue.stops.load(Ordering::Acquire) =>
                {
                    json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": { "code": -32010, "message": "not run: the turn it was waiting for was stopped" }
                    })
                }
                "session.prompt" => {
                    let raw_prompt = params.get("prompt").and_then(|s| s.as_str()).unwrap_or("");
                    let expand_cmds = params
                        .get("expand_commands")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    let (prompt, extra_parts) = if expand_cmds && raw_prompt.trim().starts_with('/')
                    {
                        match harness.commands.expand_slash_input_with_parts(
                            raw_prompt,
                            &harness.skills,
                            Some(&harness.policy.canonical_root),
                        ) {
                            Ok(Some((_, exp, imgs))) => (exp, imgs),
                            Ok(None) => (raw_prompt.to_string(), Vec::new()),
                            Err(e) => {
                                let err_resp = json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "error": { "code": -32000, "message": format!("{e:#}") }
                                });
                                let mut out = stdout.lock().unwrap();
                                let _ = write_jsonrpc_message(&mut *out, &err_resp, use_cl);
                                continue;
                            }
                        }
                    } else {
                        (raw_prompt.to_string(), Vec::new())
                    };
                    let sink = StdioJsonRpcSink {
                        out: stdout.clone(),
                        use_content_length: use_cl,
                    };
                    let run_res = {
                        let _guard = InFlightGuard::new(&in_flight);
                        harness.run_prompt(&prompt, extra_parts, &sink)
                    };
                    let unsent = harness.control.take_unsent();
                    match run_res {
                        Ok(reply) => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "reply": reply,
                                "stopped": harness.was_stopped,
                                "unsent": unsent,
                                "usage": harness.session.total_usage,
                                "estimated_cost_usd": harness.session.total_cost_usd,
                                "turns_completed": harness.session.turns_completed,
                                "session_id": harness.session.id,
                            }
                        }),
                        Err(e) => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": { "code": -32000, "message": format!("{e:#}"), "data": { "unsent": unsent } }
                        }),
                    }
                }
                "tools.register" => {
                    let name = params
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let description = params
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let parameters = params
                        .get("parameters")
                        .cloned()
                        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                    // A read-only tool skips approval, so the host has to say so explicitly.
                    let read_only = params
                        .get("read_only")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if name.is_empty() {
                        json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": { "code": -32602, "message": "missing required param: name" }
                        })
                    } else {
                        let tool = Arc::new(RpcCallbackTool {
                            def: ToolDefinition {
                                name: name.clone(),
                                description,
                                parameters,
                            },
                            read_only,
                            bridge: bridge.clone(),
                        });
                        harness.add_extra_tool(tool);
                        json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": { "registered": name, "read_only": read_only }
                        })
                    }
                }
                "session.switch_model" => {
                    let spec = params.get("model").and_then(|s| s.as_str()).unwrap_or("");
                    let req_base_url = params
                        .get("base_url")
                        .and_then(|s| s.as_str())
                        .map(ToString::to_string);
                    let req_api_key = params
                        .get("api_key")
                        .and_then(|s| s.as_str())
                        .map(ToString::to_string);
                    let (resolved, mut opts) = if let Some(ref cfg) = harness.harness_config {
                        cfg.resolve_model_and_options(spec, req_base_url, req_api_key, None)
                    } else {
                        (
                            spec.to_string(),
                            ClientOptions {
                                base_url: req_base_url,
                                api_key: req_api_key,
                                ..Default::default()
                            },
                        )
                    };
                    harness.client.share_connection(&resolved, &mut opts);
                    match harness.switch_model(&resolved, opts) {
                        Ok(caps) => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "model": harness.client.spec.canonical_id(),
                                "context_window": caps.context_window,
                                "base_url": harness.client.base_url_override,
                            }
                        }),
                        Err(e) => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": { "code": -32000, "message": e.to_string() }
                        }),
                    }
                }
                // There are no execution modes any more. Older clients may still set one.
                "session.set_execution_mode" => {
                    json!({ "jsonrpc": "2.0", "id": req_id, "result": {} })
                }
                "session.undo" => match harness.checkpoints.undo_last_turn() {
                    Ok(files) => {
                        json!({ "jsonrpc": "2.0", "id": req_id, "result": { "restored": files } })
                    }
                    Err(e) => {
                        json!({ "jsonrpc": "2.0", "id": req_id, "error": { "code": -32000, "message": e.to_string() } })
                    }
                },
                "codemode.exec" => {
                    let out = {
                        let _guard = InFlightGuard::new(&in_flight);
                        harness.execute_code(params)
                    };
                    json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": { "content": out.content, "is_error": out.is_error }
                    })
                }
                other => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32601, "message": format!("method not found: {other}") }
                }),
            }
        };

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

    let resp = match method {
        "harness.info" => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "session_id": harness.session.id,
                "model": harness.client.spec.canonical_id(),
                "permission_mode": harness.policy.mode.as_str(),
                "workspace": harness.policy.workspace_root,
            }
        }),
        "session.prompt" => {
            let prompt = params.get("prompt").and_then(|s| s.as_str()).unwrap_or("");
            let sink = crate::agent::CollectingEventSink::default();
            match harness.run_prompt(prompt, Vec::new(), &sink) {
                Ok(reply) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "reply": reply,
                        "usage": harness.session.total_usage,
                        "session_id": harness.session.id,
                    }
                }),
                Err(e) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32000, "message": format!("{e:#}") }
                }),
            }
        }
        "codemode.exec" => {
            let out = harness.execute_code(params);
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": { "content": out.content, "is_error": out.is_error }
            })
        }
        "intel.repo_map" => {
            let query = params.get("query").and_then(|s| s.as_str());
            let max_tokens = params
                .get("max_tokens")
                .and_then(|n| n.as_u64())
                .unwrap_or(1024) as usize;
            let map = build_repo_map(&harness.policy.canonical_root, query, max_tokens);
            json!({ "jsonrpc": "2.0", "id": req_id, "result": { "repo_map": map } })
        }
        other => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": { "code": -32601, "message": format!("method not found: {other}") }
        }),
    };
    serde_json::to_string(&resp).ok()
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
    match (method, clean_path) {
        ("GET", "/health") => (
            200,
            "application/json",
            json!({
                "status": "ok",
                "model": harness.client.spec.canonical_id(),
                "session_id": harness.session.id,
            })
            .to_string(),
        ),
        ("GET", "/v1/models") => {
            let is_live = query
                .split('&')
                .any(|kv| kv == "live=true" || kv == "live=1");
            if is_live {
                let show_all = query.split('&').any(|kv| kv == "all=true" || kv == "all=1");
                let provider_opt = query
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("provider="))
                    .filter(|s| !s.is_empty());
                let targets: Vec<ProviderKind> = if let Some(raw) = provider_opt {
                    vec![ProviderKind::from_prefix(raw)
                        .unwrap_or_else(|| ModelSpec::parse(raw).provider)]
                } else {
                    ProviderKind::all()
                        .iter()
                        .copied()
                        .filter(|p| has_provider_credentials(*p))
                        .collect()
                };
                let mut live_items = Vec::new();
                for prov in targets {
                    if let Ok(models) = list_provider_models(prov, &ClientOptions::default()) {
                        live_items
                            .extend(models.into_iter().filter(|m| show_all || m.coding_suitable));
                    }
                }
                (
                    200,
                    "application/json",
                    json!({ "live": true, "models": live_items }).to_string(),
                )
            } else {
                let items: Vec<Value> = builtin_model_catalog()
                    .into_iter()
                    .map(|e| {
                        json!({
                            "spec": e.spec,
                            "provider": e.provider.as_str(),
                            "family": e.family,
                            "context_window": e.context_window,
                            "notes": e.notes
                        })
                    })
                    .collect();
                (
                    200,
                    "application/json",
                    json!({ "models": items }).to_string(),
                )
            }
        }
        ("POST", "/v1/codemode") => {
            let args: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let out = harness.execute_code(args);
            (
                if out.is_error { 400 } else { 200 },
                "application/json",
                json!({ "is_error": out.is_error, "content": out.content }).to_string(),
            )
        }
        ("POST", "/v1/repo-map") => {
            let args: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let query = args.get("query").and_then(|s| s.as_str());
            let max_tokens = args
                .get("max_tokens")
                .and_then(|n| n.as_u64())
                .unwrap_or(1024) as usize;
            let map = build_repo_map(&harness.policy.canonical_root, query, max_tokens);
            (
                200,
                "application/json",
                json!({ "repo_map": map }).to_string(),
            )
        }
        ("POST", "/v1/prompt") => {
            let args: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let raw_prompt = args.get("prompt").and_then(|s| s.as_str()).unwrap_or("");
            let expand_cmds = args
                .get("expand_commands")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let (prompt, extra_parts) = if expand_cmds && raw_prompt.trim().starts_with('/') {
                match harness.commands.expand_slash_input_with_parts(
                    raw_prompt,
                    &harness.skills,
                    Some(&harness.policy.canonical_root),
                ) {
                    Ok(Some((_, exp, imgs))) => (exp, imgs),
                    Ok(None) => (raw_prompt.to_string(), Vec::new()),
                    Err(e) => {
                        return (
                            400,
                            "application/json",
                            json!({ "error": format!("{e:#}") }).to_string(),
                        );
                    }
                }
            } else {
                (raw_prompt.to_string(), Vec::new())
            };
            let sink = CollectingEventSink::default();
            match harness.run_prompt(&prompt, extra_parts, &sink) {
                Ok(reply) => {
                    if accept_sse {
                        let mut sse = String::new();
                        for ev in sink.events.lock().unwrap().iter() {
                            if let Ok(line) = serde_json::to_string(ev) {
                                sse.push_str(&format!("data: {line}\n\n"));
                            }
                        }
                        sse.push_str(&format!(
                            "event: done\ndata: {}\n\n",
                            json!({
                                "reply": reply,
                                "usage": harness.session.total_usage,
                                "estimated_cost_usd": harness.session.total_cost_usd,
                                "turns_completed": harness.session.turns_completed,
                                "session_id": harness.session.id,
                            })
                        ));
                        (200, "text/event-stream", sse)
                    } else {
                        (
                            200,
                            "application/json",
                            json!({
                                "reply": reply,
                                "usage": harness.session.total_usage,
                                "estimated_cost_usd": harness.session.total_cost_usd,
                                "turns_completed": harness.session.turns_completed,
                                "session_id": harness.session.id,
                            })
                            .to_string(),
                        )
                    }
                }
                Err(e) => (
                    500,
                    "application/json",
                    json!({ "error": format!("{e:#}") }).to_string(),
                ),
            }
        }
        ("GET", "/v1/skills") => {
            let items: Vec<Value> = harness
                .skills
                .list()
                .into_iter()
                .map(|s| {
                    json!({
                        "name": s.meta.name,
                        "description": s.meta.description,
                        "source": s.source.label(),
                        "globs": s.meta.globs,
                        "triggers": s.meta.triggers,
                        "tags": s.meta.tags,
                    })
                })
                .collect();
            (
                200,
                "application/json",
                json!({ "skills": items }).to_string(),
            )
        }
        ("GET", "/v1/plugins") => {
            let items: Vec<Value> = harness
                .plugins
                .list()
                .into_iter()
                .map(|p| {
                    json!({
                        "name": p.manifest.name,
                        "version": p.manifest.version,
                        "description": p.manifest.description,
                        "scope": p.scope.label(),
                        "enabled": p.enabled,
                        "trust": p.trust.label(),
                        "capabilities": p.manifest.capability_labels(),
                    })
                })
                .collect();
            (
                200,
                "application/json",
                json!({ "plugins": items }).to_string(),
            )
        }
        ("GET", "/v1/commands") => {
            let items: Vec<Value> = harness
                .commands
                .list()
                .into_iter()
                .map(|c| {
                    json!({
                        "name": c.name,
                        "description": c.description,
                        "source": c.source.label(),
                    })
                })
                .collect();
            (
                200,
                "application/json",
                json!({ "commands": items }).to_string(),
            )
        }
        ("POST", "/v1/commands/expand") => {
            let args: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let input = args.get("input").and_then(|s| s.as_str()).unwrap_or("");
            match harness.commands.expand_slash_input_with_parts(
                input,
                &harness.skills,
                Some(&harness.policy.canonical_root),
            ) {
                Ok(Some(expanded)) => (
                    200,
                    "application/json",
                    expanded_command(expanded).to_string(),
                ),
                Ok(None) => (
                    404,
                    "application/json",
                    json!({ "error": format!("no command or skill matched '{input}'") })
                        .to_string(),
                ),
                Err(e) => (
                    400,
                    "application/json",
                    json!({ "error": format!("{e:#}") }).to_string(),
                ),
            }
        }
        ("GET", "/v1/memory") => {
            let entries = harness.memory.list(None);
            (
                200,
                "application/json",
                json!({ "entries": entries }).to_string(),
            )
        }
        ("POST", "/v1/memory") => {
            let args: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let content = args.get("content").and_then(|s| s.as_str()).unwrap_or("");
            let key = args
                .get("key")
                .and_then(|s| s.as_str())
                .map(ToString::to_string);
            let scope = args
                .get("scope")
                .and_then(|s| s.as_str())
                .and_then(MemoryScope::parse)
                .unwrap_or(MemoryScope::Workspace);
            let importance = args.get("importance").and_then(|v| v.as_u64()).unwrap_or(3) as u8;
            match harness
                .memory
                .save(content, key, Vec::new(), scope, importance)
            {
                Ok(entry) => (200, "application/json", json!(entry).to_string()),
                Err(e) => (
                    400,
                    "application/json",
                    json!({ "error": e.to_string() }).to_string(),
                ),
            }
        }
        ("GET", "/v1/worktrees") => match WorktreeManager::list(&harness.policy.canonical_root) {
            Ok(wts) => (
                200,
                "application/json",
                json!({ "worktrees": wts }).to_string(),
            ),
            Err(e) => (
                500,
                "application/json",
                json!({ "error": e.to_string() }).to_string(),
            ),
        },
        _ => (
            404,
            "application/json",
            json!({ "error": format!("not found: {method} {clean_path}") }).to_string(),
        ),
    }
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
    let mut seed = Vec::new();
    #[cfg(unix)]
    {
        let mut buf = [0u8; 32];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut buf))
            .context("failed reading /dev/urandom")?;
        seed.extend_from_slice(&buf);
    }
    #[cfg(not(unix))]
    {
        // `RandomState` is seeded by the OS once per thread, so sample several threads.
        use std::hash::{BuildHasher, Hasher};
        for _ in 0..4 {
            let n = std::thread::spawn(|| {
                std::collections::hash_map::RandomState::new()
                    .build_hasher()
                    .finish()
            })
            .join()
            .map_err(|_| anyhow::anyhow!("token generation failed"))?;
            seed.extend_from_slice(&n.to_be_bytes());
        }
    }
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
