//! The Agent Client Protocol (<https://agentclientprotocol.com>), with which editors such as Zed and
//! the JetBrains IDEs show an agent. One process can serve several sessions in different projects.

use crate::agent::{AgentHarness, EventSink, HarnessEvent};
use crate::config::{HarnessConfig, NO_MODEL};
use crate::llm::capabilities::ProviderKind;
use crate::llm::has_provider_credentials;
use crate::llm::types::{ContentPart, ToolCall};
use crate::mcp::McpServerConfig;
use crate::paths::PathExt;
use crate::policy::{
    ApprovalDecision, ApprovalHandler, ChannelApprovalHandler, PermissionMode, Question,
};
use crate::session::{PlanStep, Said, Session};
use crate::session_commands::Usage;
use crate::status;
use crate::tools::ask_tool::ASK_USER;
use crate::turn::{self, TurnControl};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::UNIX_EPOCH;

const VERSION: u64 = 1;
const INVALID_REQUEST: i64 = -32600;
const NO_METHOD: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL: i64 = -32603;
const NOT_FOUND: i64 = -32002;

/// How many earlier sessions of a project are listed.
const LISTED: usize = 50;

/// Sets Kestrel up for a project, with the MCP servers that the editor adds.
pub type Open = dyn Fn(
        &Path,
        Vec<McpServerConfig>,
        Arc<dyn ApprovalHandler>,
    ) -> Result<(AgentHarness, HarnessConfig)>
    + Send
    + Sync;

type Reply = std::result::Result<Value, (i64, String)>;

/// Serves an editor until it closes `input`.
pub fn serve(input: impl BufRead, out: impl Write + Send + 'static, open: Box<Open>) -> Result<()> {
    let server = Arc::new(Server {
        wire: Arc::new(Wire {
            out: Mutex::new(Box::new(out)),
            waiting: Mutex::default(),
            next_id: AtomicU64::new(1),
            takes_own_words: AtomicBool::new(false),
        }),
        open,
        opening: Mutex::new(()),
        sessions: Mutex::default(),
    });
    let mut threads: Vec<std::thread::JoinHandle<()>> = Vec::new();
    for line in input.split(b'\n') {
        let line = line.context("the editor cannot be read")?;
        if line.trim_ascii().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            let error = json!({ "code": -32700, "message": "this is not valid JSON" });
            server
                .wire
                .send(&json!({ "jsonrpc": "2.0", "id": null, "error": error }));
            continue;
        };
        threads.retain(|t| !t.is_finished());
        threads.extend(server.clone().receive(message));
    }
    for session in server.sessions.lock().unwrap().values() {
        session.control.stop();
    }
    for thread in threads {
        let _ = thread.join();
    }
    Ok(())
}

struct Wire {
    out: Mutex<Box<dyn Write + Send>>,
    /// Who waits for the editor's answer to a request.
    waiting: Mutex<HashMap<u64, mpsc::Sender<Value>>>,
    next_id: AtomicU64,
    /// Whether the editor lets the user answer in their own words. The protocol only has choices, so
    /// this is for the extension of Kestrel.
    takes_own_words: AtomicBool,
}

impl Wire {
    fn send(&self, message: &Value) {
        let mut out = self.out.lock().unwrap();
        // If the editor is gone, its closed input ends the program.
        let _ = writeln!(out, "{message}").and_then(|()| out.flush());
    }

    fn update(&self, session: &str, update: Value) {
        let params = json!({ "sessionId": session, "update": update });
        self.send(&json!({ "jsonrpc": "2.0", "method": "session/update", "params": params }));
    }

    fn say(&self, session: &str, kind: &str, text: &str) {
        if !text.is_empty() {
            let content = json!({ "type": "text", "text": text });
            self.update(
                session,
                json!({ "sessionUpdate": kind, "content": content }),
            );
        }
    }
}

struct Server {
    wire: Arc<Wire>,
    open: Box<Open>,
    /// Projects are set up one after the other.
    opening: Mutex<()>,
    sessions: Mutex<HashMap<String, Arc<Opened>>>,
}

/// An open session.
struct Opened {
    /// Missing while a turn runs.
    harness: Mutex<Option<AgentHarness>>,
    config: HarnessConfig,
    control: TurnControl,
    view: Arc<View>,
    suggestions: Arc<crate::suggest::Suggestions>,
}

/// What the editor shows of a session.
struct View {
    wire: Arc<Wire>,
    /// Known once the session is open.
    id: Mutex<String>,
    root: PathBuf,
    state: Mutex<Shown>,
    always_allowed: Mutex<HashSet<String>>,
}

#[derive(Default)]
struct Shown {
    /// The tool calls that run: Kestrel's id, the one the editor got, and the call. The ids of a
    /// model may repeat.
    running: Vec<(String, String, ToolCall)>,
    calls: u64,
    plan: Vec<PlanStep>,
    text: bool,
    usage: Value,
}

impl Server {
    /// Handles a message. What can take long goes to a thread, so that a turn can be stopped.
    fn receive(self: Arc<Self>, message: Value) -> Option<std::thread::JoinHandle<()>> {
        let Some(method) = message["method"].as_str().map(str::to_string) else {
            let waiting = message["id"]
                .as_u64()
                .and_then(|id| self.wire.waiting.lock().unwrap().remove(&id));
            if let Some(waiting) = waiting {
                let _ = waiting.send(message["result"].clone());
            }
            return None;
        };
        let params = message["params"].clone();
        let Some(id) = message.get("id").cloned() else {
            if method == "session/cancel" {
                if let Ok(session) = self.session(&params) {
                    session.control.stop();
                }
            }
            return None;
        };
        // A stop that comes right after the prompt has to find the turn.
        let turn = match method.as_str() {
            "session/prompt" => match self.begin(&params) {
                Ok(turn) => Some(turn),
                Err(error) => {
                    self.reply(id, Err(error));
                    return None;
                }
            },
            _ => None,
        };
        Some(std::thread::spawn(move || {
            let run = std::panic::AssertUnwindSafe(|| match turn {
                Some((session, harness)) => self.prompt(&session, harness, &params),
                None => self.answer(&method, &params),
            });
            let reply = std::panic::catch_unwind(run)
                .unwrap_or_else(|_| Err((INTERNAL, "Kestrel crashed at this request".into())));
            let opened = match (&reply, method.as_str()) {
                (Ok(value), "session/new") => value["sessionId"].as_str().map(str::to_string),
                (Ok(_), "session/load" | "session/resume") => {
                    params["sessionId"].as_str().map(str::to_string)
                }
                _ => None,
            };
            self.reply(id, reply);
            // The editor does not know a new session before the reply.
            if let Some(id) = opened {
                self.show_commands(&id);
            }
        }))
    }

