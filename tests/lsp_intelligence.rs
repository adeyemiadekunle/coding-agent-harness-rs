use kestrel::checkpoint::CheckpointManager;
use kestrel::codemode::tool::CodeExecuteTool;
use kestrel::intel::lsp::{LspManager, LspServerConfig};
use kestrel::memory::MemoryStore;
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::tools::{Tool, ToolContext, ToolRegistry};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

const MOCK_LSP_PY: &str = r#"
import sys, json

def read_msg():
    content_len = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode('utf-8', errors='replace').strip()
        if s == '':
            if content_len is not None:
                break
            continue
        if s.lower().startswith('content-length:'):
            content_len = int(s.split(':', 1)[1].strip())
    if not content_len:
        return None
    body = sys.stdin.buffer.read(content_len)
    return json.loads(body.decode('utf-8'))

def write_msg(obj):
    data = json.dumps(obj).encode('utf-8')
    header = f"Content-Length: {len(data)}\r\n\r\n".encode('utf-8')
    sys.stdout.buffer.write(header + data)
    sys.stdout.buffer.flush()

last_uri = None
while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        write_msg({"jsonrpc": "2.0", "id": req_id, "result": {"capabilities": {"definitionProvider": True, "referencesProvider": True, "hoverProvider": True, "documentSymbolProvider": True}}})
    elif method == "textDocument/didOpen":
        last_uri = params["textDocument"]["uri"]
        write_msg({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": last_uri,
                "diagnostics": [{
                    "range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 10}},
                    "severity": 2,
                    "message": "unused variable `x`"
                }]
            }
        })
    elif method == "textDocument/definition":
        uri = params["textDocument"]["uri"]
        write_msg({"jsonrpc": "2.0", "id": req_id, "result": [{"uri": uri, "range": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 14}}}]})
    elif method == "textDocument/references":
        uri = params["textDocument"]["uri"]
        write_msg({"jsonrpc": "2.0", "id": req_id, "result": [
            {"uri": uri, "range": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 14}}},
            {"uri": uri, "range": {"start": {"line": 2, "character": 11}, "end": {"line": 2, "character": 18}}}
        ]})
    elif method == "textDocument/hover":
        write_msg({"jsonrpc": "2.0", "id": req_id, "result": {"contents": {"kind": "markdown", "value": "```rust\npub fn compute(x: i32) -> i32\n```"}}})
    elif method == "textDocument/documentSymbol":
        write_msg({"jsonrpc": "2.0", "id": req_id, "result": [
            {"name": "compute", "kind": 12, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 1}}}
        ]})
    elif method == "textDocument/diagnostic":
        write_msg({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "method not found"}})
    elif method == "shutdown":
        write_msg({"jsonrpc": "2.0", "id": req_id, "result": None})
    elif method == "exit":
        break
"#;

