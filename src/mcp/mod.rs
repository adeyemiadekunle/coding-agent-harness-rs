pub mod keys;
pub mod oauth;
mod skills;
pub use skills::McpSkill;

use crate::llm::transport::{DefaultHttpTransport, HttpTransport};
use crate::llm::types::ToolDefinition;
use crate::policy::ActionKind;
use crate::sandbox::is_secret_env_var;
use crate::tools::{Tool, ToolContext, ToolOutput};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// The version that starts with a handshake, and the one that describes itself in each request.
const HANDSHAKE_VERSION: &str = "2024-11-05";
const STATELESS_VERSION: &str = "2026-07-28";
const SKILLS_EXTENSION: &str = "io.modelcontextprotocol/skills";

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
    Stdio(Mutex<StdioSession>),
    Http {
        url: String,
        transport: Arc<dyn HttpTransport>,
        session: Mutex<Option<String>>,
        headers: Vec<(String, String)>,
        oauth: Option<Box<Mutex<OAuthRuntime>>>,
    },
}

struct StdioSession {
    child: Child,
    stdin: ChildStdin,
    messages: mpsc::Receiver<Result<(Value, bool)>>,
    use_content_length: bool,
    _group: crate::process::GroupRegistration,
}

impl Drop for StdioSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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
        let (sender, messages) = mpsc::channel();
        std::thread::spawn(move || loop {
            let message = read_jsonrpc_message(&mut stdout);
            let last = message.is_err();
            if sender.send(message).is_err() || last {
                return;
            }
        });

        let client = Arc::new(Self {
            server_name: name.to_string(),
            transport: McpTransport::Stdio(Mutex::new(StdioSession {
                _group: crate::process::register_group(child.id()),
                child,
                stdin,
                messages,
                use_content_length: false,
            })),
            next_id: AtomicU64::new(1),
            stateless: Default::default(),
            skills: Default::default(),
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
        });
        client.start()?;
        Ok(client)
    }

    /// Agrees with the server on how to talk, and finds out whether it has skills.
    fn start(&self) -> Result<()> {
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
            if has_skills(result) {
                self.skills.store(true, Ordering::Relaxed);
                return Ok(());
            }
        }
        // A newer server may know no handshake, or name its extensions only here. An older one
        // may not answer at all.
        self.stateless.store(true, Ordering::Relaxed);
        let limit = Duration::from_secs(if started.is_ok() { 2 } else { 20 });
        match self.rpc("server/discover", json!({}), Some(limit)) {
            Ok(result) if started.is_err() || has_skills(&result) => {
                self.skills.store(has_skills(&result), Ordering::Relaxed);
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
            McpTransport::Stdio(sess) => {
                let mut g = sess.lock().unwrap();
                let use_cl = g.use_content_length;
                write_jsonrpc_message(&mut g.stdin, &msg, use_cl)
            }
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
            McpTransport::Stdio(sess) => {
                let mut g = sess.lock().unwrap();
                let use_cl = g.use_content_length;
                write_jsonrpc_message(&mut g.stdin, &req, use_cl)?;
                let end = limit.map(|limit| Instant::now() + limit);
                loop {
                    let message = match end {
                        None => g.messages.recv().ok(),
                        Some(end) => {
                            let left = end.saturating_duration_since(Instant::now());
                            match g.messages.recv_timeout(left) {
                                Err(mpsc::RecvTimeoutError::Timeout) => {
                                    bail!("no answer to '{method}' from '{}'", self.server_name)
                                }
                                received => received.ok(),
                            }
                        }
                    };
                    let (v, saw_cl) = message.context("the MCP server has stopped")??;
                    if saw_cl {
                        g.use_content_length = true;
                    }
                    if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                        break v;
                    }
                }
            }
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
        let res = self.rpc_call("tools/list", json!({}))?;
        let Some(arr) = res.get("tools").and_then(|t| t.as_array()) else {
            return Ok(Vec::new());
        };
        let mut defs = Vec::with_capacity(arr.len());
        for t in arr {
            let name = t
                .get("name")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            let description = t
                .get("description")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            let parameters = t
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"}));
            if !name.is_empty() {
                defs.push(ToolDefinition {
                    name,
                    description,
                    parameters,
                });
            }
        }
        Ok(defs)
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
        let text = res
            .get("content")
            .and_then(|c| c.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|it| it.get("text").and_then(|s| s.as_str()))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_else(|| res.to_string());

        Ok(ToolOutput {
            content: text,
            is_error,
            extra_parts: Vec::new(),
        })
    }

    pub fn bridge_all_tools(self: &Arc<Self>) -> Result<Vec<Arc<dyn Tool>>> {
        let defs = self.list_tools()?;
        let mut out: Vec<Arc<dyn Tool>> = Vec::with_capacity(defs.len());
        for def in defs {
            let remote_name = def.name.clone();
            let prefixed = ToolDefinition {
                name: format!(
                    "{}__{}",
                    sanitize_ident(&self.server_name),
                    sanitize_ident(&remote_name)
                ),
                description: format!("[MCP:{}] {}", self.server_name, def.description),
                parameters: def.parameters,
            };
            out.push(Arc::new(McpBridgedTool {
                client: self.clone(),
                remote_name,
                definition: prefixed,
            }));
        }
        Ok(out)
    }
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
}

impl Tool for McpBridgedTool {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        if let Err(e) = ctx
            .policy
            .check_action(&ActionKind::ExternalTool(self.definition.name.clone()))
        {
            return ToolOutput::err(e.to_string());
        }
        let (client, name) = (self.client.clone(), self.remote_name.clone());
        match crate::turn::run_or_leave(move || client.call_tool(&name, args)) {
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
