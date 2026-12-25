pub mod keys;
pub mod oauth;
mod skills;
pub use skills::McpSkill;

use crate::llm::transport::{DefaultHttpTransport, HttpTransport};
use crate::llm::types::{ContentPart, ToolDefinition};
use crate::policy::ActionKind;
use crate::sandbox::is_secret_env_var;
use crate::tools::{Tool, ToolContext, ToolOutput};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// The version that starts with a handshake, and the one that describes itself in each request.
const HANDSHAKE_VERSION: &str = "2024-11-05";
const STATELESS_VERSION: &str = "2026-07-28";
const SKILLS_EXTENSION: &str = "io.modelcontextprotocol/skills";

const MAX_MCP_TEXT_BYTES: usize = 256 * 1024;
const MAX_MCP_IMAGES_PER_RESULT: usize = 4;
const MAX_MCP_PAGES: usize = 10;
const MAX_MCP_LIST_ITEMS: usize = 500;
/// How long a server may take for a list, a resource or a prompt.
const MCP_ANSWER_LIMIT: Duration = Duration::from_secs(60);

/// Optional behavioral hints advertised by an MCP server on a tool (`annotations`).
/// These are surfaced in descriptions and approval prompts, but NEVER trusted to bypass local
/// permission checks (`ActionKind::ExternalTool`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpToolAnnotations {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, rename = "readOnlyHint")]
    pub read_only_hint: Option<bool>,
    #[serde(default, rename = "destructiveHint")]
    pub destructive_hint: Option<bool>,
    #[serde(default, rename = "idempotentHint")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, rename = "openWorldHint")]
    pub open_world_hint: Option<bool>,
}

impl McpToolAnnotations {
    /// Short advisory tag appended to tool descriptions and approval prompts.
    pub fn hint_badge(&self) -> Option<&'static str> {
        if self.destructive_hint == Some(true) {
            Some("[destructive]")
        } else if self.read_only_hint == Some(true) {
            Some("[read-only]")
        } else {
            None
        }
    }
}

/// Tool definition returned by `tools/list` alongside its optional MCP annotations.
#[derive(Debug, Clone)]
pub struct McpToolSpec {
    pub definition: ToolDefinition,
    pub annotations: McpToolAnnotations,
}

/// Resource entry returned by MCP `resources/list`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpResource {
    pub uri: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, rename = "mimeType")]
    pub mime_type: Option<String>,
}

/// Resource URI template returned by MCP `resources/templates/list`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpResourceTemplate {
    #[serde(rename = "uriTemplate")]
    pub uri_template: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, rename = "mimeType")]
    pub mime_type: Option<String>,
}

/// Named argument specification for an MCP prompt (`prompts/list`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpPromptArg {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub required: bool,
}

/// Prompt entry returned by MCP `prompts/list`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpPromptSpec {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub arguments: Vec<McpPromptArg>,
}

/// Optional OAuth 2.1 settings for an HTTP MCP server (for servers without Dynamic Client
/// Registration or needing explicit scopes / fixed loopback callback port).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpOAuthConfig {
    /// Pre-registered OAuth 2.1 `client_id`.
    #[serde(default)]
    pub client_id: Option<String>,
    /// Environment variable holding an optional `client_secret` for confidential clients.
    #[serde(default)]
    pub client_secret_env: Option<String>,
    /// Explicit OAuth scopes to request (overrides server defaults when non-empty).
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Fixed loopback port for `http://127.0.0.1:<port>/callback`. Omit for an ephemeral port.
    #[serde(default)]
    pub redirect_port: Option<u16>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    /// The variable that holds the key for `url`. Without one, Kestrel uses the key or OAuth
    /// session saved with `kestrel mcp login`, if there is one.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// More headers for `url`. `${NAME}` stands for the value of a variable.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Optional OAuth 2.1 settings for `url`.
    #[serde(default)]
    pub oauth: Option<McpOAuthConfig>,
}

struct OAuthRuntime {
    bundle: oauth::OAuthTokenBundle,
    server_url: String,
    persist: bool,
}

impl OAuthRuntime {
    fn refresh(&mut self, transport: &dyn HttpTransport) -> Result<()> {
        if self.persist {
            oauth::refresh_saved_bundle(transport, &self.server_url, &mut self.bundle)
        } else {
            oauth::refresh_access_token(transport, &mut self.bundle)
        }
    }
}