    fn reply(&self, id: Value, reply: Reply) {
        self.wire.send(&match reply {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
            }
        });
    }

    fn answer(&self, method: &str, params: &Value) -> Reply {
        match method {
            "initialize" => {
                let ours = &params["clientCapabilities"]["_meta"]["kestrel"];
                let takes_own_words = ours["takesOwnWords"] == true;
                self.wire
                    .takes_own_words
                    .store(takes_own_words, Ordering::Relaxed);
                Ok(json!({
                    "protocolVersion": VERSION,
                    "agentInfo": {
                        "name": "kestrel",
                        "title": "Kestrel",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "agentCapabilities": {
                        "loadSession": true,
                        "promptCapabilities": { "image": true, "embeddedContext": true },
                        "mcpCapabilities": { "http": true },
                        "sessionCapabilities": {
                            "list": {},
                            "resume": {},
                            "close": {},
                            "additionalDirectories": {},
                        },
                    },
                    "authMethods": [],
                }))
            }
            "session/new" => self.open_session(params, None, false),
            "session/load" | "session/resume" => {
                let id = text(params, "sessionId")?;
                self.open_session(params, Some(id), method == "session/load")
            }
            "session/list" => self.list(params),
            "_kestrel/suggest" => {
                let session = self.session(params)?;
                let cursor = serde_json::from_value(params["cursor"].clone())
                    .map_err(|e| (INVALID_PARAMS, e.to_string()))?;
                let found = session.suggestions.suggest(&cursor);
                found
                    .map(|found| json!(found))
                    .map_err(|e| (INTERNAL, e.to_string()))
            }
            "_kestrel/earlier_messages" => {
                let root = &self.session(params)?.view.root;
                Ok(json!({ "messages": Session::written_before(root, "") }))
            }
            "session/close" => {
                let id = text(params, "sessionId")?;
                if let Some(session) = self.sessions.lock().unwrap().remove(id) {
                    session.control.stop();
                }
                Ok(json!({}))
            }
            "session/set_mode" => {
                self.set(params, "mode", text(params, "modeId")?)?;
                Ok(json!({}))
            }
            "session/set_config_option" => {
                let session =
                    self.set(params, text(params, "configId")?, text(params, "value")?)?;
                let harness = session.harness.lock().unwrap();
                let harness = harness.as_ref().ok_or_else(busy)?;
                Ok(json!({ "configOptions": config_options(harness, &session.config) }))
            }
            _ => Err((NO_METHOD, format!("Kestrel does not know `{method}`"))),
        }
    }

    fn session(&self, params: &Value) -> std::result::Result<Arc<Opened>, (i64, String)> {
        let id = text(params, "sessionId")?;
        let found = self.sessions.lock().unwrap().get(id).cloned();
        found.ok_or_else(|| (NOT_FOUND, format!("the session {id} is not open")))
    }

    fn open_session(&self, params: &Value, earlier: Option<&str>, replay: bool) -> Reply {
        let cwd = PathBuf::from(text(params, "cwd")?);
        if !cwd.is_absolute() || !cwd.is_dir() {
            let message = format!("`cwd` is not the full path of a folder: {}", cwd.display());
            return Err((INVALID_PARAMS, message));
        }
        let open = earlier.and_then(|id| self.sessions.lock().unwrap().get(id).cloned());
        if open.is_some_and(|s| s.harness.lock().unwrap().is_none()) {
            return Err(busy());
        }
        let folders = other_folders(params)?;
        let _one = self.opening.lock().unwrap_or_else(|e| e.into_inner());
        let earlier = earlier.map(|id| Session::load(&cwd, id));
        let earlier = earlier
            .transpose()
            .map_err(|e| (NOT_FOUND, format!("{e:#}")))?;
        let view = Arc::new(View {
            wire: self.wire.clone(),
            id: Mutex::default(),
            root: cwd.canonical().unwrap_or_else(|_| cwd.clone()),
            state: Mutex::default(),
            always_allowed: Mutex::default(),
        });
        let approval = Arc::new(Approval(Arc::downgrade(&view)));
        let servers = params["mcpServers"].as_array().into_iter().flatten();
        let servers = servers.filter_map(mcp_server).collect();
        let (mut harness, config) =
            (self.open)(&cwd, servers, approval).map_err(|e| (INTERNAL, format!("{e:#}")))?;
        for folder in &folders {
            let added = harness.policy.add_folder(folder);
            added.map_err(|e| (INVALID_PARAMS, format!("`additionalDirectories`: {e:#}")))?;
        }
        if let Some(earlier) = earlier {
            let stricter = earlier
                .mode
                .filter(|mode| mode.is_stricter_than(harness.policy.mode));
            if let Some(mode) = stricter {
                harness.set_permission_mode(mode);
            }
            harness.resume(earlier);
        }
        harness.control.set_project(view.root.clone());
        let id = harness.session.id.clone();
        *view.id.lock().unwrap() = id.clone();
        // The protocol tells of nothing between turns, so this is for the extension of Kestrel.
        // Others leave out what they do not know.
        let shown = Arc::downgrade(&view);
        harness.tasks.on_end(move |task| {
            if let Some(view) = shown.upgrade() {
                let params = json!({ "sessionId": view.id(), "text": task.news() });
                let note =
                    json!({ "jsonrpc": "2.0", "method": "_kestrel/task_ended", "params": params });
                view.wire.send(&note);
            }
        });
        if replay {
            for said in harness.session.transcript() {
                let (kind, text) = match &said {
                    Said::User(text) => ("user_message_chunk", text.as_str()),
                    Said::Assistant(text) => ("agent_message_chunk", text.as_str()),
                    Said::Summarized => {
                        ("agent_message_chunk", "_(Earlier parts were summarized.)_")
                    }
                };
                self.wire.say(&id, kind, text);
            }
            view.show_plan(&harness);
        }
        let mut reply = json!({
            "modes": {
                "currentModeId": harness.policy.mode.as_str(),
                "availableModes": modes().map(|(id, name, description)| {
                    json!({ "id": id, "name": name, "description": description })
                }),
            },
            "configOptions": config_options(&harness, &config),
        });
        if !params["sessionId"].is_string() {
            reply["sessionId"] = json!(id);
        }
        // The protocol has no suggestions, so this is for the extension of Kestrel.
        let suggestions = harness.suggestions();
        if let Some(model) = &suggestions.model {
            reply["_meta"] = json!({ "kestrel": { "suggestionModel": model } });
        }
        let session = Opened {
            control: harness.control.clone(),
            suggestions,
            harness: Mutex::new(Some(harness)),
            config,
            view,
        };
        self.sessions.lock().unwrap().insert(id, Arc::new(session));
        Ok(reply)
    }

    fn show_commands(&self, id: &str) {
        let Some(session) = self.sessions.lock().unwrap().get(id).cloned() else {
            return;
        };
        let harness = session.harness.lock().unwrap();
        let Some(harness) = harness.as_ref() else {
            return;
        };
        let mut commands = vec![
            json!({ "name": "undo", "description": "Take back the file changes of the last turn" }),
            json!({ "name": "redo", "description": "Bring back what was undone last" }),
            json!({
                "name": "rewind",
                "description": "Go back to before one of your messages, with the files",
                "input": { "hint": "<number>, or nothing for a list" },
            }),
            json!({ "name": "fork", "description": "Keep a copy of the conversation as it is now" }),
            json!({
                "name": "rename",
                "description": "Give this session a name",
                "input": { "hint": "<name>" },
            }),
            json!({
                "name": "export",
                "description": "Write the conversation to a Markdown file in the project",
                "input": { "hint": "<file>, or nothing for a new one" },
            }),
            json!({
                "name": "compact",
                "description": "Shorten the conversation for the model",
                "input": { "hint": "<what the summary has to keep>, or nothing" },
            }),
            json!({ "name": "tokens", "description": "Show the tokens used, and what fills the context" }),
            json!({ "name": "agents", "description": "List the subagents that are set up" }),
            json!({
                "name": "memory",
                "description": "Show what Kestrel remembers between sessions",
                "input": { "hint": "delete <number>" },
            }),
            json!({
                "name": "usage",
                "description": "Show what all sessions have used and cost",
                "input": { "hint": "<days>, 30 without a number" },
            }),
            json!({
                "name": "limit",
                "description": "Stop when this session has cost that much",
                "input": { "hint": "<dollars>, or off" },
            }),
            json!({
                "name": "add-dir",
                "description": "Work in another folder too",
                "input": { "hint": "<folder>, or nothing for a list" },
            }),
            json!({
                "name": "thinking",
                "description": "How much the model thinks before it answers",
                "input": { "hint": "low, medium, high, xhigh, max or default" },
            }),
        ];
        let known = harness.commands.list();
        let known = known.iter().map(|c| (&c.name, &c.description));
        let skills = harness.skills.list();
        let skills = skills.iter().map(|s| (&s.meta.name, &s.meta.description));
        let mut seen = HashSet::from([
            "undo".to_string(),
            "rewind".to_string(),
            "fork".to_string(),
            "rename".to_string(),
            "export".to_string(),
            "redo".to_string(),
            "compact".to_string(),
            "tokens".to_string(),
            "agents".to_string(),
            "memory".to_string(),
            "usage".to_string(),
            "limit".to_string(),
            "thinking".to_string(),
            "add-dir".to_string(),
        ]);
        for (name, description) in known.chain(skills) {
            if seen.insert(name.to_ascii_lowercase()) {
                commands.push(json!({
                    "name": name,
                    "description": description,
                    "input": { "hint": "more instructions" },
                }));
            }
        }
        self.wire.update(
            id,
            json!({ "sessionUpdate": "available_commands_update", "availableCommands": commands }),
        );
        session.view.show_usage(&harness.usage());
    }

    fn list(&self, params: &Value) -> Reply {
        let roots: HashSet<PathBuf> = match params["cwd"].as_str() {
            Some(cwd) => [PathBuf::from(cwd)].into(),
            None => {
                let open = self.sessions.lock().unwrap();
                open.values().map(|s| s.view.root.clone()).collect()
            }
        };
        let mut found = Vec::new();
        for root in roots {
            let sessions = Session::overview(&root).unwrap_or_default();
            found.extend(sessions.into_iter().map(|session| (session, root.clone())));
        }
        found.sort_by_key(|(session, _)| std::cmp::Reverse(session.modified));
        let sessions = found.into_iter().filter_map(|(session, root)| {
            let time = session.modified.duration_since(UNIX_EPOCH).ok()?.as_secs();
            Some(json!({
                "sessionId": session.id,
                "cwd": root,
                "title": session.title,
                "updatedAt": iso_time(time),
            }))
        });
        Ok(json!({ "sessions": sessions.take(LISTED).collect::<Vec<_>>() }))
    }

    /// Changes the mode or the model. Not during a turn, which has already begun with the old one.
    fn set(
        &self,
        params: &Value,
        option: &str,
        value: &str,
    ) -> std::result::Result<Arc<Opened>, (i64, String)> {
        let session = self.session(params)?;
        let mut slot = session.harness.lock().unwrap();
        let harness = slot.as_mut().ok_or_else(busy)?;
        let _project = turn::join(Some(turn::StopSignal::for_project(Some(
            &session.view.root,
        ))));
        match option {
            "mode" => {
                let all = [
                    PermissionMode::ReadOnly,
                    PermissionMode::Interactive,
                    PermissionMode::WorkspaceWrite,
                ];
                let mode = all.into_iter().find(|mode| mode.as_str() == value);
                let mode = mode.ok_or_else(|| {
                    (INVALID_PARAMS, format!("there is no mode called `{value}`"))
                })?;
                let rules = crate::managed::rules();
                if rules.mode(mode) != mode {
                    return Err((INVALID_PARAMS, rules.refuse(&format!("the mode {value}"))));
                }
                harness.set_permission_mode(mode);
            }
            "model" => {
                let config = &session.config;
                config
                    .check_model(value)
                    .map_err(|e| (INVALID_PARAMS, e.to_string()))?;
                let (spec, options) = config.resolve_model_and_options(value, None, None, None);
                harness
                    .switch_model(&spec, options)
                    .map_err(|e| (INVALID_PARAMS, format!("{e:#}")))?;
            }
            "thinking" => {
                let level = match value {
                    "default" => None,
                    name => Some(name.parse().map_err(|why| (INVALID_PARAMS, why))?),
                };
                harness.set_thinking_level(level);
            }
            _ => {
                return Err((
                    INVALID_PARAMS,
                    format!("there is no option called `{option}`"),
                ))
            }
        }
        let id = session.view.id();
        let mode = harness.policy.mode.as_str();
        let options = config_options(harness, &session.config);
        let usage = harness.usage();
        drop(slot);
        if option == "mode" {
            let update = json!({ "sessionUpdate": "current_mode_update", "currentModeId": mode });
            self.wire.update(&id, update);
        }
        let update = json!({ "sessionUpdate": "config_option_update", "configOptions": options });
        self.wire.update(&id, update);
        session.view.show_usage(&usage);
        Ok(session)
    }

    fn begin(
        &self,
        params: &Value,
    ) -> std::result::Result<(Arc<Opened>, AgentHarness), (i64, String)> {
        let session = self.session(params)?;
        let harness = session.harness.lock().unwrap().take().ok_or_else(busy)?;
        session.control.begin();
        Ok((session, harness))
    }

    fn prompt(&self, session: &Opened, harness: AgentHarness, params: &Value) -> Reply {
        // Also after a panic, the session can go on.
        let mut harness = PutBack(Some(harness), &session.harness);
        let harness = harness.0.as_mut().expect("just put in");
        let view = &session.view;
        let id = view.id();
        {
            let mut state = view.state.lock().unwrap();
            state.plan = harness.plan.lock().unwrap().clone();
            state.running.clear();
            state.text = false;
        }
        let (line, images) = read_prompt(&params["prompt"], &view.root);
        let sink = Sink {
            view,
            plan: harness.plan.clone(),
            usage: harness.usage_now.clone(),
        };
        let command = line.trim();
        let argument = |name: &str| {
            let arg = command.strip_prefix(name)?;
            (arg.is_empty() || arg.starts_with(char::is_whitespace)).then_some(arg)
        };
        let (memory, limit) = (argument("/memory"), argument("/limit"));
        let thinking = argument("/thinking");
        let (rewind, rename) = (argument("/rewind"), argument("/rename"));
        let (export, usage) = (argument("/export"), argument("/usage"));
        let (compact, folder) = (argument("/compact"), argument("/add-dir"));
        let own = memory.is_some()
            || rewind.is_some()
            || rename.is_some()
            || export.is_some()
            || usage.is_some()
            || limit.is_some()
            || thinking.is_some()
            || compact.is_some()
            || folder.is_some()
            || matches!(command, "/undo" | "/redo" | "/fork" | "/tokens" | "/agents");
        let result = match command {
            _ if own => {
                let turn = harness.control.run();
                let _turn = crate::turn::join(Some(turn.signal.clone()));
                harness.was_stopped = false;
                let said = match command {
                    _ if memory.is_some() => {
                        crate::session_commands::memory(&harness.memory, memory.unwrap_or_default())
                    }
                    _ if usage.is_some() => crate::usage::command(usage.unwrap_or_default())
                        .map(|said| fenced(&said, "")),
                    _ if limit.is_some() => {
                        crate::session_commands::limit(harness, limit.unwrap_or_default().trim())
                    }
                    _ if folder.is_some() => {
                        crate::session_commands::add_folder(harness, folder.unwrap_or_default())
                    }
                    _ if thinking.is_some() => {
                        let level = thinking.unwrap_or_default().trim();
                        let said = crate::session_commands::thinking(harness, level);
                        let options = config_options(harness, &session.config);
                        self.wire.update(&id, json!({ "sessionUpdate": "config_option_update", "configOptions": options }));
                        said
                    }
                    _ if rewind.is_some() => {
                        let arg = rewind.unwrap_or_default();
                        crate::session_commands::rewind(harness, arg).map(|(said, text)| {
                            view.show_plan(harness);
                            match text {
                                Some(text) => format!(
                                    "{said}\n\nYour editor may still show what came after it. The \
                                     message was:\n\n{}",
                                    fenced(&text, "")
                                ),
                                // A list in the plain text of a terminal.
                                None => fenced(&said, ""),
                            }
                        })
                    }
                    _ if rename.is_some() => {
                        let name = rename.unwrap_or_default().trim();
                        let said = crate::session_commands::rename(harness, name);
                        let title = harness.session.title();
                        self.wire.update(
                            &id,
                            json!({ "sessionUpdate": "session_info_update", "title": title }),
                        );
                        said
                    }
                    _ if export.is_some() => {
                        crate::session_commands::export(harness, export.unwrap_or_default().trim())
                    }
                    "/fork" => crate::session_commands::fork(harness),
                    "/agents" => Ok(fenced(&crate::session_commands::agents(harness), "")),
                    "/tokens" => Ok(fenced(&harness.usage().text(), "")),
                    "/undo" => harness.undo().map(|undone| {
                        let note = undone.note().map(|note| format!(" {note}"));
                        match undone.restored.len() {
                            0 => "Nothing to undo.".to_string(),
                            n => format!(
                                "Took back the changes to {n} file(s).{}",
                                note.unwrap_or_default()
                            ),
                        }
                    }),
                    "/redo" => harness.redo().map(|files| match files.len() {
                        0 => "Nothing to redo.".to_string(),
                        n => format!("Brought back the changes to {n} file(s)."),
                    }),
                    _ => {
                        let focus = compact.map(str::trim).filter(|focus| !focus.is_empty());
                        let sizes = harness.compact_about(0, focus);
                        sizes.map(crate::session_commands::compacted)
                    }
                };
                harness.was_stopped = said.is_err() && turn.signal.is_stopped();
                said.inspect(|said| self.wire.say(&id, "agent_message_chunk", said))
            }
            _ if command.starts_with('/') && is_command(harness, command) => {
                harness.run_command_with(command, images, &sink)
            }
            _ => harness.run_prompt(&line, images, &sink),
        };
        let stopped = harness.was_stopped;
        view.show_usage(&harness.usage());
        if let Err(e) = harness.session.save() {
            eprintln!("warning: this session could not be saved: {e:#}");
        }
        let answer = match result {
            _ if stopped => return Ok(json!({ "stopReason": "cancelled" })),
            Ok(answer) => answer,
            Err(e) => return Err((INTERNAL, format!("{e:#}"))),
        };
        if !own && !view.state.lock().unwrap().text {
            self.wire.say(&id, "agent_message_chunk", &answer);
        }
        use crate::agent::TurnOutcome;
        let reason = match harness.outcome {
            TurnOutcome::StepLimit | TurnOutcome::SpendingLimit => "max_turn_requests",
            _ => "end_turn",
        };
        Ok(json!({ "stopReason": reason }))
    }
}

