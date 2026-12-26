mod ask;
#[doc(hidden)]
pub mod keys;
mod listen;
#[doc(hidden)]
pub mod oauth;
mod skills;
mod stdio;
pub use skills::McpSkill;

use crate::llm::transport::{
    DefaultHttpTransport, HttpResponse, HttpTransport, LlmError, MAX_RAW_BODY as MAX_ANSWER,
};
use crate::llm::types::{ContentPart, ToolDefinition};
use crate::policy::{ActionKind, ApprovalHandler};
use crate::tools::{Tool, ToolContext, ToolOutput};
use anyhow::{bail, Context, Result};
use ask::Inbox;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use stdio::{Launch, StdioServer, StdioSession};

/// The version that starts with a handshake, and the one that describes itself in each request.
const HANDSHAKE_VERSION: &str = "2025-11-25";
/// For a server that takes no newer one, instead of answering with its own.
const FIRST_VERSION: &str = "2024-11-05";
/// The first one that wants to be named in each request over HTTP.
const NAMED_VERSION: &str = "2025-06-18";
const STATELESS_VERSION: &str = "2026-07-28";
const SKILLS_EXTENSION: &str = "io.modelcontextprotocol/skills";

const MAX_MCP_TEXT_BYTES: usize = 256 * 1024;
/// How long a server on the web may say nothing while it works on a tool call.
const WEB_SILENCE_LIMIT: Duration = Duration::from_secs(600);
const MAX_MCP_IMAGES_PER_RESULT: usize = 4;
const MAX_MCP_PAGES: usize = 10;
/// How often a server may ask for more before it does what it was called for.
const MAX_ROUNDS: u32 = 10;
const MAX_MCP_LIST_ITEMS: usize = 500;
/// How long a server may take for a list, a resource or a prompt.
const MCP_ANSWER_LIMIT: Duration = Duration::from_secs(60);

/// Optional behavioral hints advertised by an MCP server on a tool (`annotations`).
/// These are surfaced in descriptions and approval prompts, but NEVER trusted to bypass local
/// permission checks (`ActionKind::ExternalTool`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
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
#[non_exhaustive]
pub struct McpToolSpec {
    pub definition: ToolDefinition,
    pub annotations: McpToolAnnotations,
}

/// Resource entry returned by MCP `resources/list`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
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
#[non_exhaustive]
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
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpPromptArg {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub required: bool,
}

/// Prompt entry returned by MCP `prompts/list`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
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
    /// How many copies of `command` may run at the same time, for a server that can only do one
    /// thing at a time (default 1). Each copy has a memory of its own, so this does not suit a
    /// server that remembers something between calls, such as an open browser.
    #[serde(default)]
    pub copies: Option<usize>,
    /// How long a tool may take, in seconds. Without it, a tool on this computer has no limit, and
    /// one on the web may be silent for 10 minutes.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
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
    Stdio(StdioServer),
    Http {
        url: String,
        transport: Arc<dyn HttpTransport>,
        session: Mutex<Option<String>>,
        headers: Vec<(String, String)>,
        oauth: Option<Box<Mutex<OAuthRuntime>>>,
    },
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
    /// Whether it says when its tools or prompts change.
    tells_changes: AtomicBool,
    /// The version agreed on in the handshake.
    version: Mutex<Option<String>>,
    /// How long a tool may take.
    call_limit: std::sync::OnceLock<Duration>,
    inbox: Arc<Inbox>,
    /// Set once nobody uses this any more.
    gone: crate::turn::StopSignal,
}

impl Drop for McpClient {
    fn drop(&mut self) {
        self.gone.stop();
    }
}

/// An error that the server answered with.
#[derive(Debug)]
struct ServerError {
    server: String,
    error: Value,
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MCP error from '{}': {}", self.server, self.error)
    }
}

impl std::error::Error for ServerError {}

/// Finds the messages of a server in the pieces of a stream. An answer that is no stream has none.
#[derive(Default)]
struct ServerSays {
    /// The bytes since the last whole line.
    rest: Vec<u8>,
    data: String,
    is_too_long: bool,
}

