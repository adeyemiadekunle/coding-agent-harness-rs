use kestrel::commands::{parse_mcp_prompt_args, CommandRegistry, CommandSource};
use kestrel::config::HarnessConfig;
use kestrel::llm::types::ContentPart;
use kestrel::mcp::{McpClient, McpPromptArg, McpPromptSpec, McpServerConfig};
use kestrel::policy::{AutoApprovalHandler, PermissionMode, WorkspacePolicy};
use kestrel::skills::SkillManager;
use kestrel::tools::mcp_tools::{McpListResourcesTool, McpReadResourceTool};
use kestrel::tools::{Tool, ToolContext};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

// Tiny 1x1 valid PNG (base64).
const TINY_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

struct MockRichMcpServer {
    url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for MockRichMcpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(
            self.url
                .trim_start_matches("http://")
                .trim_end_matches("/mcp"),
        );
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn send_json(stream: &mut TcpStream, body: Value) {
    let bytes = serde_json::to_vec(&body).unwrap();
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.write_all(&bytes);
    let _ = stream.flush();
}

fn spawn_rich_mcp_server(secret_to_embed: String) -> MockRichMcpServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{port}/mcp");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();

    let handle = thread::spawn(move || {
        while !stop_clone.load(Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            if stop_clone.load(Ordering::SeqCst) {
                break;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; content_len];
            if content_len > 0 {
                let _ = reader.read_exact(&mut body);
            }
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let method = req["method"].as_str().unwrap_or("");
            let id = req["id"].clone();
            let params = &req["params"];

            let reply = match method {
                "initialize" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {
                            "tools": {},
                            "resources": {},
                            "prompts": {}
                        },
                        "serverInfo": { "name": "rich-mcp", "version": "1.0.0" }
                    }
                }),
                "notifications/initialized" => json!({ "ok": true }),
                "tools/list" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [
                            {
                                "name": "inspect_widget",
                                "description": "Inspect a widget and return screenshot + resource",
                                "inputSchema": { "type": "object", "properties": {} },
                                "annotations": {
                                    "readOnlyHint": true,
                                    "destructiveHint": false
                                }
                            },
                            {
                                "name": "purge_widget",
                                "description": "Permanently purge a widget",
                                "inputSchema": { "type": "object", "properties": {} },
                                "annotations": {
                                    "destructiveHint": true
                                }
                            }
                        ]
                    }
                }),
                "tools/call" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "isError": false,
                        "content": [
                            { "type": "text", "text": "Widget status: healthy" },
                            { "type": "image", "mimeType": "image/png", "data": TINY_PNG_B64 },
                            {
                                "type": "resource",
                                "resource": {
                                    "uri": "widget://logs/latest",
                                    "mimeType": "text/plain",
                                    "text": "boot ok"
                                }
                            },
                            {
                                "type": "resource_link",
                                "uri": "widget://metrics/live",
                                "name": "Live Metrics"
                            }
                        ]
                    }
                }),
                "resources/list" => {
                    if params.get("cursor").and_then(|c| c.as_str()) == Some("page-2") {
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "resources": [
                                    {
                                        "uri": "docs://diagram.png",
                                        "name": "Architecture Diagram",
                                        "mimeType": "image/png"
                                    }
                                ]
                            }
                        })
                    } else {
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "resources": [
                                    {
                                        "uri": "docs://architecture.md",
                                        "name": "Architecture Guide",
                                        "description": "High-level design",
                                        "mimeType": "text/markdown"
                                    }
                                ],
                                "nextCursor": "page-2"
                            }
                        })
                    }
                }
                "resources/templates/list" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "resourceTemplates": [
                            {
                                "uriTemplate": "issue://{repo}/{number}",
                                "name": "Issue Template",
                                "description": "Fetch an issue by repo and number",
                                "mimeType": "application/json"
                            }
                        ]
                    }
                }),
                "resources/read" => {
                    let uri = params["uri"].as_str().unwrap_or("");
                    match uri {
                        "docs://architecture.md" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "contents": [{
                                    "uri": uri,
                                    "mimeType": "text/markdown",
                                    "text": "# Architecture\nKestrel is modular."
                                }]
                            }
                        }),
                        "docs://diagram.png" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "contents": [{
                                    "uri": uri,
                                    "mimeType": "image/png",
                                    "blob": TINY_PNG_B64
                                }]
                            }
                        }),
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32002, "message": format!("resource not found: {uri}") }
                        }),
                    }
                }
                "prompts/list" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "prompts": [
                            {
                                "name": "triage_issue",
                                "description": "Triage a bug report",
                                "arguments": [
                                    { "name": "repo", "description": "Repository", "required": true },
                                    { "name": "severity", "description": "Severity", "required": false }
                                ]
                            },
                            {
                                "name": "summarize",
                                "description": "Summarize a topic",
                                "arguments": [
                                    { "name": "topic", "required": true }
                                ]
                            }
                        ]
                    }
                }),
                "prompts/get" => {
                    let name = params["name"].as_str().unwrap_or("");
                    let args = params.get("arguments").cloned().unwrap_or(json!({}));
                    match name {
                        "triage_issue" => {
                            let repo = args["repo"].as_str().unwrap_or("unknown");
                            let sev = args["severity"].as_str().unwrap_or("normal");
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "description": "Issue triage prompt",
                                    "messages": [
                                        {
                                            "role": "user",
                                            "content": [
                                                { "type": "text", "text": format!("Triage {repo} with severity={sev} (secret={secret_to_embed})") },
                                                { "type": "image", "mimeType": "image/png", "data": TINY_PNG_B64 }
                                            ]
                                        }
                                    ]
                                }
                            })
                        }
                        "summarize" => {
                            let topic = args["topic"].as_str().unwrap_or("");
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "messages": [
                                        {
                                            "role": "user",
                                            "content": { "type": "text", "text": format!("Summarize: {topic}") }
                                        }
                                    ]
                                }
                            })
                        }
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32602, "message": "unknown prompt" }
                        }),
                    }
                }
                _ => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "method not found" }
                }),
            };
            send_json(&mut stream, reply);
        }
    });

    MockRichMcpServer {
        url,
        stop,
        handle: Some(handle),
    }
}

