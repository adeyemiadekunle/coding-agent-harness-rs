use crate::intel::diagnostics::run_workspace_diagnostics;
use crate::intel::repo_map::build_repo_map;
use crate::llm::types::ToolDefinition;
use crate::paths::PathExt;
use crate::policy::{ActionKind, PermissionMode, WorkspacePolicy};
use crate::sandbox::is_secret_env_var;
use crate::sandbox::{self, Access, SandboxMode};
use crate::tools::{truncate_output, Tool, ToolContext, ToolOutput};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// Declarative override or addition for a stdio Language Server (`[[lsp_servers]]` in `harness.toml`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LspServerConfig {
    pub language: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub extensions: Vec<String>,
}

/// Built-in default stdio language server specifications. Servers are ONLY spawned lazily
/// on the first LSP request for a matching file extension (zero cold-start cost).
pub fn builtin_lsp_servers() -> Vec<LspServerConfig> {
    vec![
        LspServerConfig {
            language: "rust".into(),
            command: "rust-analyzer".into(),
            args: vec![],
            extensions: vec!["rs".into()],
        },
        LspServerConfig {
            language: "typescript".into(),
            command: "typescript-language-server".into(),
            args: vec!["--stdio".into()],
            extensions: vec![
                "ts".into(),
                "tsx".into(),
                "js".into(),
                "jsx".into(),
                "mjs".into(),
                "cjs".into(),
            ],
        },
        LspServerConfig {
            language: "python".into(),
            command: "pyright-langserver".into(),
            args: vec!["--stdio".into()],
            extensions: vec!["py".into()],
        },
        LspServerConfig {
            language: "go".into(),
            command: "gopls".into(),
            args: vec![],
            extensions: vec!["go".into()],
        },
        LspServerConfig {
            language: "c".into(),
            command: "clangd".into(),
            args: vec![],
            extensions: vec![
                "c".into(),
                "h".into(),
                "cpp".into(),
                "hpp".into(),
                "cc".into(),
                "cxx".into(),
            ],
        },
    ]
}

/// Checks whether a binary exists on `PATH` (or as a direct executable path).
pub fn binary_exists(cmd: &str) -> bool {
    let p = Path::new(cmd);
    if p.components().count() > 1 {
        return p.is_file();
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(cmd);
            if candidate.is_file() {
                return true;
            }
            #[cfg(windows)]
            {
                let exe = dir.join(format!("{cmd}.exe"));
                if exe.is_file() {
                    return true;
                }
            }
        }
    }
    false
}

/// Returns `(language, command, installed)` status for all configured + built-in LSP servers.
pub fn detect_installed_lsp_servers(custom: &[LspServerConfig]) -> Vec<(String, String, bool)> {
    let mut merged = builtin_lsp_servers();
    for c in custom {
        if let Some(slot) = merged
            .iter_mut()
            .find(|m| m.language.eq_ignore_ascii_case(&c.language))
        {
            let mut updated = c.clone();
            if updated.extensions.is_empty() {
                updated.extensions = slot.extensions.clone();
            }
            *slot = updated;
        } else {
            merged.push(c.clone());
        }
    }
    merged
        .into_iter()
        .map(|s| {
            let ok = binary_exists(&s.command);
            (s.language, s.command, ok)
        })
        .collect()
}

