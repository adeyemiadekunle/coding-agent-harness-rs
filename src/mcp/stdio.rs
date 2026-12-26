//! MCP servers that run on this computer: starting them, talking to them, and replacing one that
//! has stopped or is stuck.

use super::ask::Inbox;
use super::{read_jsonrpc_message, write_in_background, write_jsonrpc_message, NotJson};
use crate::sandbox::is_secret_env_var;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::BufReader;
use std::ops::Deref;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// The most copies of one server that `copies` can ask for.
pub(super) const MAX_COPIES: usize = 8;
/// How long a server may take to say that it is there, after a request nobody waits for any more.
const PING_LIMIT: Duration = Duration::from_secs(5);

/// What it takes to start a server.
pub(super) struct Launch {
    name: String,
    command: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    passthrough_env: Vec<String>,
    pub inbox: Arc<Inbox>,
}

impl Launch {
    pub fn new(
        name: &str,
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        passthrough_env: &[String],
        inbox: Arc<Inbox>,
    ) -> Self {
        Self {
            name: name.into(),
            command: command.into(),
            args: args.to_vec(),
            env: env.clone(),
            passthrough_env: passthrough_env.to_vec(),
            inbox,
        }
    }

    pub fn start(&self) -> Result<StdioSession> {
        let words: Vec<&str> = std::iter::once(&self.command)
            .chain(&self.args)
            .map(String::as_str)
            .collect();
        crate::managed::rules().check_mcp_server(&words.join(" "))?;
        let mut cmd = Command::new(crate::process::to_start(&self.command));
        cmd.args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        cmd.env_clear();
        for (k, v) in std::env::vars() {
            if !is_secret_env_var(&k) || self.passthrough_env.contains(&k) {
                cmd.env(k, v);
            }
        }
        cmd.envs(&self.env);

        // A Ctrl-C that only stops the turn must not reach the server.
        crate::process::isolate_process_group(&mut cmd);
        let mut child = cmd.spawn().with_context(|| {
            let (name, command) = (&self.name, &self.command);
            format!("failed spawning MCP server '{name}' ({command})")
        })?;
        let stdin = child.stdin.take().context("missing MCP stdin")?;
        let mut stdout = BufReader::new(child.stdout.take().context("missing MCP stdout")?);
        // Read on a thread, so that waiting for an answer can have an end.
        let requests = Arc::new(Mutex::new(Some(HashMap::new())));
        let use_content_length = Arc::new(AtomicBool::new(false));
        let stray = Arc::new(Mutex::new(None));
        let closed = requests.clone();
        let stdin = write_in_background(stdin, move || *closed.lock().unwrap() = None);
        let (open, saw_length) = (requests.clone(), use_content_length.clone());
        let first_stray = stray.clone();
        let (inbox, back) = (self.inbox.clone(), stdin.clone());
        std::thread::spawn(move || {
            loop {
                let (message, length) = match read_jsonrpc_message(&mut stdout) {
                    Ok(message) => message,
                    // Such as a banner, which should not be there but does no harm.
                    Err(e) if e.is::<NotJson>() => {
                        let text = e.downcast::<NotJson>().map(|e| e.0).unwrap_or_default();
                        first_stray.lock().unwrap().get_or_insert(text);
                        continue;
                    }
                    Err(_) => break,
                };
                if length {
                    saw_length.store(true, Ordering::Relaxed);
                }
                // A request of the server can have the same number as one of ours.
                if let Some(method) = message["method"].as_str() {
                    match message.get("id") {
                        None => inbox.notice(method),
                        Some(_) => {
                            let (inbox, back) = (inbox.clone(), back.clone());
                            // The user may take a while.
                            std::thread::spawn(move || {
                                let mut bytes = Vec::new();
                                let answer = inbox.answer(&message);
                                if write_jsonrpc_message(&mut bytes, &answer, length).is_ok() {
                                    let _ = back.send(bytes);
                                }
                            });
                        }
                    }
                    continue;
                }
                let id = message.get("id").and_then(Value::as_u64);
                let mut open = open.lock().unwrap();
                if let Some(Request::Waiting(sender)) = id.and_then(|id| open.as_mut()?.remove(&id))
                {
                    let _ = sender.send(message);
                }
            }
            *open.lock().unwrap() = None;
        });
        Ok(StdioSession {
            _group: crate::process::register_group(child.id()),
            child: Mutex::new(child),
            stdin,
            stray,
            requests,
            use_content_length,
            inbox: self.inbox.clone(),
        })
    }
}

/// A request without an answer so far.
enum Request {
    Waiting(mpsc::Sender<Value>),
    /// Nobody waits any more, but the server may still be working on it.
    Abandoned,
}

/// One running copy of a server.
pub(super) struct StdioSession {
    child: Mutex<Child>,
    stdin: mpsc::Sender<Vec<u8>>,
    /// The first line it wrote that is not a message. It may say why the server stopped.
    stray: Arc<Mutex<Option<String>>>,
    /// `None` once the server has stopped.
    requests: Arc<Mutex<Option<HashMap<u64, Request>>>>,
    use_content_length: Arc<AtomicBool>,
    inbox: Arc<Inbox>,
    _group: crate::process::GroupRegistration,
}

impl Drop for StdioSession {
    fn drop(&mut self) {
        let child = self.child.get_mut().unwrap_or_else(|e| e.into_inner());
        // `npx` and the like run the server as a program of their own.
        crate::process::kill_tree(child);
        let _ = child.wait();
    }
}

impl StdioSession {
    pub fn write(&self, message: &Value) -> Result<()> {
        let use_cl = self.use_content_length.load(Ordering::Relaxed);
        let mut bytes = Vec::new();
        write_jsonrpc_message(&mut bytes, message, use_cl)?;
        self.stdin.send(bytes).map_err(|_| self.stopped())
    }