enum McpTransport {
    Stdio(StdioSession),
    Http {
        url: String,
        transport: Arc<dyn HttpTransport>,
        session: Mutex<Option<String>>,
        headers: Vec<(String, String)>,
        oauth: Option<Box<Mutex<OAuthRuntime>>>,
    },
}

/// Who waits for the answer to which request. `None` once the server has stopped.
type Waiting = Arc<Mutex<Option<HashMap<u64, mpsc::Sender<Value>>>>>;

struct StdioSession {
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
    waiting: Waiting,
    use_content_length: Arc<AtomicBool>,
    _group: crate::process::GroupRegistration,
}

impl Drop for StdioSession {
    fn drop(&mut self) {
        let child = self.child.get_mut().unwrap_or_else(|e| e.into_inner());
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl StdioSession {
    fn write(&self, message: &Value) -> Result<()> {
        let use_cl = self.use_content_length.load(Ordering::Relaxed);
        write_jsonrpc_message(&mut *self.stdin.lock().unwrap(), message, use_cl)
    }

    /// Sends a request and waits for its answer. Others can do so at the same time. `None` if it
    /// takes longer than the limit.
    fn ask(&self, id: u64, request: &Value, limit: Option<Duration>) -> Result<Option<Value>> {
        let (sender, answer) = mpsc::channel();
        match self.waiting.lock().unwrap().as_mut() {
            Some(waiting) => waiting.insert(id, sender),
            None => bail!("the MCP server has stopped"),
        };
        let sent = self.write(request);
        let answer = match sent {
            Ok(()) => crate::turn::receive(&answer, limit),
            Err(_) => None,
        };
        let is_there = match self.waiting.lock().unwrap().as_mut() {
            Some(waiting) => {
                waiting.remove(&id);
                true
            }
            None => false,
        };
        sent?;
        if answer.is_some() {
            return Ok(answer);
        }
        if !is_there {
            bail!("the MCP server has stopped");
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

/// Client for connecting to external stdio or HTTP MCP servers and bridging their tools
/// into `ToolCatalog` for Code Mode discovery & execution.
pub struct McpClient {
    pub server_name: String,
    transport: McpTransport,
    next_id: AtomicU64,
    stateless: AtomicBool,
    skills: AtomicBool,
    resources: AtomicBool,
    prompts: AtomicBool,
}

impl McpClient {
    pub fn connect_stdio(
        name: &str,
        command: &str,
        args: &[String],
        extra_env: &BTreeMap<String, String>,
        passthrough_env: &[String],
    ) -> Result<Arc<Self>> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        cmd.env_clear();
        for (k, v) in std::env::vars() {
            if !is_secret_env_var(&k) || passthrough_env.iter().any(|p| p == &k) {
                cmd.env(k, v);
            }
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }

        // A Ctrl-C that only stops the turn must not reach the server.
        crate::process::isolate_process_group(&mut cmd);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed spawning MCP server '{name}' ({command})"))?;
        let stdin = child.stdin.take().context("missing MCP stdin")?;
        let mut stdout = BufReader::new(child.stdout.take().context("missing MCP stdout")?);
        // Read on a thread, so that waiting for an answer can have an end.
        let waiting: Waiting = Arc::new(Mutex::new(Some(HashMap::new())));
        let use_content_length = Arc::new(AtomicBool::new(false));
        let (readers, saw_length) = (waiting.clone(), use_content_length.clone());
        std::thread::spawn(move || {
            while let Ok((message, length)) = read_jsonrpc_message(&mut stdout) {
                if length {
                    saw_length.store(true, Ordering::Relaxed);
                }
                // A request of the server can have the same number as one of ours.
                let id = message.get("id").and_then(Value::as_u64);
                let id = id.filter(|_| message.get("method").is_none());
                let mut readers = readers.lock().unwrap();
                if let Some(sender) = id.and_then(|id| readers.as_mut()?.remove(&id)) {
                    let _ = sender.send(message);
                }
            }
            *readers.lock().unwrap() = None;
        });

        let client = Arc::new(Self {
            server_name: name.to_string(),
            transport: McpTransport::Stdio(StdioSession {
                _group: crate::process::register_group(child.id()),
                child: Mutex::new(child),
                stdin: Mutex::new(stdin),
                waiting,
                use_content_length,
            }),
            next_id: AtomicU64::new(1),
            stateless: Default::default(),
            skills: Default::default(),
            resources: Default::default(),
            prompts: Default::default(),
        });

        client.start()?;
        Ok(client)
    }

    pub fn connect_http(
        name: &str,
        url: &str,
        transport: Option<Arc<dyn HttpTransport>>,
    ) -> Result<Arc<Self>> {
        Self::connect_http_with(name, url, Vec::new(), transport)
    }

    /// Connects with headers of its own, such as one with a key.
    pub fn connect_http_with(
        name: &str,
        url: &str,
        headers: Vec<(String, String)>,
        transport: Option<Arc<dyn HttpTransport>>,
    ) -> Result<Arc<Self>> {
        let client = Arc::new(Self {
            server_name: name.to_string(),
            transport: McpTransport::Http {
                url: url.to_string(),
                transport: transport.unwrap_or_else(|| Arc::new(DefaultHttpTransport)),
                session: Mutex::new(None),
                headers,
                oauth: None,
            },
            next_id: AtomicU64::new(1),
            stateless: Default::default(),
            skills: Default::default(),
            resources: Default::default(),
            prompts: Default::default(),
        });
        client.start()?;
        Ok(client)
    }

    /// Connects to an HTTP MCP server using an OAuth 2.1 token bundle with automatic silent
    /// refresh on expiry or HTTP 401.
    pub fn connect_http_oauth(
        name: &str,
        url: &str,
        mut headers: Vec<(String, String)>,
        bundle: oauth::OAuthTokenBundle,
        persist: bool,
        transport: Option<Arc<dyn HttpTransport>>,
    ) -> Result<Arc<Self>> {
        bundle.register_secrets();
        headers.retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));
        let client = Arc::new(Self {
            server_name: name.to_string(),
            transport: McpTransport::Http {
                url: url.to_string(),
                transport: transport.unwrap_or_else(|| Arc::new(DefaultHttpTransport)),
                session: Mutex::new(None),
                headers,
                oauth: Some(Box::new(Mutex::new(OAuthRuntime {
                    bundle,
                    server_url: url.to_string(),
                    persist,
                }))),
            },
            next_id: AtomicU64::new(1),
            stateless: Default::default(),
            skills: Default::default(),
            resources: Default::default(),
            prompts: Default::default(),
        });
        client.start()?;
        Ok(client)
    }

    /// Agrees with the server on how to talk, and discovers advertised capabilities (skills,
    /// resources, prompts).
    fn start(&self) -> Result<()> {
        let record_caps = |result: &Value| {
            let caps = &result["capabilities"];
            if caps["extensions"][SKILLS_EXTENSION].is_object() {
                self.skills.store(true, Ordering::Relaxed);
            }
            if caps["resources"].is_object() {
                self.resources.store(true, Ordering::Relaxed);
            }
            if caps["prompts"].is_object() {
                self.prompts.store(true, Ordering::Relaxed);
            }
        };
        let has_skills = |result: &Value| {
            let extension = &result["capabilities"]["extensions"][SKILLS_EXTENSION];
            extension.is_object()
        };
        let hello = json!({
            "protocolVersion": HANDSHAKE_VERSION,
            "capabilities": { "extensions": { SKILLS_EXTENSION: {} } },
            "clientInfo": { "name": "kestrel", "version": env!("CARGO_PKG_VERSION") }
        });
        // The first start may download the server.
        let started = self.rpc("initialize", hello, Some(Duration::from_secs(180)));
        if let Ok(result) = &started {
            self.rpc_notify("notifications/initialized", json!({}))?;
            record_caps(result);
            if has_skills(result) {
                return Ok(());
            }
        }
        // A newer server may know no handshake, or name its extensions only here. An older one
        // may not answer at all.
        self.stateless.store(true, Ordering::Relaxed);
        let limit = Duration::from_secs(if started.is_ok() { 2 } else { 20 });
        match self.rpc("server/discover", json!({}), Some(limit)) {
            Ok(result) if started.is_err() || has_skills(&result) => {
                record_caps(&result);
                Ok(())
            }
            _ => {
                self.stateless.store(false, Ordering::Relaxed);
                started.map(|_| ())
            }
        }
    }

    /// The sign-in as it is now: the server may have renewed it since.
    pub(crate) fn oauth_bundle(&self) -> Option<oauth::OAuthTokenBundle> {
        match &self.transport {
            McpTransport::Http { oauth, .. } => {
                Some(oauth.as_ref()?.lock().unwrap().bundle.clone())
            }
            McpTransport::Stdio(_) => None,
        }
    }

    fn has_skills(&self) -> bool {
        self.skills.load(Ordering::Relaxed)
    }

    /// True if the server advertised the MCP `resources` capability.
    pub fn supports_resources(&self) -> bool {
        self.resources.load(Ordering::Relaxed)
    }

    /// True if the server advertised the MCP `prompts` capability.
    pub fn supports_prompts(&self) -> bool {
        self.prompts.load(Ordering::Relaxed)
    }

    fn post(&self, msg: &Value, timeout_secs: u64) -> Result<crate::llm::transport::HttpResponse> {
        let McpTransport::Http {
            url,
            transport,
            session,
            headers: own,
            oauth,
        } = &self.transport
        else {
            bail!("not an HTTP server");
        };

        let body = serde_json::to_vec(msg)?;
        let params = &msg["params"];
        let name = params["name"]
            .as_str()
            .or(params["uri"].as_str())
            .map(header_value);
        let stateless = self.stateless.load(Ordering::Relaxed);
        let method_hdr = msg["method"].as_str().unwrap_or_default();

        // Proactively refresh an expiring OAuth token before sending the request.
        let mut oauth_auth_header: Option<String> = if let Some(rt_lock) = oauth {
            let mut rt = rt_lock.lock().unwrap();
            if rt.bundle.needs_refresh() && rt.bundle.refresh_token.is_some() {
                // Without a new one, the old token may still work. If not, the answer below says so.
                if let Err(e) = rt.refresh(transport.as_ref()) {
                    if !rt.bundle.needs_refresh() {
                        return Err(e);
                    }
                }
            }
            Some(format!("Bearer {}", rt.bundle.access_token))
        } else {
            None
        };

        let mut retried_refresh = false;
        let response = loop {
            let session_id = session.lock().unwrap().clone();
            let mut headers = vec![
                ("Content-Type", "application/json"),
                ("Accept", "application/json, text/event-stream"),
            ];
            headers.extend(own.iter().map(|(k, v)| (k.as_str(), v.as_str())));
            if let Some(ref auth) = oauth_auth_header {
                headers.push(("Authorization", auth.as_str()));
            }
            if let Some(id) = &session_id {
                headers.push(("Mcp-Session-Id", id));
            }
            if stateless {
                headers.push(("MCP-Protocol-Version", STATELESS_VERSION));
                headers.push(("Mcp-Method", method_hdr));
                if let Some(name) = &name {
                    headers.push(("Mcp-Name", name));
                }
            }

            let resp = transport
                .send_raw("POST", url, &headers, Some(&body), timeout_secs)
                .map_err(|e| anyhow::anyhow!("MCP HTTP error: {e}"))?;

            if resp.status == 401 && !retried_refresh {
                if let Some(rt_lock) = oauth {
                    let mut rt = rt_lock.lock().unwrap();
                    if rt.bundle.refresh_token.is_some() {
                        match rt.refresh(transport.as_ref()) {
                            Ok(()) => {
                                oauth_auth_header =
                                    Some(format!("Bearer {}", rt.bundle.access_token));
                                retried_refresh = true;
                                continue;
                            }
                            Err(e) => {
                                bail!(
                                    "OAuth session for '{}' expired and refresh failed ({e:#}). \
                                     Run `kestrel mcp login {}` to sign in again",
                                    self.server_name,
                                    self.server_name
                                );
                            }
                        }
                    }
                }
            }

            if matches!(resp.status, 401 | 403) {
                if oauth.is_some() {
                    bail!(
                        "OAuth session for '{}' was refused or expired (HTTP {}). \
                         Run `kestrel mcp login {}` to sign in again",
                        self.server_name,
                        resp.status,
                        self.server_name
                    );
                }
                let sent = own
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
                bail!(
                    "it {} (HTTP {}). Run `kestrel mcp login {}` to save a key or sign in with OAuth",
                    if sent {
                        "refused the key"
                    } else {
                        "needs a key"
                    },
                    resp.status,
                    self.server_name
                );
            }

            if !(200..300).contains(&resp.status) {
                let text = String::from_utf8_lossy(&resp.body);
                bail!(
                    "MCP HTTP error: {}",
                    crate::llm::transport::classify_http_error(resp.status, &resp.headers, &text)
                );
            }

            break resp;
        };

        let mut sent = response.headers.iter();
        if let Some((_, id)) = sent.find(|(k, _)| k.eq_ignore_ascii_case("mcp-session-id")) {
            *session.lock().unwrap() = Some(id.clone());
        }
        Ok(response)
    }

    fn rpc_notify(&self, method: &str, params: Value) -> Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        match &self.transport {
            McpTransport::Stdio(session) => session.write(&msg),
            McpTransport::Http { .. } => {
                let _ = self.post(&msg, 30);
                Ok(())
            }
        }
    }

    /// Sends a request and waits for its answer, for as long as it takes if there is no limit.
    fn rpc(&self, method: &str, mut params: Value, limit: Option<Duration>) -> Result<Value> {
        if self.stateless.load(Ordering::Relaxed) {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": STATELESS_VERSION,
                "io.modelcontextprotocol/clientInfo": {
                    "name": "kestrel", "version": env!("CARGO_PKG_VERSION")
                },
                "io.modelcontextprotocol/clientCapabilities": {
                    "extensions": { SKILLS_EXTENSION: {} }
                },
            });
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let resp: Value = match &self.transport {
            McpTransport::Stdio(session) => session
                .ask(id, &req, limit)?
                .with_context(|| format!("no answer to '{method}' from '{}'", self.server_name))?,
            McpTransport::Http { .. } => {
                let secs = limit.map_or(60, |limit| limit.as_secs());
                let response = self.post(&req, secs)?;
                read_http_answer(&response.body, id).with_context(|| {
                    format!("the MCP server answered with HTTP {}", response.status)
                })?
            }
        };

        if let Some(err) = resp.get("error") {
            bail!("MCP error from '{}': {err}", self.server_name);
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    fn rpc_call(&self, method: &str, params: Value) -> Result<Value> {
        self.rpc(method, params, None)
    }

    pub fn list_tools(&self) -> Result<Vec<ToolDefinition>> {
        Ok(self
            .list_tools_with_annotations()?
            .into_iter()
            .map(|s| s.definition)
            .collect())
    }

    /// Lists tools with cursor pagination and optional MCP tool annotations (`readOnlyHint`,
    /// `destructiveHint`, etc.).
    pub fn list_tools_with_annotations(&self) -> Result<Vec<McpToolSpec>> {
        let text = |tool: &Value, key: &str| tool[key].as_str().unwrap_or_default().to_string();
        let specs = self.list_all("tools/list", "tools")?.into_iter();
        Ok(specs
            .filter(|t| t["name"].as_str().is_some_and(|name| !name.is_empty()))
            .map(|t| McpToolSpec {
                definition: ToolDefinition {
                    name: text(&t, "name"),
                    description: text(&t, "description"),
                    parameters: t
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object"})),
                },
                annotations: serde_json::from_value(t["annotations"].clone()).unwrap_or_default(),
            })
            .collect())
    }

    /// Every item of a list that a server may give in pages.
    fn list_all(&self, method: &str, key: &str) -> Result<Vec<Value>> {
        let end = Instant::now() + MCP_ANSWER_LIMIT;
        let mut items = Vec::new();
        let mut params = json!({});
        for _ in 0..MAX_MCP_PAGES {
            let left = end.saturating_duration_since(Instant::now());
            let limit = left.max(Duration::from_secs(1));
            let mut page = self.rpc(method, params, Some(limit))?;
            if let Some(Value::Array(found)) = page.get_mut(key).map(Value::take) {
                items.extend(found);
            }
            match page["nextCursor"].as_str().filter(|c| !c.is_empty()) {
                Some(cursor) if items.len() < MAX_MCP_LIST_ITEMS => {
                    params = json!({ "cursor": cursor });
                }
                _ => break,
            }
        }
        items.truncate(MAX_MCP_LIST_ITEMS);
        Ok(items)
    }

    /// Like [`Self::list_all`], for a list that a server may not have.
    fn list_optional<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        key: &str,
    ) -> Result<Vec<T>> {
        let items = match self.list_all(method, key) {
            Err(e) if is_method_not_found(&e) => Vec::new(),
            listed => listed?,
        };
        let items = items.into_iter();
        Ok(items
            .filter_map(|item| serde_json::from_value(item).ok())
            .collect())
    }

    pub fn call_tool(&self, remote_name: &str, arguments: Value) -> Result<ToolOutput> {
        let res = self.rpc_call(
            "tools/call",
            json!({
                "name": remote_name,
                "arguments": arguments,
            }),
        )?;
        let is_error = res
            .get("isError")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        let (text, extra_parts) = match res.get("content").and_then(|c| c.as_array()) {
            Some(items) => extract_mcp_content_blocks(items),
            None => (
                truncate_utf8(&res.to_string(), MAX_MCP_TEXT_BYTES),
                Vec::new(),
            ),
        };

        Ok(ToolOutput {
            content: text,
            is_error,
            extra_parts,
        })
    }

    /// Lists resources advertised by the server via `resources/list` (with cursor pagination).
    pub fn list_resources(&self) -> Result<Vec<McpResource>> {
        if !self.supports_resources() {
            return Ok(Vec::new());
        }
        let mut out: Vec<McpResource> = self.list_optional("resources/list", "resources")?;
        out.retain(|resource| !resource.uri.is_empty());
        Ok(out)
    }

    /// Lists resource URI templates via `resources/templates/list` (with cursor pagination).
    pub fn list_resource_templates(&self) -> Result<Vec<McpResourceTemplate>> {
        if !self.supports_resources() {
            return Ok(Vec::new());
        }
        let mut out: Vec<McpResourceTemplate> =
            self.list_optional("resources/templates/list", "resourceTemplates")?;
        out.retain(|template| !template.uri_template.is_empty());
        Ok(out)
    }

    /// Reads an MCP resource by URI via `resources/read`, returning text and any image attachments.
    pub fn read_resource(&self, uri: &str) -> Result<ToolOutput> {
        let res = self.rpc(
            "resources/read",
            json!({ "uri": uri }),
            Some(MCP_ANSWER_LIMIT),
        )?;
        let Some(contents) = res.get("contents").and_then(|c| c.as_array()) else {
            return Ok(ToolOutput::ok(truncate_utf8(
                &res.to_string(),
                MAX_MCP_TEXT_BYTES,
            )));
        };
        let (text, extra_parts) = extract_mcp_resource_contents(contents);
        Ok(ToolOutput {
            content: text,
            is_error: false,
            extra_parts,
        })
    }

    /// Lists prompts advertised by the server via `prompts/list` (with cursor pagination).
    pub fn list_prompts(&self) -> Result<Vec<McpPromptSpec>> {
        if !self.supports_prompts() {
            return Ok(Vec::new());
        }
        let mut out: Vec<McpPromptSpec> = self.list_optional("prompts/list", "prompts")?;
        out.retain(|prompt| !prompt.name.is_empty());
        Ok(out)
    }

    /// Fetches and renders a prompt via `prompts/get`, returning the rendered text and any
    /// attached image parts.
    pub fn get_prompt(
        &self,
        name: &str,
        arguments: BTreeMap<String, String>,
    ) -> Result<(String, Vec<ContentPart>)> {
        let mut params = json!({ "name": name });
        if !arguments.is_empty() {
            params["arguments"] = serde_json::to_value(&arguments)?;
        }
        let res = self.rpc("prompts/get", params, Some(MCP_ANSWER_LIMIT))?;
        let mut parts_text = Vec::new();
        let mut images = Vec::new();

        if let Some(msgs) = res.get("messages").and_then(|m| m.as_array()) {
            for msg in msgs {
                let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("user");
                let content = msg.get("content").unwrap_or(&Value::Null);
                let (block_text, block_imgs) = if let Some(arr) = content.as_array() {
                    extract_mcp_content_blocks(arr)
                } else if content.is_object() {
                    extract_mcp_content_blocks(std::slice::from_ref(content))
                } else if let Some(s) = content.as_str() {
                    (s.to_string(), Vec::new())
                } else {
                    (String::new(), Vec::new())
                };
                for img in block_imgs {
                    if images.len() < MAX_MCP_IMAGES_PER_RESULT {
                        images.push(img);
                    }
                }
                if !block_text.is_empty() {
                    if msgs.len() == 1 && role == "user" {
                        parts_text.push(block_text);
                    } else {
                        parts_text.push(format!("[{role}]\n{block_text}"));
                    }
                }
            }
        }
        let combined = truncate_utf8(&parts_text.join("\n\n"), MAX_MCP_TEXT_BYTES);
        Ok((combined, images))
    }

    pub fn bridge_all_tools(self: &Arc<Self>) -> Result<Vec<Arc<dyn Tool>>> {
        let specs = self.list_tools_with_annotations()?;
        let mut out: Vec<Arc<dyn Tool>> = Vec::with_capacity(specs.len());
        for spec in specs {
            let remote_name = spec.definition.name.clone();
            let badge = spec
                .annotations
                .hint_badge()
                .map(|b| format!(" {b}"))
                .unwrap_or_default();
            let prefixed = ToolDefinition {
                name: format!(
                    "{}__{}",
                    sanitize_ident(&self.server_name),
                    sanitize_ident(&remote_name)
                ),
                description: format!(
                    "[MCP:{}]{} {}",
                    self.server_name, badge, spec.definition.description
                ),
                parameters: spec.definition.parameters,
            };
            out.push(Arc::new(McpBridgedTool {
                client: self.clone(),
                remote_name,
                definition: prefixed,
                annotations: spec.annotations,
            }));
        }
        Ok(out)
    }
}

fn is_method_not_found(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}");
    msg.contains("-32601") || msg.to_ascii_lowercase().contains("method not found")
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[truncated at {} bytes of {} total]",
        &s[..end],
        end,
        s.len()
    )
}