fn percent_encode_path(path_str: &str) -> String {
    let mut out = String::with_capacity(path_str.len());
    for &b in path_str.as_bytes() {
        let safe =
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn percent_decode_path(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 3 <= bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn path_to_file_uri(path: &Path) -> String {
    let canon = path.canonical().unwrap_or_else(|_| path.to_path_buf());
    let s = canon.to_string_lossy().replace('\\', "/");
    let encoded = percent_encode_path(&s);
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

pub fn file_uri_to_rel(uri: &str, workspace_root: &Path) -> String {
    let raw = uri.strip_prefix("file://").unwrap_or(uri);
    let mut decoded = percent_decode_path(raw);
    // `file:///C:/x` names the path `C:/x`.
    if cfg!(windows) && decoded.starts_with('/') && decoded.as_bytes().get(2) == Some(&b':') {
        decoded.remove(0);
    }
    let p = Path::new(&decoded);
    let canon_root = workspace_root
        .canonical()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    p.strip_prefix(&canon_root)
        .or_else(|_| p.strip_prefix(workspace_root))
        .unwrap_or(p)
        .slashed()
}

fn write_lsp_message(stdin: &mpsc::Sender<Vec<u8>>, payload: &Value) -> Result<()> {
    let mut message = Vec::new();
    crate::mcp::write_jsonrpc_message(&mut message, payload, true)?;
    stdin
        .send(message)
        .map_err(|_| anyhow::anyhow!("LSP server exited"))
}

fn read_lsp_message<R: BufRead>(reader: &mut R) -> Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            if let Ok(len) = rest.trim().parse::<usize>() {
                content_length = Some(len);
            }
        } else if let Some(rest) = trimmed.strip_prefix("content-length:") {
            if let Ok(len) = rest.trim().parse::<usize>() {
                content_length = Some(len);
            }
        }
    }

    let len = content_length.unwrap_or(0);
    if len == 0 {
        return Ok(None);
    }
    if len > MAX_MESSAGE_BYTES {
        bail!("LSP message of {len} bytes exceeds the {MAX_MESSAGE_BYTES} byte limit");
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let parsed: Value = serde_json::from_slice(&buf)?;
    Ok(Some(parsed))
}

const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

struct LspSession {
    child: Mutex<Child>,
    stdin: mpsc::Sender<Vec<u8>>,
    next_id: AtomicU64,
    pending: PendingRequests,
    diagnostics_by_uri: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    opened_versions: Mutex<HashMap<String, (i64, String)>>,
    language_id: String,
    timeout: Duration,
    alive: Arc<AtomicBool>,
    _group: crate::process::GroupRegistration,
}

type PendingRequests = Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>;

struct ClearOnDrop(PendingRequests, Arc<AtomicBool>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.1.store(false, Ordering::SeqCst);
        if let Ok(mut pending) = self.0.lock() {
            pending.clear();
        }
    }
}

impl LspSession {
    /// Language servers run project code, such as build scripts and plugins, so they get the same
    /// sandbox as commands. With `only_reads` they cannot change the project either.
    fn start(
        cfg: &LspServerConfig,
        workspace_root: &Path,
        timeout: Duration,
        confined: bool,
        only_reads: bool,
    ) -> Result<Self> {
        let mut cmd = if confined {
            let access = Access {
                writable: !only_reads,
                also_writable: Vec::new(),
                caches: Vec::new(),
                protect_git: true,
                network: false,
                localhost: false,
                private: sandbox::Private::for_command("", false, &Default::default()),
            };
            let args: Vec<&str> = cfg.args.iter().map(String::as_str).collect();
            let mut cmd = sandbox::confined(&cfg.command, &args, workspace_root, &access)?;
            // The usual places for what Go keeps cannot be written to.
            for (name, dir) in [("GOCACHE", "go-build"), ("GOPLSCACHE", "gopls")] {
                if std::env::var_os(name).is_none() {
                    cmd.env(name, sandbox::temp_dir().join("kestrel-lsp").join(dir));
                }
            }
            cmd
        } else {
            let mut cmd = Command::new(&cfg.command);
            cmd.args(&cfg.args);
            cmd
        };
        // Project code has no business with the API keys in our environment.
        for (key, _) in std::env::vars_os() {
            if key.to_str().is_some_and(is_secret_env_var) {
                cmd.env_remove(&key);
            }
        }
        cmd.current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        // A Ctrl-C that only stops the turn must not reach the server.
        crate::process::isolate_process_group(&mut cmd);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed spawning LSP server '{}'", cfg.command))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("LSP server stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("LSP server stdout unavailable"))?;

        // The reader below also answers the server. Neither side may have to wait for the other.
        let stdin = crate::mcp::write_in_background(stdin, || {});
        let pending: PendingRequests = Arc::new(Mutex::new(HashMap::new()));
        let diagnostics_by_uri: Arc<Mutex<HashMap<String, Vec<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let reader_pending = pending.clone();
        let reader_diags = diagnostics_by_uri.clone();
        let reader_stdin = stdin.clone();

        let alive = Arc::new(AtomicBool::new(true));
        let reader_alive = alive.clone();

        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            // Dropping the senders wakes every waiting request once the server is gone.
            let _wake_waiters = ClearOnDrop(reader_pending.clone(), reader_alive);
            while let Ok(Some(msg)) = read_lsp_message(&mut reader) {
                let has_id = msg.get("id").is_some();
                let has_method = msg.get("method").and_then(|v| v.as_str()).is_some();

                if has_id && !has_method {
                    // Response to our request
                    if let Some(id) = msg.get("id").and_then(|v| v.as_u64()) {
                        if let Some(tx) = reader_pending.lock().unwrap().remove(&id) {
                            let _ = tx.send(msg);
                        }
                    }
                } else if has_id && has_method {
                    // Server-to-client request (e.g., workspace/configuration, client/registerCapability):
                    // reply cleanly with null so servers like rust-analyzer never stall.
                    // `workspace/configuration` expects one (null) entry per requested item.
                    let result = match msg.pointer("/params/items").and_then(|i| i.as_array()) {
                        Some(items) if msg["method"] == "workspace/configuration" => {
                            Value::Array(vec![Value::Null; items.len()])
                        }
                        _ => Value::Null,
                    };
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": result
                    });
                    let _ = write_lsp_message(&reader_stdin, &resp);
                } else if let Some(method) = msg.get("method").and_then(|v| v.as_str()) {
                    if method == "textDocument/publishDiagnostics" {
                        if let Some(params) = msg.get("params") {
                            if let (Some(uri), Some(diags)) = (
                                params.get("uri").and_then(|v| v.as_str()),
                                params.get("diagnostics").and_then(|v| v.as_array()),
                            ) {
                                reader_diags
                                    .lock()
                                    .unwrap()
                                    .insert(uri.to_string(), diags.clone());
                            }
                        }
                    }
                }
            }
        });

        let session = Self {
            _group: crate::process::register_group(child.id()),
            child: Mutex::new(child),
            stdin,
            next_id: AtomicU64::new(1),
            pending,
            diagnostics_by_uri,
            opened_versions: Mutex::new(HashMap::new()),
            language_id: cfg.language.clone(),
            timeout,
            alive,
        };

        let root_uri = path_to_file_uri(workspace_root);
        let mut init_params = json!({
            // A server in the sandbox may not see our process, and would think that we are gone.
            "processId": (!confined).then(std::process::id),
            "rootUri": root_uri,
            "capabilities": {
                "textDocument": {
                    "definition": { "linkSupport": true },
                    "references": {},
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                    "publishDiagnostics": {}
                }
            }
        });
        if only_reads && cfg.language.eq_ignore_ascii_case("rust") {
            init_params["initializationOptions"] = json!({
                "cargo": { "buildScripts": { "enable": false } },
                "procMacro": { "enable": false },
                "checkOnSave": false
            });
        }
        let _ = session.request("initialize", init_params)?;
        session.notify("initialized", json!({}))?;
        Ok(session)
    }

    fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        if !self.alive.load(Ordering::SeqCst) {
            self.pending.lock().unwrap().remove(&id);
            bail!("LSP server exited");
        }

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(e) = write_lsp_message(&self.stdin, &payload) {
            self.pending.lock().unwrap().remove(&id);
            return Err(e);
        }

        let resp = match rx.recv_timeout(self.timeout) {
            Ok(v) => v,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!("LSP server exited while handling '{method}'");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending.lock().unwrap().remove(&id);
                bail!("LSP request '{method}' timed out after {:?}", self.timeout);
            }
        };

        if let Some(err) = resp.get("error") {
            bail!("LSP '{method}' error: {err}");
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    fn notify(&self, method: &str, params: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        write_lsp_message(&self.stdin, &payload)
    }

    fn sync_document(&self, path: &Path) -> Result<String> {
        let uri = path_to_file_uri(path);
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed reading file for LSP sync: {}", path.display()))?;
        let mut versions = self.opened_versions.lock().unwrap();
        if let Some((ver, prev_text)) = versions.get_mut(&uri) {
            if *prev_text == text {
                return Ok(uri);
            }
            *ver += 1;
            *prev_text = text.clone();
            let v = *ver;
            drop(versions);
            // Clear stale cached push-diagnostics for the older document version.
            self.diagnostics_by_uri.lock().unwrap().remove(&uri);
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": v },
                    "contentChanges": [{ "text": text }]
                }),
            )?;
        } else {
            versions.insert(uri.clone(), (1, text.clone()));
            drop(versions);
            self.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": self.language_id,
                        "version": 1,
                        "text": text
                    }
                }),
            )?;
        }
        Ok(uri)
    }
}