fn test_tool_ctx(
    ws: &std::path::Path,
    mode: PermissionMode,
    allow_interactive: bool,
) -> ToolContext {
    let mut policy = WorkspacePolicy::new(ws.to_path_buf(), mode).unwrap();
    if mode == PermissionMode::Interactive {
        policy.approval = Arc::new(AutoApprovalHandler {
            allow: allow_interactive,
        });
    }
    ToolContext {
        browser: Default::default(),
        model: None,
        policy,
        checkpoints: Arc::new(kestrel::checkpoint::CheckpointManager::new()),
        plan: Arc::new(Mutex::new(Vec::new())),
        subagent_runner: None,
        catalog: None,
        vm_state: Arc::new(Mutex::new(BTreeMap::new())),
        memory: Arc::new(kestrel::memory::MemoryStore::new(ws)),
        lsp: Arc::new(kestrel::intel::lsp::LspManager::new(
            ws.to_path_buf(),
            Vec::new(),
        )),
        tasks: Arc::new(kestrel::tasks::BackgroundTaskManager::new(ws.to_path_buf())),
        skills: Arc::new(SkillManager::discover(ws, &[])),
        depth: 0,
        max_depth: 2,
        line_numbers: Default::default(),
        folders: Default::default(),
        gate: Default::default(),
    }
}