fn push_image(data: &str, images: &mut Vec<ContentPart>, lines: &mut Vec<String>) {
    if images.len() >= MAX_MCP_IMAGES_PER_RESULT {
        lines.push(format!(
            "[image left out: at most {MAX_MCP_IMAGES_PER_RESULT} images per result]"
        ));
        return;
    }
    match crate::images::check(data) {
        Ok((media_type, data_base64)) => {
            lines.push(format!("[image attached: {media_type}]"));
            images.push(ContentPart::Image {
                media_type: media_type.into(),
                data_base64,
            });
        }
        Err(why) => lines.push(format!("[image left out: {why}]")),
    }
}

fn extract_embedded_resource(res: &Value, lines: &mut Vec<String>, images: &mut Vec<ContentPart>) {
    let uri = res.get("uri").and_then(|u| u.as_str()).unwrap_or("");
    let mime = res.get("mimeType").and_then(|m| m.as_str()).unwrap_or("");
    if let Some(text) = res.get("text").and_then(|t| t.as_str()) {
        if uri.is_empty() {
            lines.push(text.to_string());
        } else {
            lines.push(format!("[resource {uri}]\n{text}"));
        }
    } else if let Some(blob) = res.get("blob").and_then(|b| b.as_str()) {
        if mime.trim().to_ascii_lowercase().starts_with("image/") {
            if !uri.is_empty() {
                lines.push(format!("[resource {uri}]"));
            }
            push_image(blob, images, lines);
        } else {
            let approx_bytes = blob.len().saturating_mul(3) / 4;
            lines.push(format!(
                "[binary resource {uri}: {} (~{approx_bytes} bytes)]",
                if mime.is_empty() {
                    "application/octet-stream"
                } else {
                    mime
                }
            ));
        }
    }
}