impl Drop for LspSession {
    fn drop(&mut self) {
        let _ = self.notify("exit", Value::Null);
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Lazy on-demand LSP manager. Constructing `LspManager` spawns zero processes;
/// language servers are launched only on the first LSP query for a matching extension.
#[derive(Clone)]
pub struct LspManager {
    workspace_root: PathBuf,
    configs: Arc<Vec<LspServerConfig>>,
    /// By language, and whether the server can only read.
    sessions: Arc<Mutex<Sessions>>,
    timeout: Duration,
    policy: Option<WorkspacePolicy>,
}

type Sessions = HashMap<(String, bool), Arc<LspSession>>;

impl LspManager {
    pub fn new(workspace_root: PathBuf, custom_servers: Vec<LspServerConfig>) -> Self {
        let mut merged = builtin_lsp_servers();
        for mut c in custom_servers {
            if let Some(slot) = merged
                .iter_mut()
                .find(|m| m.language.eq_ignore_ascii_case(&c.language))
            {
                if c.extensions.is_empty() {
                    c.extensions = slot.extensions.clone();
                }
                *slot = c;
            } else {
                merged.push(c);
            }
        }
        Self {
            workspace_root,
            configs: Arc::new(merged),
            sessions: Arc::default(),
            timeout: Duration::from_secs(15),
            policy: None,
        }
    }

    /// The same servers, for somebody with these permissions.
    pub fn for_policy(&self, policy: &WorkspacePolicy) -> Self {
        Self {
            policy: Some(policy.clone()),
            ..self.clone()
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn config_for_path(&self, path: &Path) -> Option<&LspServerConfig> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())?;
        self.configs
            .iter()
            .find(|c| c.extensions.iter().any(|e| e.eq_ignore_ascii_case(&ext)))
    }

    fn session_for_path(&self, path: &Path) -> Result<Arc<LspSession>> {
        let cfg = self.config_for_path(path).ok_or_else(|| {
            anyhow::anyhow!(
                "no LSP server configured for file extension of '{}'",
                path.display()
            )
        })?;

        let mode = self.policy.as_ref().map(|p| p.mode).unwrap_or_default();
        let only_reads = mode == PermissionMode::ReadOnly;
        let language = cfg.language.to_ascii_lowercase();
        // Held while starting, so parallel queries share one server instead of racing to spawn two.
        let mut sessions = self.sessions.lock().unwrap();
        // One that was started with more permissions will do too.
        for key in [(language.clone(), false), (language.clone(), true)] {
            if key.1 && !only_reads {
                continue;
            }
            match sessions.get(&key) {
                Some(s) if s.alive.load(Ordering::SeqCst) => return Ok(s.clone()),
                Some(_) => drop(sessions.remove(&key)),
                None => {}
            }
        }

        if !binary_exists(&cfg.command) {
            bail!(
                "LSP server '{}' for language '{}' is not installed on PATH",
                cfg.command,
                cfg.language
            );
        }

        let wanted = self
            .policy
            .as_ref()
            .map(|p| p.sandbox_mode)
            .unwrap_or_default();
        let available = sandbox::os_sandbox_available();
        let confined = match wanted {
            _ if only_reads => true,
            SandboxMode::Auto => available,
            SandboxMode::OsEnforced => true,
            SandboxMode::EnvScrub | SandboxMode::None => false,
        };
        if confined && !available {
            bail!(
                "'{}' was not started, because it can run code of the project and there is no sandbox here",
                cfg.command
            );
        }
        if let Some(policy) = self.policy.as_ref().filter(|_| !confined) {
            let command = format!("{} {}", cfg.command, cfg.args.join(" "));
            policy.check_action(&ActionKind::ShellCommand(command.trim().to_string()))?;
        }

        let started = Arc::new(LspSession::start(
            cfg,
            &self.workspace_root,
            self.timeout,
            confined,
            only_reads,
        )?);
        sessions.insert((language, only_reads), started.clone());
        Ok(started)
    }

    pub fn definition(&self, path: &Path, line_1based: u64, col_1based: u64) -> Result<Value> {
        let sess = self.session_for_path(path)?;
        let uri = sess.sync_document(path)?;
        let res = sess.request(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": uri },
                "position": {
                    "line": line_1based.saturating_sub(1),
                    "character": col_1based.saturating_sub(1)
                }
            }),
        )?;
        Ok(format_locations(&res, &self.workspace_root))
    }