/// Gives the harness back to its session when dropped.
struct PutBack<'a>(Option<AgentHarness>, &'a Mutex<Option<AgentHarness>>);

impl Drop for PutBack<'_> {
    fn drop(&mut self) {
        *self.1.lock().unwrap_or_else(|e| e.into_inner()) = self.0.take();
    }
}

impl View {
    fn id(&self) -> String {
        self.id.lock().unwrap().clone()
    }

    /// Lets the user choose one of these options, and returns its id. Also ends when the turn is
    /// stopped.
    fn choose(&self, call: &Value, options: &[Value]) -> Option<String> {
        self.ask(json!({ "toolCall": call, "options": options }))?.0
    }

    /// Returns the id of the chosen option, and what the user wrote instead.
    fn ask(&self, mut params: Value) -> Option<(Option<String>, Option<String>)> {
        let (tx, rx) = mpsc::channel();
        let id = self.wire.next_id.fetch_add(1, Ordering::Relaxed);
        self.wire.waiting.lock().unwrap().insert(id, tx);
        params["sessionId"] = json!(self.id());
        self.wire.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/request_permission",
            "params": params,
        }));
        let answer = crate::turn::receive(&rx, None);
        self.wire.waiting.lock().unwrap().remove(&id);
        let answer = answer?;
        let outcome = &answer["outcome"];
        if outcome["outcome"] != "selected" {
            return None;
        }
        let words = answer["_meta"]["kestrel"]["answer"].as_str();
        let words = words.map(str::trim).filter(|words| !words.is_empty());
        let chosen = outcome["optionId"].as_str();
        Some((chosen.map(Into::into), words.map(Into::into)))
    }

    fn update(&self, update: Value) {
        self.wire.update(&self.id(), update);
    }

    fn show_plan(&self, harness: &AgentHarness) {
        let plan = harness.plan.lock().unwrap().clone();
        if !plan.is_empty() {
            self.update(plan_update(&plan));
        }
    }

    /// Shows how full the context is, if that has changed. What fills it is not part of the
    /// protocol, so it is only for the extension of Kestrel.
    fn show_usage(&self, usage: &Usage) {
        let update = json!({
            "sessionUpdate": "usage_update",
            "used": usage.context,
            "size": usage.window,
            "cost": { "amount": usage.cost_usd, "currency": "USD" },
            "_meta": { "kestrel": { "compactAt": usage.compact_at, "parts": usage.parts } },
        });
        let mut state = self.state.lock().unwrap();
        if state.usage != update {
            state.usage = update.clone();
            drop(state);
            self.update(update);
        }
    }

    fn call_started(&self, key: String, by: &str, call: ToolCall) {
        let mut state = self.state.lock().unwrap();
        state.calls += 1;
        let id = format!("call-{}", state.calls);
        state.running.push((key, id.clone(), call.clone()));
        drop(state);
        let title = status::running(std::slice::from_ref(&call));
        let title = if by.is_empty() {
            title
        } else {
            format!("{by}: {title}")
        };
        let mut update = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": title,
            "kind": kind(&call.name),
            "status": "in_progress",
            "rawInput": call.arguments,
        });
        if let Some(path) = self.path(&call) {
            update["locations"] = json!([{ "path": path }]);
        }
        if let Some(content) = self.change(&call) {
            update["content"] = json!([content]);
        }
        self.update(update);
    }

    fn call_ended(&self, key: &str, is_error: bool, preview: &str) {
        let mut state = self.state.lock().unwrap();
        let Some(at) = state.running.iter().position(|(k, _, _)| k == key) else {
            return;
        };
        let (_, id, call) = state.running.remove(at);
        drop(state);
        let mut update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "status": if is_error { "failed" } else { "completed" },
        });
        // A change stays in view.
        if is_error || self.change(&call).is_none() {
            update["content"] = json!([block(preview, "")]);
        }
        self.update(update);
    }

    fn path(&self, call: &ToolCall) -> Option<PathBuf> {
        Some(self.root.join(call.arguments["path"].as_str()?))
    }

    /// The change that a call makes to a file, as far as the call says it.
    fn change(&self, call: &ToolCall) -> Option<Value> {
        let arg = |name: &str| call.arguments[name].as_str();
        let (old, new) = match call.name.as_str() {
            "edit_file" => (arg("old_string").map(str::to_string), arg("new_string")?),
            "write_file" => {
                let path = self.path(call)?;
                let inside = path.canonical().is_ok_and(|p| p.starts_with(&self.root));
                let old = inside
                    .then(|| std::fs::read_to_string(&path).ok())
                    .flatten();
                (old, arg("content")?)
            }
            "apply_patch" => return Some(block(arg("patch")?, "diff")),
            _ => return None,
        };
        let path = self.path(call)?;
        Some(json!({ "type": "diff", "path": path, "oldText": old, "newText": new }))
    }
}