impl ServerSays {
    /// The requests and notifications that these bytes complete.
    fn read(&mut self, chunk: &[u8]) -> Vec<Value> {
        const MOST: usize = 1 << 20;
        let mut found = Vec::new();
        self.rest.extend_from_slice(chunk);
        while let Some(end) = self.rest.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.rest.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                let data = std::mem::take(&mut self.data);
                let is_too_long = std::mem::take(&mut self.is_too_long);
                let message = serde_json::from_str::<Value>(&data);
                let message = message
                    .ok()
                    .filter(|m| !is_too_long && m["method"].is_string());
                found.extend(message);
            } else if let Some(data) = line.strip_prefix("data:") {
                if self.data.len() + data.len() > MOST {
                    self.is_too_long = true;
                } else {
                    self.data.push_str(data);
                    self.data.push('\n');
                }
            }
        }
        // One long line, such as an answer that is no stream.
        if self.rest.len() > MOST {
            self.rest.clear();
            self.is_too_long = true;
        }
        found
    }
}

impl McpClient {
    fn new(server_name: &str, transport: McpTransport, inbox: Arc<Inbox>) -> Self {
        Self {
            server_name: server_name.to_string(),
            transport,
            next_id: AtomicU64::new(1),
            stateless: Default::default(),
            skills: Default::default(),
            resources: Default::default(),
            prompts: Default::default(),
            tells_changes: Default::default(),
            version: Default::default(),
            call_limit: Default::default(),
            inbox,
            gone: Default::default(),
        }
    }

    pub fn connect_stdio(
        name: &str,
        command: &str,
        args: &[String],
        extra_env: &BTreeMap<String, String>,
        passthrough_env: &[String],
    ) -> Result<Arc<Self>> {
        let inbox = Inbox::new(name, false);
        let launch = Launch::new(name, command, args, extra_env, passthrough_env, inbox);
        Self::connect_copies(name, launch, 1)
    }

    fn connect_copies(name: &str, launch: Launch, copies: usize) -> Result<Arc<Self>> {
        let first = Arc::new(launch.start()?);
        let inbox = launch.inbox.clone();
        let transport = McpTransport::Stdio(StdioServer::new(launch, copies, first.clone()));
        let client = Arc::new(Self::new(name, transport, inbox));
        client.start(Some(&first))?;
        client.subscribe(&first)?;
        // An older server may leave the question about its extensions open.
        first.forget_abandoned();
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
        Self::open_http(Inbox::new(name, false), url, headers, None, transport)
    }

    /// Connects to an HTTP MCP server using an OAuth 2.1 token bundle with automatic silent
    /// refresh on expiry or HTTP 401.
    pub fn connect_http_oauth(
        name: &str,
        url: &str,
        headers: Vec<(String, String)>,
        bundle: oauth::OAuthTokenBundle,
        persist: bool,
        transport: Option<Arc<dyn HttpTransport>>,
    ) -> Result<Arc<Self>> {
        let sign_in = Some((bundle, persist));
        Self::open_http(Inbox::new(name, false), url, headers, sign_in, transport)
    }