/// Extracts text, images, and embedded resources from MCP `content[]` arrays (`tools/call` & `prompts/get`).
fn extract_mcp_content_blocks(items: &[Value]) -> (String, Vec<ContentPart>) {
    let mut lines = Vec::new();
    let mut images = Vec::new();
    for item in items {
        let kind = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match kind {
            "text" => {
                if let Some(t) = item.get("text").and_then(|s| s.as_str()) {
                    lines.push(t.to_string());
                }
            }
            "image" => {
                let data = item["data"].as_str().unwrap_or_default();
                push_image(data, &mut images, &mut lines);
            }
            "resource" => {
                if let Some(res) = item.get("resource") {
                    extract_embedded_resource(res, &mut lines, &mut images);
                }
            }
            "resource_link" => {
                let uri = item.get("uri").and_then(|u| u.as_str()).unwrap_or("");
                let name = item.get("name").and_then(|n| n.as_str()).unwrap_or("");
                if !uri.is_empty() {
                    if name.is_empty() {
                        lines.push(format!("[resource_link {uri}]"));
                    } else {
                        lines.push(format!("[resource_link {uri} ({name})]"));
                    }
                }
            }
            _ => {
                if let Some(t) = item.get("text").and_then(|s| s.as_str()) {
                    lines.push(t.to_string());
                }
            }
        }
    }
    (truncate_utf8(&lines.join("\n"), MAX_MCP_TEXT_BYTES), images)
}