struct Sink<'a> {
    view: &'a View,
    plan: Arc<Mutex<Vec<PlanStep>>>,
    usage: Arc<Mutex<Usage>>,
}

impl EventSink for Sink<'_> {
    fn on_event(&self, event: &HarnessEvent) {
        let view = self.view;
        let say = |kind: &str, text: &str| view.wire.say(&view.id(), kind, text);
        match event {
            HarnessEvent::TextDelta(text) => {
                view.state.lock().unwrap().text = true;
                say("agent_message_chunk", text);
            }
            HarnessEvent::ThinkingDelta(text) => say("agent_thought_chunk", text),
            HarnessEvent::Notice { text } => {
                say("agent_message_chunk", &format!("\n\n_{text}_\n\n"));
            }
            HarnessEvent::ReplyDiscarded => {
                say("agent_message_chunk", "\n\n_(The reply starts again.)_\n\n");
            }
            HarnessEvent::RetryScheduled { reason, .. } => {
                say(
                    "agent_thought_chunk",
                    &format!("\nTrying again: {reason}\n"),
                );
            }
            HarnessEvent::ModelFailover { from, to, reason } => {
                let note = format!("\n\n_({from} failed, so {to} goes on: {reason})_\n\n");
                say("agent_message_chunk", &note);
            }
            HarnessEvent::ToolCallRequested {
                id,
                name,
                arguments,
            } => {
                let usage = self.usage.lock().unwrap().clone();
                view.show_usage(&usage);
                let call = ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                    thought_signature: None,
                };
                view.call_started(id.clone(), "", call);
            }
            HarnessEvent::ToolCallCompleted {
                id,
                is_error,
                preview,
                ..
            } => {
                view.call_ended(id, *is_error, preview);
                let plan = self.plan.lock().unwrap().clone();
                let mut state = view.state.lock().unwrap();
                if state.plan != plan {
                    state.plan = plan.clone();
                    drop(state);
                    view.update(plan_update(&plan));
                }
            }
            HarnessEvent::Subagent { id, role, event } => match event.as_ref() {
                HarnessEvent::ToolCallRequested {
                    id: call_id,
                    name,
                    arguments,
                } => {
                    let call = ToolCall {
                        id: call_id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                        thought_signature: None,
                    };
                    view.call_started(format!("{id}/{call_id}"), role, call);
                }
                HarnessEvent::ToolCallCompleted {
                    id: call_id,
                    is_error,
                    preview,
                    ..
                } => view.call_ended(&format!("{id}/{call_id}"), *is_error, preview),
                _ => {}
            },
            _ => {}
        }
    }
}