    /// `sign_in` is a token, and whether a renewed one is saved.
    fn open_http(
        inbox: Arc<Inbox>,
        url: &str,
        mut headers: Vec<(String, String)>,
        sign_in: Option<(oauth::OAuthTokenBundle, bool)>,
        transport: Option<Arc<dyn HttpTransport>>,
    ) -> Result<Arc<Self>> {
        crate::managed::rules().check_mcp_server(url)?;
        let oauth = sign_in.map(|(bundle, persist)| {
            bundle.register_secrets();
            headers.retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));
            Box::new(Mutex::new(OAuthRuntime {
                bundle,
                server_url: url.to_string(),
                persist,
            }))
        });
        let transport = McpTransport::Http {
            url: url.to_string(),
            transport: transport.unwrap_or_else(|| Arc::new(DefaultHttpTransport)),
            session: Mutex::new(None),
            headers,
            oauth,
        };
        let name = inbox.server.clone();
        let client = Arc::new(Self::new(&name, transport, inbox));
        client.start(None)?;
        client.listen();
        Ok(client)
    }

    /// Agrees with the server on how to talk, and discovers advertised capabilities (skills,
    /// resources, prompts).
    fn start(&self, on: Option<&StdioSession>) -> Result<()> {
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
            if caps["tools"]["listChanged"] == true || caps["prompts"]["listChanged"] == true {
                self.tells_changes.store(true, Ordering::Relaxed);
            }
        };
        let has_skills = |result: &Value| {
            let extension = &result["capabilities"]["extensions"][SKILLS_EXTENSION];
            extension.is_object()
        };
        let started = self.shake_hands(on);
        if let Ok(result) = &started {
            record_caps(result);
            if has_skills(result) {
                return Ok(());
            }
        }
        // A newer server may know no handshake, or name its extensions only here. An older one
        // may not answer at all.
        self.stateless.store(true, Ordering::Relaxed);
        let limit = Duration::from_secs(if started.is_ok() { 2 } else { 20 });
        match self.rpc_on(on, "server/discover", json!({}), Some(limit)) {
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

    fn shake_hands(&self, on: Option<&StdioSession>) -> Result<Value> {
        match self.greet(on, HANDSHAKE_VERSION) {
            // It should have answered with a version of its own.
            Err(e) if e.is::<ServerError>() && e.to_string().contains("ersion") => {
                self.greet(on, FIRST_VERSION)
            }
            greeted => greeted,
        }
    }

    fn greet(&self, on: Option<&StdioSession>, version: &str) -> Result<Value> {
        *self.version.lock().unwrap() = None;
        let hello = json!({
            "protocolVersion": version,
            "capabilities": self.inbox.capabilities(),
            "clientInfo": { "name": "kestrel", "version": env!("CARGO_PKG_VERSION") }
        });
        // The first start may download the server.
        let result = self.rpc_on(on, "initialize", hello, Some(Duration::from_secs(180)))?;
        let agreed = result["protocolVersion"].as_str().map(header_value);
        *self.version.lock().unwrap() = agreed;
        let ready = json!({
            "jsonrpc": "2.0", "method": "notifications/initialized", "params": {},
        });
        match on {
            Some(session) => session.write(&ready)?,
            None => {
                let _ = self.post(&ready, 30);
            }
        }
        Ok(result)
    }

    /// Asks a server that needs no handshake to say when its lists change.
    fn subscribe(&self, session: &StdioSession) -> Result<()> {
        let stateless = self.stateless.load(Ordering::Relaxed);
        if stateless && self.tells_changes.load(Ordering::Relaxed) {
            session.write(&self.subscription())?;
        }
        Ok(())
    }

    /// Gets a new copy of the server ready.
    fn prepare(&self, session: &StdioSession) -> Result<()> {
        self.greet_copy(session)?;
        self.subscribe(session)
    }

    fn greet_copy(&self, session: &StdioSession) -> Result<()> {
        match self.shake_hands(Some(session)) {
            // A server that describes itself in each request may know no handshake.
            Err(e) if self.stateless.load(Ordering::Relaxed) && session.is_alive() => {
                if crate::turn::stopped() {
                    return Err(e);
                }
                Ok(())
            }
            shaken => shaken.map(|_| ()),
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

    pub(crate) fn limit_calls(&self, limit: Duration) {
        let _ = self.call_limit.set(limit);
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

    /// What the server says between its answers.
    fn hear(&self, message: &Value) {
        let method = message["method"].as_str().unwrap_or_default();
        if message.get("id").is_none() {
            return self.inbox.notice(method);
        }
        let answer = self.inbox.answer(message);
        // If it does not arrive, the server ends its request by itself.
        let _ = self.post(&answer, 30);
    }

    /// The headers of a request, with a token that is still good.
    fn headers(&self, method: &str, name: Option<&str>) -> Result<Vec<(String, String)>> {
        let McpTransport::Http {
            transport,
            session,
            headers: own,
            oauth,
            ..
        } = &self.transport
        else {
            bail!("not an HTTP server");
        };
        let mut headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            (
                "Accept".into(),
                "application/json, text/event-stream".into(),
            ),
        ];
        headers.extend(own.iter().cloned());
        if let Some(rt_lock) = oauth {
            let mut rt = rt_lock.lock().unwrap();
            // Proactively refresh an expiring OAuth token before sending the request.
            if rt.bundle.needs_refresh() && rt.bundle.refresh_token.is_some() {
                // Without a new one, the old token may still work. If not, the answer says so.
                if let Err(e) = rt.refresh(transport.as_ref()) {
                    if !rt.bundle.needs_refresh() {
                        return Err(e);
                    }
                }
            }
            let token = format!("Bearer {}", rt.bundle.access_token);
            headers.push(("Authorization".into(), token));
        }
        if let Some(id) = session.lock().unwrap().clone() {
            headers.push(("Mcp-Session-Id".into(), id));
        }
        if self.stateless.load(Ordering::Relaxed) {
            headers.push(("MCP-Protocol-Version".into(), STATELESS_VERSION.into()));
            headers.push(("Mcp-Method".into(), method.into()));
            if let Some(name) = name {
                headers.push(("Mcp-Name".into(), header_value(name)));
            }
        } else if let Some(version) = self.version.lock().unwrap().clone() {
            if version.as_str() >= NAMED_VERSION {
                headers.push(("MCP-Protocol-Version".into(), version));
            }
        }
        Ok(headers)
    }

    fn post(&self, msg: &Value, timeout_secs: u64) -> Result<HttpResponse> {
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
        let name = params["name"].as_str().or(params["uri"].as_str());
        let method_hdr = msg["method"].as_str().unwrap_or_default();

        let mut retried_refresh = false;
        let mut has_new_session = false;
        let response = loop {
            let headers = self.headers(method_hdr, name)?;
            let sent_as = |wanted: &str| {
                let mut headers = headers.iter();
                headers.find(|(k, _)| k == wanted).map(|(_, v)| v.clone())
            };
            let session_id = sent_as("Mcp-Session-Id");
            let headers: Vec<(&str, &str)> = headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();

            let mut says = ServerSays::default();
            let mut collected = Vec::new();
            let (status, answered) = transport
                .send_raw_stream(
                    "POST",
                    url,
                    &headers,
                    Some(&body),
                    timeout_secs,
                    &mut |chunk| {
                        if collected.len() + chunk.len() > MAX_ANSWER {
                            let most = MAX_ANSWER >> 20;
                            let why = format!("the answer is larger than {most} MiB");
                            return Err(LlmError::Transport(why));
                        }
                        collected.extend_from_slice(chunk);
                        for message in says.read(chunk) {
                            self.hear(&message);
                        }
                        Ok(())
                    },
                )
                .map_err(|e| anyhow::anyhow!("MCP HTTP error: {e}"))?;
            let resp = HttpResponse {
                status,
                headers: answered,
                body: collected,
            };

            if resp.status == 401 && !retried_refresh {
                if let Some(rt_lock) = oauth {
                    let mut rt = rt_lock.lock().unwrap();
                    if rt.bundle.refresh_token.is_some() {
                        match rt.refresh(transport.as_ref()) {
                            Ok(()) => {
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

            // The server has ended the session, for example because it was started again. It has not
            // looked at the request, so that can be sent once more.
            let is_first = matches!(method_hdr, "initialize" | "notifications/initialized");
            if resp.status == 404 && session_id.is_some() && !has_new_session && !is_first {
                has_new_session = true;
                // Unless another request has just started a new one.
                let is_same = {
                    let mut session = session.lock().unwrap();
                    let is_same = *session == session_id;
                    if is_same {
                        *session = None;
                    }
                    is_same
                };
                if is_same {
                    self.shake_hands(None)
                        .context("the MCP server ended the session, and starts no new one")?;
                }
                continue;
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

    /// Sends a request and waits for its answer, for as long as it takes if there is no limit.
    fn rpc(&self, method: &str, params: Value, limit: Option<Duration>) -> Result<Value> {
        match &self.transport {
            McpTransport::Stdio(server) => {
                let session = server.session(|new| self.prepare(new))?;
                self.rpc_on(Some(&session), method, params, limit)
            }
            McpTransport::Http { .. } => self.rpc_on(None, method, params, limit),
        }
    }

    fn rpc_on(
        &self,
        on: Option<&StdioSession>,
        method: &str,
        mut params: Value,
        limit: Option<Duration>,
    ) -> Result<Value> {
        if self.stateless.load(Ordering::Relaxed) {
            self.describe(&mut params);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let resp: Value = match on {
            Some(session) => session
                .ask(id, &req, limit)?
                .with_context(|| {
                    let secs = limit.map_or(0, |limit| limit.as_secs());
                    format!(
                        "no answer to '{method}' from '{}' within {secs} seconds. It may still be working on it",
                        self.server_name
                    )
                })?,
            None => {
                let secs = limit.unwrap_or(WEB_SILENCE_LIMIT).as_secs();
                let started = Instant::now();
                let response = self.post(&req, secs).map_err(|e| {
                    if started.elapsed().as_secs() + 1 < secs {
                        return e;
                    }
                    e.context("no answer in time. The server may still be working on it")
                })?;
                read_http_answer(&response.body, id).with_context(|| {
                    format!("the MCP server answered with HTTP {}", response.status)
                })?
            }
        };

        if let Some(err) = resp.get("error") {
            return Err(anyhow::Error::new(ServerError {
                server: self.server_name.clone(),
                error: err.clone(),
            }));
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    /// What a request without a handshake has to say about the client.
    fn describe(&self, params: &mut Value) {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": STATELESS_VERSION,
            "io.modelcontextprotocol/clientInfo": {
                "name": "kestrel", "version": env!("CARGO_PKG_VERSION")
            },
            "io.modelcontextprotocol/clientCapabilities": self.inbox.capabilities(),
        });
    }

    /// Like [`Self::rpc`], for a request that the server may only answer once it knows more. It says
    /// what, and gets the same request again with the answers of the user.
    fn rpc_with_questions(
        &self,
        method: &str,
        params: Value,
        limit: Option<Duration>,
    ) -> Result<Value> {
        let mut sent = params.clone();
        let mut opened = Vec::new();
        let mut waits = 0;
        for _ in 0..MAX_ROUNDS {
            let result = match self.rpc(method, sent.clone(), limit) {
                Err(e) if self.has_opened_pages(&e, &mut opened) => continue,
                result => result?,
            };
            if result["resultType"] != "input_required" {
                return Ok(result);
            }
            sent = params.clone();
            if let Some(state) = result.get("requestState") {
                sent["requestState"] = state.clone();
            }
            match result["inputRequests"].as_object() {
                Some(requests) if !requests.is_empty() => {
                    let mut answers = json!({});
                    for (key, request) in requests {
                        let kind = request["method"].as_str().unwrap_or_default();
                        if kind != ask::ELICIT || !self.inbox.may_ask {
                            bail!("the server needs `{kind}`, which Kestrel cannot do here");
                        }
                        answers[key] = self.inbox.ask(&request["params"], &mut opened);
                    }
                    sent["inputResponses"] = answers;
                }
                // It is busy, and wants to be asked again.
                _ => {
                    waits += 1;
                    crate::turn::sleep(Duration::from_millis(250 << waits));
                }
            }
            if crate::turn::stopped() {
                bail!("the user stopped the turn");
            }
        }
        bail!("the server asked for more {MAX_ROUNDS} times and gave no result")
    }

    /// Whether the server only refused because the user has to open pages first, and they now have.
    fn has_opened_pages(&self, error: &anyhow::Error, opened: &mut Vec<String>) -> bool {
        let Some(ServerError { error, .. }) = error.downcast_ref() else {
            return false;
        };
        let pages = error["data"]["elicitations"].as_array();
        let Some(pages) = pages.filter(|_| self.inbox.may_ask) else {
            return false;
        };
        let has_accepted = |page: &Value, opened: &mut Vec<String>| {
            let mut page = page.clone();
            page["mode"] = json!("url");
            // First to open it, then to say when they are done.
            (0..2).all(|_| self.inbox.ask(&page, opened)["action"] == "accept")
        };
        error["code"] == ask::OPEN_FIRST
            && !pages.is_empty()
            && opened.is_empty()
            && pages.iter().all(|page| has_accepted(page, opened))
    }

    fn rpc_call(&self, method: &str, params: Value) -> Result<Value> {
        self.rpc_with_questions(method, params, self.call_limit.get().copied())
    }

    /// Lets the server ask the user something while the result is alive.
    pub(crate) fn listen_for(&self, approval: Arc<dyn ApprovalHandler>) -> impl Sized + Send {
        self.inbox.listen(approval)
    }

    /// Whether the server said that its tools changed since this was last asked.
    pub(crate) fn took_new_tools(&self) -> bool {
        self.inbox.tools_changed.swap(false, Ordering::AcqRel)
    }

    /// The same for its prompts.
    pub(crate) fn took_new_prompts(&self) -> bool {
        self.inbox.prompts_changed.swap(false, Ordering::AcqRel)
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

        let notes = self.inbox.take_notes().into_iter();
        let notes = notes.map(|note| format!("\n[harness: {note}]"));
        Ok(ToolOutput {
            content: text + &notes.collect::<String>(),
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
        let res = self.rpc_with_questions(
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
        let res = self.rpc_with_questions("prompts/get", params, Some(MCP_ANSWER_LIMIT))?;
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
        // A request of the server can have the same number.
        .find(|message| message["id"] == id && message.get("method").is_none())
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

    fn mcp_client(&self) -> Option<&Arc<McpClient>> {
        Some(&self.client)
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
        let listening = client.listen_for(ctx.policy.approval.clone());
        match crate::turn::run_or_leave(move || {
            let _listening = listening;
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
            Some(Err(e)) => {
                ToolOutput::err(format!("MCP tool '{}' failed: {e:#}", self.remote_name))
            }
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

/// A message that is not JSON. The stream goes on after it.
#[derive(Debug, thiserror::Error)]
#[error("this is not valid JSON: {0}")]
pub(crate) struct NotJson(pub String);

/// Reads either a newline-delimited JSON-RPC frame or an LSP/MCP `Content-Length:` frame.
pub fn read_jsonrpc_message<R: BufRead>(r: &mut R) -> Result<(Value, bool)> {
    let parse = |text: &[u8]| {
        serde_json::from_slice(text).map_err(|_| {
            let text = String::from_utf8_lossy(text);
            NotJson(text.trim().chars().take(200).collect())
        })
    };
    loop {
        let mut line = Vec::new();
        if r.read_until(b'\n', &mut line)? == 0 {
            bail!("EOF on JSON-RPC stream");
        }
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        let length = trimmed
            .strip_prefix(b"Content-Length:")
            .or_else(|| trimmed.strip_prefix(b"content-length:"));
        if let Some(length) = length {
            let length: usize = std::str::from_utf8(length)
                .ok()
                .and_then(|length| length.trim().parse().ok())
                .context("invalid Content-Length")?;
            loop {
                let mut header = Vec::new();
                if r.read_until(b'\n', &mut header)? == 0 || header.trim_ascii().is_empty() {
                    break;
                }
            }
            let mut body = vec![0u8; length];
            r.read_exact(&mut body)?;
            return Ok((parse(&body)?, true));
        }
        return Ok((parse(trimmed)?, false));
    }
}

/// Writes messages on a thread of its own, because a program that does not read its input would
/// otherwise hold up whoever writes to it. `failed` is called once the program takes no more.
pub(crate) fn write_in_background(
    mut stdin: std::process::ChildStdin,
    failed: impl FnOnce() + Send + 'static,
) -> std::sync::mpsc::Sender<Vec<u8>> {
    let (sender, messages) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        for message in messages {
            if stdin
                .write_all(&message)
                .and_then(|()| stdin.flush())
                .is_err()
            {
                failed();
                break;
            }
        }
    });
    sender
}