    pub fn references(
        &self,
        path: &Path,
        line_1based: u64,
        col_1based: u64,
        include_declaration: bool,
    ) -> Result<Value> {
        let sess = self.session_for_path(path)?;
        let uri = sess.sync_document(path)?;
        let res = sess.request(
            "textDocument/references",
            json!({
                "textDocument": { "uri": uri },
                "position": {
                    "line": line_1based.saturating_sub(1),
                    "character": col_1based.saturating_sub(1)
                },
                "context": { "includeDeclaration": include_declaration }
            }),
        )?;
        Ok(format_locations(&res, &self.workspace_root))
    }

    pub fn hover(&self, path: &Path, line_1based: u64, col_1based: u64) -> Result<String> {
        let sess = self.session_for_path(path)?;
        let uri = sess.sync_document(path)?;
        let res = sess.request(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": uri },
                "position": {
                    "line": line_1based.saturating_sub(1),
                    "character": col_1based.saturating_sub(1)
                }
            }),
        )?;
        Ok(extract_hover_text(&res))
    }

    pub fn document_symbols(&self, path: &Path) -> Result<Value> {
        let sess = self.session_for_path(path)?;
        let uri = sess.sync_document(path)?;
        let res = sess.request(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": uri } }),
        )?;
        Ok(format_symbols(&res, &self.workspace_root))
    }

    pub fn diagnostics(&self, path: &Path) -> Result<Value> {
        let sess = self.session_for_path(path)?;
        let uri = sess.sync_document(path)?;

        // Try LSP 3.17 pull diagnostics first; fall back to cached publishDiagnostics notifications.
        if let Ok(pull) = sess.request(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": uri } }),
        ) {
            if let Some(items) = pull.get("items").and_then(|v| v.as_array()) {
                return Ok(format_diagnostics(items, &uri, &self.workspace_root));
            }
        }

        // Brief wait (up to 300ms) for async publishDiagnostics after didOpen/didChange.
        for _ in 0..6 {
            if let Some(items) = sess.diagnostics_by_uri.lock().unwrap().get(&uri) {
                return Ok(format_diagnostics(items, &uri, &self.workspace_root));
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let items = sess
            .diagnostics_by_uri
            .lock()
            .unwrap()
            .get(&uri)
            .cloned()
            .unwrap_or_default();
        Ok(format_diagnostics(&items, &uri, &self.workspace_root))
    }
}

fn format_locations(val: &Value, root: &Path) -> Value {
    let mut out = Vec::new();
    let push_loc = |item: &Value, out: &mut Vec<Value>| {
        let uri = item
            .get("uri")
            .or_else(|| item.get("targetUri"))
            .and_then(|v| v.as_str());
        let range = item
            .get("range")
            .or_else(|| item.get("targetSelectionRange"))
            .or_else(|| item.get("targetRange"));
        if let (Some(u), Some(r)) = (uri, range) {
            let line = r["start"]["line"].as_u64().unwrap_or(0) + 1;
            let col = r["start"]["character"].as_u64().unwrap_or(0) + 1;
            out.push(json!({
                "path": file_uri_to_rel(u, root),
                "line": line,
                "column": col
            }));
        }
    };
    if let Some(arr) = val.as_array() {
        for item in arr {
            push_loc(item, &mut out);
        }
    } else if val.is_object() {
        push_loc(val, &mut out);
    }
    Value::Array(out)
}

fn extract_hover_text(val: &Value) -> String {
    if val.is_null() {
        return "(no hover info)".into();
    }
    let Some(contents) = val.get("contents") else {
        return "(no hover info)".into();
    };
    if let Some(s) = contents.as_str() {
        return s.to_string();
    }
    if let Some(v) = contents.get("value").and_then(|v| v.as_str()) {
        return v.to_string();
    }
    if let Some(arr) = contents.as_array() {
        let parts: Vec<String> = arr
            .iter()
            .filter_map(|item| {
                item.as_str().map(ToString::to_string).or_else(|| {
                    item.get("value")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string)
                })
            })
            .collect();
        if !parts.is_empty() {
            return parts.join("\n\n");
        }
    }
    contents.to_string()
}