/// Asks the user in the editor.
struct Approval(Weak<View>);

impl ApprovalHandler for Approval {
    fn confirm(&self, summary: &str) -> bool {
        self.decide(summary) != ApprovalDecision::Deny
    }

    fn decide(&self, summary: &str) -> ApprovalDecision {
        let Some(view) = self.0.upgrade() else {
            return ApprovalDecision::Deny;
        };
        let category = ChannelApprovalHandler::category_for_summary(summary);
        if view.always_allowed.lock().unwrap().contains(&category) {
            return ApprovalDecision::AllowOnce;
        }
        let shown = crate::policy::visible(summary);
        let title = status::fit(shown.lines().next().unwrap_or_default(), 160);
        let mut call = json!({ "title": title, "status": "pending" });
        // What follows for a file is the change to it, which can name anything.
        let subject = match summary.starts_with("write ") {
            true => summary.lines().next().unwrap_or_default(),
            false => summary,
        };
        let known = {
            let state = view.state.lock().unwrap();
            let named = |call: &ToolCall| {
                let args = ["command", "path", "url"].map(|arg| call.arguments[arg].as_str());
                let mut args = args.into_iter().flatten();
                args.any(|arg| !arg.is_empty() && subject.contains(arg))
            };
            let mut running = state.running.iter().rev();
            let script = |call: &ToolCall| call.name == "code_execute";
            running
                .clone()
                .find(|(_, _, call)| named(call))
                .or_else(|| running.find(|(_, _, call)| script(call)))
                .cloned()
        };
        match &known {
            Some((_, id, known)) => {
                call["toolCallId"] = json!(id);
                call["kind"] = json!(kind(&known.name));
            }
            None => {
                let mut state = view.state.lock().unwrap();
                state.calls += 1;
                call["toolCallId"] = json!(format!("call-{}", state.calls));
                call["kind"] = json!("other");
            }
        }
        // The title may be shortened. The user has to see all of it, unless there is a comparison.
        if known
            .as_ref()
            .is_none_or(|(_, _, call)| view.change(call).is_none())
        {
            call["content"] = json!([block(&shown, "")]);
        }
        let label = ChannelApprovalHandler::always_label(summary);
        let mut options = vec![
            json!({ "optionId": "once", "name": "Allow once", "kind": "allow_once" }),
            json!({
                "optionId": "session",
                "name": format!("Allow {label} in this session"),
                "kind": "allow_always",
            }),
        ];
        if let Some(label) = ChannelApprovalHandler::save_label(summary) {
            options.push(json!({
                "optionId": "project",
                "name": format!("Always allow {label}"),
                "kind": "allow_always",
            }));
        }
        options.push(json!({ "optionId": "no", "name": "Deny", "kind": "reject_once" }));

        let chosen = view.choose(&call, &options);
        let decision = match chosen.as_deref() {
            Some("once") => ApprovalDecision::AllowOnce,
            Some("session") => {
                view.always_allowed.lock().unwrap().insert(category);
                ApprovalDecision::AllowOnce
            }
            Some("project") if options.len() == 4 => ApprovalDecision::AlwaysSave,
            _ => ApprovalDecision::Deny,
        };
        view.update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call["toolCallId"],
            "status": match (decision, known.is_none()) {
                (ApprovalDecision::Deny, _) => "failed",
                (_, true) => "completed",
                _ => "in_progress",
            },
        }));
        decision
    }

    fn can_answer(&self) -> bool {
        true
    }

    fn takes_own_words(&self) -> bool {
        let view = self.0.upgrade();
        view.is_some_and(|view| view.wire.takes_own_words.load(Ordering::Relaxed))
    }

    fn ask(&self, question: &Question) -> Option<String> {
        let view = self.0.upgrade()?;
        let mut call = json!({
            "title": status::fit(question.text.lines().next().unwrap_or_default(), 160),
            "status": "pending",
            "kind": "other",
            "content": [block(&question.text, "")],
        });
        let mut state = view.state.lock().unwrap();
        let known = state.running.iter().rev();
        let known = known
            .filter(|(_, _, call)| call.name == ASK_USER)
            .find(|(_, _, call)| call.arguments["question"] == json!(question.text))
            .map(|(_, id, _)| id.clone());
        call["toolCallId"] = json!(known.unwrap_or_else(|| {
            state.calls += 1;
            format!("call-{}", state.calls)
        }));
        drop(state);
        let options = question.options.iter().enumerate();
        let options = options.map(|(n, option)| {
            json!({ "optionId": n.to_string(), "name": option, "kind": "allow_once" })
        });
        let mut options: Vec<Value> = options.collect();
        options.push(json!({ "optionId": "none", "name": "No answer", "kind": "reject_once" }));
        let mut params = json!({ "toolCall": call, "options": options });
        let takes_own_words = self.takes_own_words();
        if takes_own_words {
            params["_meta"] = json!({ "kestrel": { "takesOwnWords": true } });
        }
        let (chosen, words) = view.ask(params)?;
        if takes_own_words && words.is_some() {
            return words;
        }
        question
            .options
            .get(chosen?.parse::<usize>().ok()?)
            .cloned()
    }
}