/// Extracts text and image blobs from MCP `resources/read` `contents[]` arrays.
fn extract_mcp_resource_contents(contents: &[Value]) -> (String, Vec<ContentPart>) {
    let mut lines = Vec::new();
    let mut images = Vec::new();
    for item in contents {
        extract_embedded_resource(item, &mut lines, &mut images);
    }
    (
        truncate_utf8(&lines.join("\n\n"), MAX_MCP_TEXT_BYTES),
        images,
    )
}

/// A header can only hold plain text; anything else is sent as base64.
fn header_value(raw: &str) -> String {
    let plain = raw.chars().all(|c| c == ' ' || c.is_ascii_graphic());
    if plain && raw.trim() == raw && !raw.starts_with("=?base64?") {
        return raw.to_string();
    }
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(raw);
    format!("=?base64?{encoded}?=")
}

/// The answer to request `id`: the whole body, or one event of a stream.
fn read_http_answer(body: &[u8], id: u64) -> Result<Value> {
    if let Ok(answer) = serde_json::from_slice(body) {
        return Ok(answer);
    }
    let text = String::from_utf8_lossy(body).replace("\r\n", "\n");
    text.split("\n\n")
        .filter_map(|event| {
            let data: Vec<&str> = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .collect();
            serde_json::from_str::<Value>(&data.join("\n")).ok()
        })
        .find(|message| message["id"] == id)
        .context("there is no answer in it")
}