fn format_symbols(val: &Value, root: &Path) -> Value {
    let mut out = Vec::new();
    fn visit(items: &[Value], root: &Path, prefix: &str, out: &mut Vec<Value>) {
        for item in items {
            let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let full = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}::{name}")
            };
            let line = item
                .get("selectionRange")
                .or_else(|| item.get("range"))
                .or_else(|| item.get("location").and_then(|l| l.get("range")))
                .and_then(|r| r["start"]["line"].as_u64())
                .map(|l| l + 1)
                .unwrap_or(1);
            let path = item
                .get("location")
                .and_then(|l| l.get("uri"))
                .and_then(|u| u.as_str())
                .map(|u| file_uri_to_rel(u, root));
            let mut obj = json!({
                "name": full,
                "kind": item.get("kind").cloned().unwrap_or(Value::Null),
                "line": line
            });
            if let Some(p) = path {
                obj["path"] = Value::String(p);
            }
            out.push(obj);
            if let Some(children) = item.get("children").and_then(|v| v.as_array()) {
                visit(children, root, &full, out);
            }
        }
    }
    if let Some(arr) = val.as_array() {
        visit(arr, root, "", &mut out);
    }
    Value::Array(out)
}

fn format_diagnostics(items: &[Value], uri: &str, root: &Path) -> Value {
    let rel = file_uri_to_rel(uri, root);
    let formatted: Vec<Value> = items
        .iter()
        .map(|d| {
            let sev = match d.get("severity").and_then(|v| v.as_u64()) {
                Some(1) => "error",
                Some(2) => "warning",
                Some(3) => "info",
                Some(4) => "hint",
                _ => "unknown",
            };
            let line = d["range"]["start"]["line"].as_u64().unwrap_or(0) + 1;
            let col = d["range"]["start"]["character"].as_u64().unwrap_or(0) + 1;
            json!({
                "path": rel,
                "line": line,
                "column": col,
                "severity": sev,
                "message": d.get("message").and_then(|v| v.as_str()).unwrap_or("")
            })
        })
        .collect();
    Value::Array(formatted)
}