fn text<'a>(params: &'a Value, name: &str) -> std::result::Result<&'a str, (i64, String)> {
    let missing = || (INVALID_PARAMS, format!("`{name}` is missing"));
    params[name].as_str().ok_or_else(missing)
}

fn busy() -> (i64, String) {
    let message = "a turn is running in this session: stop it, or wait until it ends";
    (INVALID_REQUEST, message.into())
}

fn modes() -> [(&'static str, &'static str, &'static str); 3] {
    [
        (
            PermissionMode::ReadOnly.as_str(),
            "Read only",
            "Looks at the project and changes nothing",
        ),
        (
            PermissionMode::Interactive.as_str(),
            "Ask first",
            "Asks before it changes files or runs commands",
        ),
        (
            PermissionMode::WorkspaceWrite.as_str(),
            "Work in the project",
            "Changes files in the project and runs commands in a sandbox",
        ),
    ]
}

fn config_options(harness: &AgentHarness, config: &HarnessConfig) -> Value {
    let current = harness.client.spec.canonical_id();
    let mut models = vec![json!({ "value": current, "name": current })];
    let usable = |provider: ProviderKind| has_provider_credentials(provider);
    for item in config.all_models() {
        let value = item.alias.unwrap_or(item.spec);
        if (item.is_custom || usable(item.provider)) && value != current {
            models.push(json!({ "value": value, "name": value, "description": item.notes }));
        }
    }
    let modes = modes().map(|(value, name, description)| {
        json!({ "value": value, "name": name, "description": description })
    });
    let mut options = vec![
        json!({
            "id": "mode", "name": "Mode", "category": "mode", "type": "select",
            "currentValue": harness.policy.mode.as_str(), "options": modes,
        }),
        json!({
            "id": "model", "name": "Model", "category": "model", "type": "select",
            "currentValue": current, "options": models,
        }),
    ];
    let levels = harness.client.thinking_levels();
    if !levels.is_empty() {
        let chosen = harness.config.thinking_level;
        let chosen = chosen.and_then(|level| harness.client.thinking_level(level));
        let mut all = vec![json!({
            "value": "default", "name": "Default", "description": "What your settings say",
        })];
        all.extend(
            levels
                .iter()
                .map(|level| json!({ "value": level, "name": level })),
        );
        options.push(json!({
            "id": "thinking", "name": "Thinking", "category": "thought_level", "type": "select",
            "currentValue": chosen.map_or("default", |level| level.as_str()), "options": all,
        }));
    }
    json!(options)
}

fn is_command(harness: &AgentHarness, line: &str) -> bool {
    let name = line.split_whitespace().next().unwrap_or_default();
    harness.commands.get(name).is_some() || harness.skills.get(name).is_some()
}

fn mcp_server(server: &Value) -> Option<McpServerConfig> {
    let pairs = |name: &str| {
        let pairs = server[name].as_array().into_iter().flatten();
        let pair = |p: &Value| Some((p["name"].as_str()?.into(), p["value"].as_str()?.into()));
        pairs.filter_map(pair).collect()
    };
    let args = server["args"].as_array().into_iter().flatten();
    let config = McpServerConfig {
        name: server["name"].as_str()?.into(),
        command: server["command"].as_str().map(Into::into),
        args: args.filter_map(|a| Some(a.as_str()?.into())).collect(),
        env: pairs("env"),
        url: server["url"].as_str().map(Into::into),
        headers: pairs("headers"),
        ..Default::default()
    };
    // The older kind of HTTP server is not in our capabilities.
    let usable = server["type"] != "sse" && (config.command.is_some() || config.url.is_some());
    usable.then_some(config)
}

/// The folders that an editor wants a session to work in besides the project. It names all of them
/// each time it opens the session.
fn other_folders(params: &Value) -> std::result::Result<Vec<PathBuf>, (i64, String)> {
    let named = match params.get("additionalDirectories") {
        None => return Ok(Vec::new()),
        Some(named) => named.as_array(),
    };
    let full = |name: &Value| {
        let path = PathBuf::from(name.as_str()?);
        path.is_absolute().then_some(path)
    };
    let folders = named.and_then(|named| named.iter().map(full).collect());
    folders.ok_or_else(|| {
        let why = "`additionalDirectories` is not a list of full paths";
        (INVALID_PARAMS, why.to_string())
    })
}

/// The text and the images of a prompt. Files the user refers to are named by their path, and what
/// the editor sends of them comes after the text.
fn read_prompt(blocks: &Value, root: &Path) -> (String, Vec<ContentPart>) {
    let place = |uri: &str| match crate::paths::from_file_url(uri) {
        Some(path) => {
            // The editor may know the folder by another name, such as a link to it.
            let real = path.canonical().unwrap_or_else(|_| path.clone());
            let inside = path.strip_prefix(root).or(real.strip_prefix(root));
            inside.map_or_else(|_| path.slashed(), PathExt::slashed)
        }
        None => uri.to_string(),
    };
    let (mut text, mut files, mut images) = (String::new(), String::new(), Vec::new());
    let mut image = |data: &Value, text: &mut String| match crate::images::check(
        data.as_str().unwrap_or_default(),
    ) {
        Ok((media_type, data_base64)) => images.push(ContentPart::Image {
            media_type: media_type.into(),
            data_base64,
        }),
        Err(why) => text.push_str(&format!("[an image was left out: {why}]")),
    };
    for block in blocks.as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("text") => text.push_str(block["text"].as_str().unwrap_or_default()),
            Some("image") => image(&block["data"], &mut text),
            Some("resource_link") => {
                text.push_str(&format!(
                    "`{}`",
                    place(block["uri"].as_str().unwrap_or_default())
                ));
            }
            Some("resource") => {
                let resource = &block["resource"];
                let place = place(resource["uri"].as_str().unwrap_or_default());
                text.push_str(&format!("`{place}`"));
                if let Some(content) = resource["text"].as_str() {
                    files.push_str(&format!("\n\n{place}:\n{}", fenced(content, "")));
                } else if resource["blob"].is_string() {
                    image(&resource["blob"], &mut text);
                }
            }
            _ => {}
        }
    }
    (text + &files, images)
}

