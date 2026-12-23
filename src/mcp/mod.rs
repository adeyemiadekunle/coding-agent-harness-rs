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
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
}

enum McpTransport {
    Stdio(Mutex<StdioSession>),
    Http {
        url: String,
        transport: Arc<dyn HttpTransport>,
    },
}

struct StdioSession {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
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
        let stdout = BufReader::new(child.stdout.take().context("missing MCP stdout")?);

        let client = Arc::new(Self {
            server_name: name.to_string(),
            transport: McpTransport::Stdio(Mutex::new(StdioSession {
                _group: crate::process::register_group(child.id()),
                child,
                stdin,
                stdout,
                use_content_length: false,
            })),
            next_id: AtomicU64::new(1),
        });

        let _init = client.rpc_call(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "kestrel", "version": env!("CARGO_PKG_VERSION") }
            }),
        )?;
        client.rpc_notify("notifications/initialized", json!({}))?;
        Ok(client)
    }

    pub fn connect_http(
        name: &str,
        url: &str,
        transport: Option<Arc<dyn HttpTransport>>,
    ) -> Result<Arc<Self>> {
        let client = Arc::new(Self {
            server_name: name.to_string(),
            transport: McpTransport::Http {
                url: url.to_string(),
                transport: transport.unwrap_or_else(|| Arc::new(DefaultHttpTransport)),
            },
            next_id: AtomicU64::new(1),
        });
        let _init = client.rpc_call(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "kestrel", "version": env!("CARGO_PKG_VERSION") }
            }),
        )?;
        Ok(client)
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
                write_jsonrpc_message(&mut g.stdin, &msg, use_cl)?;
                Ok(())
            }
            McpTransport::Http { url, transport } => {
                let body = serde_json::to_vec(&msg)?;
                let _ = transport.send(
                    "POST",
                    url,
                    &[("Content-Type", "application/json")],
                    Some(&body),
                    30,
                );
                Ok(())
            }
        }
    }

    fn rpc_call(&self, method: &str, params: Value) -> Result<Value> {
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
                loop {
                    let (v, saw_cl) = read_jsonrpc_message(&mut g.stdout)?;
                    if saw_cl {
                        g.use_content_length = true;
                    }
                    if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                        break v;
                    }
                }
            }
            McpTransport::Http { url, transport } => {
                let body = serde_json::to_vec(&req)?;
                let http_resp = transport
                    .send(
                        "POST",
                        url,
                        &[("Content-Type", "application/json")],
                        Some(&body),
                        60,
                    )
                    .map_err(|e| anyhow::anyhow!("MCP HTTP error: {e}"))?;
                serde_json::from_slice(&http_resp.body)?
            }
        };

        if let Some(err) = resp.get("error") {
            bail!("MCP error from '{}': {err}", self.server_name);
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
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

fn sanitize_ident(s: &str) -> String {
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