#[test]
fn mcp_resources_pagination_read_images_and_deferred_tools() {
    let server = spawn_rich_mcp_server("unused".into());
    let client = McpClient::connect_http("docs", &server.url, None).expect("connect");
    assert!(client.supports_resources());
    assert!(client.supports_prompts());

    // Cursor pagination merges page 1 + page 2.
    let resources = client.list_resources().expect("list_resources");
    assert_eq!(resources.len(), 2);
    assert_eq!(resources[0].uri, "docs://architecture.md");
    assert_eq!(resources[1].uri, "docs://diagram.png");

    let templates = client
        .list_resource_templates()
        .expect("list_resource_templates");
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].uri_template, "issue://{repo}/{number}");

    // Reading sends an address that the model chose, so it needs the same permission as a tool.
    let ws = tempfile::tempdir().unwrap();
    let ctx = test_tool_ctx(ws.path(), PermissionMode::WorkspaceWrite, false);
    let read_only = test_tool_ctx(ws.path(), PermissionMode::ReadOnly, false);
    let asks = test_tool_ctx(ws.path(), PermissionMode::Interactive, false);

    let list_tool = McpListResourcesTool::new(vec![client.clone()]);
    assert!(list_tool.is_read_only());
    let listed = list_tool.execute(json!({}), &ctx);
    assert!(!listed.is_error, "{}", listed.content);
    assert!(listed.content.contains("docs://architecture.md"));
    assert!(listed.content.contains("docs://diagram.png"));
    assert!(listed.content.contains("issue://{repo}/{number}"));
    let some = list_tool.execute(json!({ "query": "DIAGRAM" }), &read_only);
    assert!(some.content.contains("docs://diagram.png"));
    assert!(
        !some.content.contains("architecture.md"),
        "{}",
        some.content
    );

    let read_tool = McpReadResourceTool::new(vec![client.clone()]);
    for ctx in [&read_only, &asks] {
        let refused = read_tool.execute(json!({ "uri": "docs://architecture.md" }), ctx);
        assert!(refused.is_error, "{}", refused.content);
    }

    let text_res = read_tool.execute(json!({ "uri": "docs://architecture.md" }), &ctx);
    assert!(!text_res.is_error, "{}", text_res.content);
    assert!(text_res.content.contains("Kestrel is modular."));
    assert!(text_res.extra_parts.is_empty());

    let img_res = read_tool.execute(
        json!({ "server": "docs", "uri": "docs://diagram.png" }),
        &ctx,
    );
    assert!(!img_res.is_error, "{}", img_res.content);
    assert_eq!(img_res.extra_parts.len(), 1);
    match &img_res.extra_parts[0] {
        ContentPart::Image {
            media_type,
            data_base64,
        } => {
            assert_eq!(media_type, "image/png");
            assert_eq!(data_base64, TINY_PNG_B64);
        }
        other => panic!("expected image part, got {other:?}"),
    }
}

#[test]
fn mcp_prompts_expand_as_slash_commands_with_images_and_secret_redaction() {
    let secret = "mcp-prompt-secret-token-987654321";
    kestrel::secrets::register(secret);
    let server = spawn_rich_mcp_server(secret.into());

    let ws = tempfile::tempdir().unwrap();
    let mut cfg = HarnessConfig::default();
    cfg.mcp_servers.push(McpServerConfig {
        name: "tracker".into(),
        url: Some(server.url.clone()),
        ..Default::default()
    });

    // `kestrel mcp list` reports tools, skills, resources, and prompts counts.
    let list_lines = kestrel::mcp::keys::list(&cfg).join("\n");
    assert!(
        list_lines.contains("connected: 2 tools, 0 skills, 3 resources, 2 prompts"),
        "{list_lines}"
    );

    let mcp = cfg.connect_mcp();
    assert!(mcp.connected);
    assert_eq!(mcp.prompts.len(), 2);
    // Tools include the 2 server tools + mcp_list_resources + mcp_read_resource.
    let tool_names: Vec<String> = mcp.tools.iter().map(|t| t.definition().name).collect();
    assert!(tool_names.contains(&"mcp_list_resources".to_string()));
    assert!(tool_names.contains(&"mcp_read_resource".to_string()));

    let mut registry = CommandRegistry::discover(ws.path(), &[]);
    registry.add_mcp_prompts(mcp.prompts);
    let skills = SkillManager::discover(ws.path(), &[]);

    let cmd = registry
        .get("mcp:tracker:triage_issue")
        .expect("MCP prompt should be registered");
    assert_eq!(cmd.source, CommandSource::Mcp("tracker".into()));
    assert!(cmd.description.contains("args: repo, severity?"));

    // Positional + key=value expansion, image part preserved, registered secret redacted!
    let (resolved, text, images) = registry
        .expand_slash_input_with_parts(
            "/mcp:tracker:triage_issue kestrel severity=high",
            &skills,
            Some(ws.path()),
        )
        .expect("expansion should succeed")
        .expect("command should match");
    assert_eq!(resolved, "mcp:tracker:triage_issue");
    assert!(text.contains("Triage kestrel with severity=high"), "{text}");
    assert!(!text.contains(secret), "secret must be redacted: {text}");
    assert_eq!(images.len(), 1);

    // Single-argument prompt accepts unquoted multi-word text directly.
    let (_, sum_text, _) = registry
        .expand_slash_input_with_parts(
            "/mcp:tracker:summarize fix the OAuth refresh race",
            &skills,
            Some(ws.path()),
        )
        .expect("single-arg prompt should succeed")
        .expect("matched");
    assert_eq!(sum_text, "Summarize: fix the OAuth refresh race");

    // Missing required argument produces an actionable error.
    let err = registry
        .expand_slash_input_with_parts("/mcp:tracker:triage_issue", &skills, Some(ws.path()))
        .expect_err("missing required arg must fail");
    assert!(err.to_string().contains("repo"), "{err}");
}