fn plan_update(plan: &[PlanStep]) -> Value {
    let entries: Vec<_> = plan
        .iter()
        .map(|step| {
            let status = match step.status.as_str() {
                "in_progress" => "in_progress",
                "done" | "completed" | "skipped" => "completed",
                _ => "pending",
            };
            json!({ "content": step.title, "priority": "medium", "status": status })
        })
        .collect();
    json!({ "sessionUpdate": "plan", "entries": entries })
}

fn kind(tool: &str) -> &'static str {
    match tool {
        "read_file" | "list_dir" | "repo_map" | "skill_load" | "skill_read_resource" => "read",
        "edit_file" | "write_file" | "apply_patch" => "edit",
        "glob_files" | "grep_search" | "web_search" | "memory_search" => "search",
        "bash" | "task_start" | "code_execute" | "diagnostics" => "execute",
        "web_fetch" => "fetch",
        "task_plan" | "subagent" | "subagents_parallel" => "think",
        _ => "other",
    }
}

/// Text as it is, in an editor that shows Markdown.
fn fenced(text: &str, language: &str) -> String {
    let runs = text.split(|c| c != '`').map(str::len);
    let fence = "`".repeat(runs.max().unwrap_or(0).max(2) + 1);
    format!("{fence}{language}\n{text}\n{fence}")
}