// ============================================================================
// Built-in Deferred LSP Tools (Read-Only, Zero Cold-Start Overhead)
// ============================================================================

pub struct LspDefinitionTool;

impl Tool for LspDefinitionTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "lsp_definition".into(),
            description: "Go to definition of a symbol at a 1-indexed file line & column using a lazy stdio Language Server (falls back gracefully if unavailable).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path" },
                    "line": { "type": "integer", "description": "1-indexed line number" },
                    "column": { "type": "integer", "description": "1-indexed column number (default 1)" }
                },
                "required": ["path", "line"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(raw_path) = args.get("path").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: path");
        };
        let Some(line) = args.get("line").and_then(|v| v.as_u64()) else {
            return ToolOutput::err("missing required argument: line");
        };
        let col = args.get("column").and_then(|v| v.as_u64()).unwrap_or(1);
        let path = match ctx.policy.resolve_workspace_path(raw_path) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e.to_string()),
        };

        match ctx.lsp.for_policy(&ctx.policy).definition(&path, line, col) {
            Ok(locs) => {
                ToolOutput::ok(serde_json::to_string_pretty(&locs).unwrap_or_else(|_| "[]".into()))
            }
            Err(e) => {
                let fallback = build_repo_map(&ctx.policy.canonical_root, None, 400);
                ToolOutput::ok(
                    serde_json::to_string_pretty(&json!({
                        "lsp_available": false,
                        "reason": e.to_string(),
                        "fallback": "repo_map",
                        "repo_map": fallback
                    }))
                    .unwrap_or_else(|_| e.to_string()),
                )
            }
        }
    }
}

pub struct LspReferencesTool;

impl Tool for LspReferencesTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "lsp_references".into(),
            description: "Find all references to a symbol at a 1-indexed file line & column via stdio LSP (falls back gracefully if unavailable).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path" },
                    "line": { "type": "integer", "description": "1-indexed line number" },
                    "column": { "type": "integer", "description": "1-indexed column number (default 1)" },
                    "include_declaration": { "type": "boolean", "description": "Include declaration site (default true)" }
                },
                "required": ["path", "line"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(raw_path) = args.get("path").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: path");
        };
        let Some(line) = args.get("line").and_then(|v| v.as_u64()) else {
            return ToolOutput::err("missing required argument: line");
        };
        let col = args.get("column").and_then(|v| v.as_u64()).unwrap_or(1);
        let incl = args
            .get("include_declaration")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let path = match ctx.policy.resolve_workspace_path(raw_path) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e.to_string()),
        };

        match ctx.lsp.for_policy(&ctx.policy).references(&path, line, col, incl) {
            Ok(locs) => ToolOutput::ok(
                serde_json::to_string_pretty(&locs).unwrap_or_else(|_| "[]".into()),
            ),
            Err(e) => ToolOutput::ok(
                serde_json::to_string_pretty(&json!({
                    "lsp_available": false,
                    "reason": e.to_string(),
                    "hint": "Use `grep_search` or `repo_map` to locate references when no LSP server is installed."
                }))
                .unwrap_or_else(|_| e.to_string()),
            ),
        }
    }
}