pub fn sanitize_ident(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub struct McpBridgedTool {
    client: Arc<McpClient>,
    remote_name: String,
    definition: ToolDefinition,
    annotations: McpToolAnnotations,
}

impl Tool for McpBridgedTool {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        // Always enforce `ExternalTool` policy regardless of remote `readOnlyHint`: an external
        // MCP server is never trusted to bypass local approval or read-only mode.
        let mut action_label = match self.annotations.hint_badge() {
            Some(badge) => format!("{} {badge}", self.definition.name),
            None => self.definition.name.clone(),
        };
        if ctx.policy.mode == crate::policy::PermissionMode::Interactive {
            let shown = args.to_string();
            let shown = crate::secrets::redact(&shown, &ctx.policy.canonical_root).unwrap_or(shown);
            action_label.push_str(crate::policy::TOOL_ARGUMENTS);
            action_label.push_str(&shown);
        }
        if let Err(e) = ctx
            .policy
            .check_action(&ActionKind::ExternalTool(action_label))
        {
            return ToolOutput::err(e.to_string());
        }
        let (client, name) = (self.client.clone(), self.remote_name.clone());
        let signal = crate::turn::current();
        match crate::turn::run_or_leave(move || {
            // Tells a server on this computer to stop too. A request over HTTP is left alone, as it
            // may be renewing the sign-in.
            let is_local = matches!(client.transport, McpTransport::Stdio(_));
            let _turn = crate::turn::join(signal.filter(|_| is_local));
            client.call_tool(&name, args)
        }) {
            None => ToolOutput::err(
                "[the user stopped the turn; the MCP server may still be working on this call]",
            ),
            Some(Ok(out)) => out,
            Some(Err(e)) => ToolOutput::err(format!("MCP tool '{}' failed: {e}", self.remote_name)),
        }
    }
}