    fn stopped(&self) -> anyhow::Error {
        match self.stray.lock().unwrap().as_ref() {
            Some(said) => anyhow::anyhow!("the MCP server has stopped. It wrote: {said}"),
            None => anyhow::anyhow!("the MCP server has stopped"),
        }
    }

    pub fn is_alive(&self) -> bool {
        self.requests.lock().unwrap().is_some()
    }

    /// No longer expects answers that nobody waits for.
    pub fn forget_abandoned(&self) {
        if let Some(requests) = self.requests.lock().unwrap().as_mut() {
            requests.retain(|_, request| matches!(request, Request::Waiting(_)));
        }
    }

    /// Whether it may be stuck: it owes an answer, and works on nothing that somebody waits for,
    /// which could keep it from answering now.
    fn is_doubtful(&self) -> bool {
        let requests = self.requests.lock().unwrap();
        requests.as_ref().is_some_and(|requests| {
            let mut requests = requests.values();
            requests.len() > 0 && requests.all(|request| matches!(request, Request::Abandoned))
        })
    }

    /// Whether it still answers. A server need not answer a cancelled request, so only this tells
    /// one that is stuck from one that is done.
    fn answers(&self) -> bool {
        // The client counts from 1.
        let id = 0;
        let ping = json!({ "jsonrpc": "2.0", "id": id, "method": "ping" });
        let answered = matches!(self.ask(id, &ping, Some(PING_LIMIT)), Ok(Some(_)));
        if answered {
            self.forget_abandoned();
        }
        answered
    }

    /// Sends a request and waits for its answer. Others can do so at the same time. `None` if it
    /// takes longer than the limit.
    pub fn ask(&self, id: u64, request: &Value, limit: Option<Duration>) -> Result<Option<Value>> {
        let (sender, answer) = mpsc::channel();
        match self.requests.lock().unwrap().as_mut() {
            Some(requests) => requests.insert(id, Request::Waiting(sender)),
            None => return Err(self.stopped()),
        };
        let sent = self.write(request);
        let answer = match sent {
            Ok(()) => {
                // A tool cannot get on while the user thinks about a question of it.
                crate::turn::receive_unless(&answer, limit, || self.inbox.is_asking())
            }
            Err(_) => None,
        };
        if sent.is_ok() && answer.is_some() {
            return Ok(answer);
        }
        let is_there = match self.requests.lock().unwrap().as_mut() {
            Some(requests) => {
                // Unless the answer has just come after all.
                if let Some(request) = requests.get_mut(&id) {
                    *request = Request::Abandoned;
                }
                true
            }
            None => false,
        };
        sent?;
        if !is_there {
            return Err(self.stopped());
        }
        let _ = self.write(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": id, "reason": "nobody waits for the answer any more" },
        }));
        if crate::turn::stopped() {
            bail!("the user stopped the turn");
        }
        Ok(None)
    }
}

/// A place for one copy of the server.
#[derive(Default)]
struct Slot {
    session: Mutex<Option<Arc<StdioSession>>>,
    /// How many requests use it, or wait until it is ready.
    users: AtomicUsize,
}

/// A server and its copies.
pub(super) struct StdioServer {
    launch: Launch,
    copies: usize,
    slots: Mutex<Vec<Arc<Slot>>>,
}

/// A copy of the server, for as long as a request uses it.
pub(super) struct InUse {
    slot: Arc<Slot>,
    session: Option<Arc<StdioSession>>,
}

impl Deref for InUse {
    type Target = StdioSession;

    fn deref(&self) -> &StdioSession {
        self.session.as_ref().expect("set before it is handed out")
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        self.slot.users.fetch_sub(1, Ordering::AcqRel);
    }
}

impl StdioServer {
    pub fn new(launch: Launch, copies: usize, first: Arc<StdioSession>) -> Self {
        let slot = Slot {
            session: Mutex::new(Some(first)),
            users: AtomicUsize::new(0),
        };
        Self {
            launch,
            copies,
            slots: Mutex::new(vec![Arc::new(slot)]),
        }
    }

    /// The copy with the least to do. Starts another one if all are busy and there may be more,
    /// and a new one in place of one that has stopped or is stuck. `prepare` gets those ready.
    pub fn session(&self, prepare: impl Fn(&StdioSession) -> Result<()>) -> Result<InUse> {
        let mut found = self.least_busy();
        // Others who want this copy wait here until it is ready.
        let slot = found.slot.clone();
        let mut current = slot.session.lock().unwrap();
        if crate::turn::stopped() {
            bail!("the user stopped the turn");
        }
        let usable = current.as_ref().is_some_and(|session| {
            session.is_alive() && (!session.is_doubtful() || session.answers())
        });
        if !usable {
            if crate::turn::stopped() {
                bail!("the user stopped the turn");
            }
            // Ends the old one first, which may hold a file or a port that the new one needs.
            *current = None;
            let session = Arc::new(self.launch.start()?);
            prepare(&session).context("the MCP server had to be started again, and failed")?;
            session.forget_abandoned();
            *current = Some(session);
        }
        found.session = current.clone();
        Ok(found)
    }

    fn least_busy(&self) -> InUse {
        let mut slots = self.slots.lock().unwrap();
        let users = |slot: &Arc<Slot>| slot.users.load(Ordering::Acquire);
        let free = slots.iter().min_by_key(|slot| users(slot));
        let slot = match free {
            Some(slot) if users(slot) == 0 || slots.len() >= self.copies => slot.clone(),
            _ => {
                slots.push(Arc::default());
                slots[slots.len() - 1].clone()
            }
        };
        slot.users.fetch_add(1, Ordering::AcqRel);
        InUse {
            slot,
            session: None,
        }
    }
}