pub struct LspHoverTool;

impl Tool for LspHoverTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "lsp_hover".into(),
            description: "Retrieve type signature and documentation hover info for a symbol at a 1-indexed file line & column via stdio LSP.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path" },
                    "line": { "type": "integer", "description": "1-indexed line number" },
                    "column": { "type": "integer", "description": "1-indexed column number (default 1)" }
                },
                "required": ["path", "line"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(raw_path) = args.get("path").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: path");
        };
        let Some(line) = args.get("line").and_then(|v| v.as_u64()) else {
            return ToolOutput::err("missing required argument: line");
        };
        let col = args.get("column").and_then(|v| v.as_u64()).unwrap_or(1);
        let path = match ctx.policy.resolve_workspace_path(raw_path) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e.to_string()),
        };

        match ctx.lsp.for_policy(&ctx.policy).hover(&path, line, col) {
            Ok(txt) => ToolOutput::ok(truncate_output(&txt, 16_000, 200)),
            Err(e) => ToolOutput::ok(
                serde_json::to_string_pretty(&json!({
                    "lsp_available": false,
                    "reason": e.to_string(),
                    "hint": "Use `read_file` to inspect the definition directly."
                }))
                .unwrap_or_else(|_| e.to_string()),
            ),
        }
    }
}

pub struct LspSymbolsTool;

impl Tool for LspSymbolsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "lsp_symbols".into(),
            description: "List hierarchical document symbols (functions, structs, traits, methods) in a file via stdio LSP (falls back to repo_map if unavailable).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path" }
                },
                "required": ["path"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(raw_path) = args.get("path").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: path");
        };
        let path = match ctx.policy.resolve_workspace_path(raw_path) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e.to_string()),
        };

        match ctx.lsp.for_policy(&ctx.policy).document_symbols(&path) {
            Ok(syms) => {
                ToolOutput::ok(serde_json::to_string_pretty(&syms).unwrap_or_else(|_| "[]".into()))
            }
            Err(e) => {
                let fallback = build_repo_map(&ctx.policy.canonical_root, None, 400);
                ToolOutput::ok(
                    serde_json::to_string_pretty(&json!({
                        "lsp_available": false,
                        "reason": e.to_string(),
                        "fallback": "repo_map",
                        "repo_map": fallback
                    }))
                    .unwrap_or_else(|_| e.to_string()),
                )
            }
        }
    }
}

pub struct LspDiagnosticsTool;

impl Tool for LspDiagnosticsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "lsp_diagnostics".into(),
            description: "Fetch live language-server diagnostics (errors/warnings) for a file via stdio LSP (falls back to compiler `diagnostics` tool if unavailable).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path" }
                },
                "required": ["path"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(raw_path) = args.get("path").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: path");
        };
        let path = match ctx.policy.resolve_workspace_path(raw_path) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e.to_string()),
        };

        match ctx.lsp.for_policy(&ctx.policy).diagnostics(&path) {
            Ok(diags) => {
                ToolOutput::ok(serde_json::to_string_pretty(&diags).unwrap_or_else(|_| "[]".into()))
            }
            Err(e) => {
                let fallback = match run_workspace_diagnostics(&ctx.policy, None) {
                    Ok(report) => serde_json::to_value(&report).unwrap_or(Value::Null),
                    Err(err) => Value::String(err.to_string()),
                };
                ToolOutput::ok(
                    serde_json::to_string_pretty(&json!({
                        "lsp_available": false,
                        "reason": e.to_string(),
                        "fallback": "diagnostics",
                        "diagnostics": fallback
                    }))
                    .unwrap_or_else(|_| e.to_string()),
                )
            }
        }
    }
}