#[test]
fn lazy_lsp_bridge_handles_definition_references_hover_symbols_and_diagnostics() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    let sample_file = src_dir.join("lib.rs");
    std::fs::write(
        &sample_file,
        "pub fn compute(x: i32) -> i32 {\n    let unused = 1;\n    compute(x)\n}\n",
    )
    .unwrap();
    let script_path = tmp.path().join("mock_lsp.py");
    std::fs::write(&script_path, MOCK_LSP_PY).unwrap();

    let custom_lsp = vec![LspServerConfig {
        language: "rust".into(),
        command: "python3".into(),
        args: vec!["-u".into(), script_path.to_string_lossy().to_string()],
        extensions: vec!["rs".into()],
    }];

    // In read-only mode a language server needs a sandbox, which some systems do not have.
    let mode = if kestrel::sandbox::os_sandbox_available() {
        PermissionMode::ReadOnly
    } else {
        PermissionMode::WorkspaceWrite
    };
    let policy = WorkspacePolicy::new(tmp.path().to_path_buf(), mode).unwrap();
    let (_, catalog) = ToolRegistry::with_catalog(true, false, Vec::new());
    let ctx = ToolContext {
        policy,
        checkpoints: Arc::new(CheckpointManager::new()),
        plan: Arc::new(Mutex::new(Vec::new())),
        subagent_runner: None,
        catalog: Some(catalog),
        vm_state: Arc::new(Mutex::new(BTreeMap::new())),
        memory: Arc::new(MemoryStore::with_paths(
            tmp.path().join(".harness/memory.json"),
            None,
        )),
        lsp: Arc::new(LspManager::new(tmp.path().to_path_buf(), custom_lsp)),
        tasks: Arc::new(kestrel::tasks::BackgroundTaskManager::new(
            tmp.path().to_path_buf(),
        )),
        browser: Default::default(),
        model: None,
        skills: Arc::new(kestrel::skills::SkillManager::empty()),
        depth: 0,
        max_depth: 1,
        line_numbers: Default::default(),
        folders: Default::default(),
        gate: Default::default(),
    };

    // Execute all 5 LSP tools inside Code Mode (even under ReadOnly mode!)
    let out = CodeExecuteTool.execute(
        json!({
            "code": r#"
const found = search_tools("lsp definition", 5);
const def = tools.lsp_definition({ path: "src/lib.rs", line: 3, column: 5 });
const refs = tools.lsp_references({ path: "src/lib.rs", line: 1, column: 8 });
const hov = tools.lsp_hover({ path: "src/lib.rs", line: 1, column: 8 });
const syms = tools.lsp_symbols({ path: "src/lib.rs" });
const diags = tools.lsp_diagnostics({ path: "src/lib.rs" });
return { found: found[0].name, def: def.content, refs: refs.content, hov: hov.content, syms: syms.content, diags: diags.content };
"#
        }),
        &ctx,
    );
    assert!(!out.is_error, "LSP Code Mode call failed: {}", out.content);
    assert!(out.content.contains("lsp_definition"));
    assert!(out.content.contains("src/lib.rs"));
    assert!(out.content.contains("pub fn compute(x: i32) -> i32"));
    assert!(out.content.contains("unused variable"));
}

#[test]
fn missing_lsp_binary_degrades_gracefully_with_fallback() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("demo.rs"), "pub fn fallback_fn() {}\n").unwrap();

    let missing_lsp = vec![LspServerConfig {
        language: "rust".into(),
        command: "nonexistent-lsp-server-binary-xyz".into(),
        args: vec![],
        extensions: vec!["rs".into()],
    }];
    let policy = WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::ReadOnly).unwrap();
    let (_, catalog) = ToolRegistry::with_catalog(true, false, Vec::new());
    let ctx = ToolContext {
        policy,
        checkpoints: Arc::new(CheckpointManager::new()),
        plan: Arc::new(Mutex::new(Vec::new())),
        subagent_runner: None,
        catalog: Some(catalog),
        vm_state: Arc::new(Mutex::new(BTreeMap::new())),
        memory: Arc::new(MemoryStore::with_paths(
            tmp.path().join(".harness/memory.json"),
            None,
        )),
        lsp: Arc::new(LspManager::new(tmp.path().to_path_buf(), missing_lsp)),
        tasks: Arc::new(kestrel::tasks::BackgroundTaskManager::new(
            tmp.path().to_path_buf(),
        )),
        browser: Default::default(),
        model: None,
        skills: Arc::new(kestrel::skills::SkillManager::empty()),
        depth: 0,
        max_depth: 1,
        line_numbers: Default::default(),
        folders: Default::default(),
        gate: Default::default(),
    };

    let out = CodeExecuteTool.execute(
        json!({
            "code": r#"
const def = tools.lsp_definition({ path: "demo.rs", line: 1, column: 8 });
const syms = tools.lsp_symbols({ path: "demo.rs" });
return { def: def.content, syms: syms.content };
"#
        }),
        &ctx,
    );
    assert!(
        !out.is_error,
        "expected graceful fallback, got: {}",
        out.content
    );
    assert!(out.content.contains("lsp_available"));
    assert!(out.content.contains("fallback_fn"));
}