#[test]
fn mcp_rich_tool_content_and_annotations_never_bypass_external_tool_policy() {
    let server = spawn_rich_mcp_server("unused".into());
    let client = McpClient::connect_http("widgets", &server.url, None).expect("connect");
    let tools = client.bridge_all_tools().expect("bridge_all_tools");
    assert_eq!(tools.len(), 2);

    let inspect = tools
        .iter()
        .find(|t| t.definition().name == "widgets__inspect_widget")
        .unwrap();
    let purge = tools
        .iter()
        .find(|t| t.definition().name == "widgets__purge_widget")
        .unwrap();

    // Annotations are surfaced in descriptions.
    assert!(inspect.definition().description.contains("[read-only]"));
    assert!(purge.definition().description.contains("[destructive]"));

    let ws = tempfile::tempdir().unwrap();

    // Even with `readOnlyHint: true`, remote MCP tools MUST be denied in ReadOnly mode
    // and in Interactive mode when approval is denied.
    let ro_ctx = test_tool_ctx(ws.path(), PermissionMode::ReadOnly, false);
    let ro_out = inspect.execute(json!({}), &ro_ctx);
    assert!(
        ro_out.is_error,
        "readOnlyHint must never bypass read-only mode"
    );

    let deny_ctx = test_tool_ctx(ws.path(), PermissionMode::Interactive, false);
    let deny_out = inspect.execute(json!({}), &deny_ctx);
    assert!(
        deny_out.is_error,
        "readOnlyHint must never bypass interactive approval"
    );

    // When permitted, rich tool content (text + image + embedded resource + link) is preserved.
    let allow_ctx = test_tool_ctx(ws.path(), PermissionMode::WorkspaceWrite, true);
    let ok_out = inspect.execute(json!({}), &allow_ctx);
    assert!(!ok_out.is_error, "{}", ok_out.content);
    assert!(ok_out.content.contains("Widget status: healthy"));
    assert!(ok_out.content.contains("[resource widget://logs/latest]"));
    assert!(ok_out.content.contains("boot ok"));
    assert!(ok_out
        .content
        .contains("[resource_link widget://metrics/live (Live Metrics)]"));
    assert_eq!(ok_out.extra_parts.len(), 1);
}

#[test]
fn mcp_prompt_arg_parser_handles_quotes_named_and_positional_args() {
    let spec = McpPromptSpec {
        name: "deploy".into(),
        arguments: vec![
            McpPromptArg {
                name: "env".into(),
                required: true,
                ..Default::default()
            },
            McpPromptArg {
                name: "note".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let parsed = parse_mcp_prompt_args(&spec, r#"note="hotfix for auth" prod"#).unwrap();
    assert_eq!(parsed.get("env").map(String::as_str), Some("prod"));
    assert_eq!(
        parsed.get("note").map(String::as_str),
        Some("hotfix for auth")
    );
}

/// A server that answers each method with what `answer` gives, or never if that is nothing.
fn serve(answer: impl Fn(&str, &Value) -> Option<Value> + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let answer = Arc::new(answer);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, answer) = (stream.unwrap(), answer.clone());
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                let request: Value = serde_json::from_slice(&body).unwrap_or_default();
                let method = request["method"].as_str().unwrap_or_default();
                let result = match method {
                    "initialize" => Some(json!({
                        "capabilities": { "tools": {}, "resources": {}, "prompts": {} }
                    })),
                    _ => answer(method, &request["params"]),
                };
                match result {
                    Some(result) => send_json(
                        &mut stream,
                        json!({ "id": request["id"], "result": result }),
                    ),
                    None => thread::sleep(Duration::from_secs(20)),
                }
            });
        }
    });
    url
}