fn block(text: &str, language: &str) -> Value {
    let content = json!({ "type": "text", "text": fenced(text, language) });
    json!({ "type": "content", "content": content })
}

/// Seconds since 1970 as `2026-12-24T18:30:00Z`.
pub(crate) fn iso_time(seconds: u64) -> String {
    let (day, time) = ((seconds / 86_400) as i64, seconds % 86_400);
    // Counted from 1 March of year 0, so that the leap day is the last day of a year.
    let day = day + 719_468;
    let era = day / 146_097;
    let in_era = day % 146_097;
    let year = (in_era - in_era / 1460 + in_era / 36_524 - in_era / 146_096) / 365;
    let in_year = in_era - (365 * year + year / 4 - year / 100);
    let month = (5 * in_year + 2) / 153;
    let date = in_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{date:02}T{:02}:{:02}:{:02}Z",
        time / 3600,
        time / 60 % 60,
        time % 60
    )
}

/// Why a project cannot be opened without a model.
pub fn check_model(model: &str) -> Result<()> {
    anyhow::ensure!(model != NO_MODEL, crate::auth::no_model_message());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_right() {
        assert_eq!(iso_time(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_time(951_827_696), "2000-02-29T12:34:56Z");
        assert_eq!(iso_time(1_798_137_000), "2026-12-24T18:30:00Z");
    }

    #[test]
    fn text_cannot_leave_its_block() {
        assert_eq!(fenced("a", ""), "```\na\n```");
        assert!(fenced("x ````\nrm", "").starts_with("`````\n"));
    }
}