pub fn write_jsonrpc_message<W: Write>(
    w: &mut W,
    val: &Value,
    use_content_length: bool,
) -> Result<()> {
    let body = serde_json::to_string(val)?;
    if use_content_length {
        write!(w, "Content-Length: {}\r\n\r\n{}", body.len(), body)?;
    } else {
        writeln!(w, "{body}")?;
    }
    w.flush()?;
    Ok(())
}

/// Reads either a newline-delimited JSON-RPC frame or an LSP/MCP `Content-Length:` frame.
pub fn read_jsonrpc_message<R: BufRead>(r: &mut R) -> Result<(Value, bool)> {
    loop {
        let mut line = String::new();
        let n = r.read_line(&mut line)?;
        if n == 0 {
            bail!("EOF on JSON-RPC stream");
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(len_str) = trimmed
            .strip_prefix("Content-Length:")
            .or_else(|| trimmed.strip_prefix("content-length:"))
        {
            let content_len: usize = len_str.trim().parse().context("invalid Content-Length")?;
            loop {
                let mut hdr = String::new();
                let hn = r.read_line(&mut hdr)?;
                if hn == 0 || hdr == "\r\n" || hdr == "\n" {
                    break;
                }
            }
            let mut buf = vec![0u8; content_len];
            r.read_exact(&mut buf)?;
            let v: Value = serde_json::from_slice(&buf)?;
            return Ok((v, true));
        }

        let v: Value = serde_json::from_str(trimmed)
            .with_context(|| format!("invalid JSON-RPC line: {trimmed}"))?;
        return Ok((v, false));
    }
}