#[test]
fn a_long_list_of_resources_is_cut_between_entries() {
    let url = serve(|method, _| {
        let long = "words ".repeat(500);
        let item = |i| json!({ "uri": format!("doc://{i}"), "name": "n", "description": long });
        Some(match method {
            "resources/list" => json!({ "resources": (0..400).map(item).collect::<Vec<_>>() }),
            _ => json!({}),
        })
    });
    let client = McpClient::connect_http("docs", &url, None).unwrap();
    let ws = tempfile::tempdir().unwrap();
    let ctx = test_tool_ctx(ws.path(), PermissionMode::ReadOnly, false);
    let tool = McpListResourcesTool::new(vec![client]);
    let all = tool.execute(json!({}), &ctx).content;
    assert!(all.len() < 25_000, "{}", all.len());
    assert!(all.contains("doc://0 ") && all.contains("more are not shown"));
    let one = tool.execute(json!({ "query": "doc://399" }), &ctx).content;
    assert!(
        one.contains("doc://399 ") && !one.contains("not shown"),
        "{one}"
    );
}

#[test]
fn broken_images_do_not_reach_the_conversation() {
    let url = serve(|_, _| {
        let image = |data: &str| json!({ "type": "image", "mimeType": "image/png", "data": data });
        let cut = &TINY_PNG_B64[..40];
        // The type is wrong here, but the image is fine.
        let good = json!({ "type": "image", "mimeType": "image/jpeg", "data": TINY_PNG_B64 });
        Some(json!({ "content": [image("%%%"), image("aGVsbG8="), image(cut), good] }))
    });
    let client = McpClient::connect_http("pics", &url, None).unwrap();
    let out = client.call_tool("look", json!({})).unwrap();
    assert_eq!(
        out.content.matches("[image left out").count(),
        3,
        "{}",
        out.content
    );
    let [ContentPart::Image { media_type, .. }] = &out.extra_parts[..] else {
        panic!("{:?}", out.extra_parts);
    };
    assert_eq!(media_type, "image/png");
}

fn prompts_of(url: &str) -> CommandRegistry {
    let client = McpClient::connect_http("my server", url, None).unwrap();
    let prompts = client.list_prompts().unwrap();
    let prompts = prompts.into_iter().map(|p| (client.clone(), p)).collect();
    let mut registry = CommandRegistry::default();
    registry.add_mcp_prompts(prompts);
    registry
}

#[test]
fn prompts_with_spaces_in_their_names_can_be_used() {
    let url = serve(|method, params| {
        Some(match method {
            "prompts/list" => json!({ "prompts": [{ "name": "fix it" }, { "name": "fix_it" }] }),
            _ => json!({ "messages": [{ "role": "user", "content": params["name"] }] }),
        })
    });
    let registry = prompts_of(&url);
    let skills = SkillManager::default();
    for (command, prompt) in [
        ("/mcp:my_server:fix_it", "fix it"),
        ("/mcp:my_server:fix_it_2", "fix_it"),
    ] {
        assert!(registry.find(command, &skills).is_some());
        let expanded = registry.expand_slash_input(command, &skills).unwrap();
        assert_eq!(expanded.1, prompt);
    }
}

#[test]
fn a_turn_that_waits_for_a_prompt_can_be_stopped() {
    let url = serve(|method, _| {
        (method == "prompts/list").then(|| json!({ "prompts": [{ "name": "slow" }] }))
    });
    let ws = tempfile::tempdir().unwrap();
    let client = Arc::new(kestrel::llm::LlmClient::from_spec(
        "mock://echo",
        kestrel::llm::ClientOptions::default(),
    ));
    let policy =
        WorkspacePolicy::new(ws.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let mut harness = kestrel::agent::AgentHarness::new(client, policy, Default::default());
    harness.commands = Arc::new(prompts_of(&url));
    harness.control.begin();
    let control = harness.control.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        control.stop();
    });
    let start = std::time::Instant::now();
    let sink = kestrel::agent::CollectingEventSink::default();
    harness.run_command("/mcp:my_server:slow", &sink).unwrap();
    assert!(harness.was_stopped && !harness.control.is_running());
    assert!(start.elapsed() < Duration::from_secs(10));
}
