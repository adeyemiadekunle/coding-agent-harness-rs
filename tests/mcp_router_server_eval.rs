use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink, HarnessEvent};
use kestrel::checkpoint::CheckpointManager;
use kestrel::codemode::tool::CodeExecuteTool;
use kestrel::config::HarnessConfig;
use kestrel::eval::{assert_eval_passed, builtin_eval_tasks, run_eval_suite};
use kestrel::llm::transport::{classify_http_error, HttpTransport, LlmError};
use kestrel::llm::types::{CompletionRequest, Message};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::mcp::McpClient;
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::router::ModelRouter;
use kestrel::server::handle_http_daemon_request;
use kestrel::tools::bash_tool::BashTool;
use kestrel::tools::{Tool, ToolContext, ToolRegistry};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

struct MockSeqTransport {
    responses: Mutex<VecDeque<(u16, String)>>,
}

impl MockSeqTransport {
    fn new(responses: Vec<(u16, String)>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into_iter().collect()),
        })
    }
}

impl HttpTransport for MockSeqTransport {
    fn send_stream(
        &self,
        _method: &str,
        _url: &str,
        _headers: &[(&str, &str)],
        _body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let (status, body) = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| LlmError::Transport("queue exhausted".into()))?;
        let headers = vec![("Content-Type".into(), "application/json".into())];
        if status >= 400 {
            return Err(classify_http_error(status, &headers, &body));
        }
        on_chunk(body.as_bytes())?;
        Ok((status, headers))
    }
}

fn make_ctx(dir: &TempDir) -> ToolContext {
    let policy =
        WorkspacePolicy::new(dir.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let (_, catalog) = ToolRegistry::with_catalog(false, false, Vec::new());
    ToolContext {
        browser: Default::default(),
        model: None,
        policy,
        checkpoints: Arc::new(CheckpointManager::new()),
        plan: Arc::new(Mutex::new(Vec::new())),
        subagent_runner: None,
        catalog: Some(catalog),
        vm_state: Arc::new(Mutex::new(BTreeMap::new())),
        memory: Arc::new(kestrel::memory::MemoryStore::new(dir.path())),
        lsp: Arc::new(kestrel::intel::lsp::LspManager::new(
            dir.path().to_path_buf(),
            Vec::new(),
        )),
        tasks: Arc::new(kestrel::tasks::BackgroundTaskManager::new(
            dir.path().to_path_buf(),
        )),
        skills: Arc::new(kestrel::skills::SkillManager::empty()),
        depth: 0,
        max_depth: 1,
        line_numbers: Default::default(),
        folders: Default::default(),
        gate: Default::default(),
    }
}

#[test]
fn typescript_codemode_vm_and_persistent_state() {
    let tmp = TempDir::new().unwrap();
    let ctx = make_ctx(&tmp);
    let tool = CodeExecuteTool;

    let script_1 = r#"
interface Row { name: string; score: number; }
const raw: { base: number; tag: string } = { base: 10, tag: "ok" };
const { base, tag: label } = raw;
const list: number[] = [3, 1, 2];
const merged = [...list, 4].sort((a: number, b: number): number => a - b);
const sum: number = merged.reduce((acc: number, x: number): number => acc + x, base);
const re = /ok/i;
assert(re.test(label), "regex literal should match");
state.counter = (state.counter ?? 0) + (sum as number);
return { sum: sum, counter: state.counter };
"#;
    let out1 = tool.execute(json!({ "code": script_1 }), &ctx);
    assert!(!out1.is_error, "{}", out1.content);
    assert!(out1.content.contains("\"counter\": 20"));

    // Second invocation sees persisted `state.counter == 20`.
    let script_2 = r#"
state.counter += 5;
return state.counter;
"#;
    let out2 = tool.execute(json!({ "code": script_2 }), &ctx);
    assert!(!out2.is_error, "{}", out2.content);
    assert!(out2.content.contains("25"));
}

#[test]
fn repo_map_and_diagnostics_inside_codemode() {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(
        tmp.path().join("src/lib.rs"),
        "pub fn compute_answer() -> i32 { 42 }\n",
    )
    .unwrap();
    let ctx = make_ctx(&tmp);
    let tool = CodeExecuteTool;

    let script = r#"
let map = tools.repo_map({ max_tokens: 400 });
let diag = tools.diagnostics({ command: "rustc --edition 2021 --emit=metadata src/lib.rs --crate-type lib -o lib.rmeta" });
let parsed = JSON.parse(diag.content);
return { has_symbol: map.includes("compute_answer"), clean: parsed.clean };
"#;
    let out = tool.execute(json!({ "code": script }), &ctx);
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("\"has_symbol\": true"));
    assert!(out.content.contains("\"clean\": true"));
}

#[test]
fn secret_env_scrubbing_blocks_api_key_leak() {
    std::env::set_var("TEST_HARNESS_DUMMY_API_KEY", "super_secret_leak_999");
    let tmp = TempDir::new().unwrap();
    let ctx = make_ctx(&tmp);
    let out = BashTool.execute(
        json!({ "command": "printf 'val=%s' \"$TEST_HARNESS_DUMMY_API_KEY\"" }),
        &ctx,
    );
    assert!(!out.is_error, "{}", out.content);
    assert!(!out.content.contains("super_secret_leak_999"));
    assert!(out.content.contains("val="));
}

#[test]
fn multi_model_router_planner_fast_and_failover() {
    let tmp = TempDir::new().unwrap();
    let planner_tr = MockSeqTransport::new(vec![(
        200,
        json!({
            "model": "planner-model",
            "choices": [{"message": {"role": "assistant", "content": "1. Inspect files\n2. Reply"}, "finish_reason": "stop"}]
        })
        .to_string(),
    )]);
    let failing_exec_tr = MockSeqTransport::new(vec![(
        503,
        json!({"error": {"message": "overloaded"}}).to_string(),
    )]);
    let fallback_tr = MockSeqTransport::new(vec![(
        200,
        json!({
            "model": "fallback-model",
            "choices": [{"message": {"role": "assistant", "content": "Recovered via fallback!"}, "finish_reason": "stop"}]
        })
        .to_string(),
    )]);

    let planner = Arc::new(LlmClient::from_spec(
        "openai/gpt-4o",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("k".into()),
            transport: Some(planner_tr),
            ..Default::default()
        },
    ));
    let primary = Arc::new(LlmClient::from_spec(
        "openai/gpt-4o",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("k".into()),
            transport: Some(failing_exec_tr),
            ..Default::default()
        },
    ));
    let fallback = Arc::new(LlmClient::from_spec(
        "openai/o3",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("k".into()),
            transport: Some(fallback_tr),
            ..Default::default()
        },
    ));

    let router = ModelRouter::new(primary)
        .with_planner(Some(planner))
        .with_fallbacks(vec![fallback]);

    let policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let cfg = AgentConfig {
        stream: false,
        max_retries: 0,
        ..Default::default()
    };
    let mut harness = AgentHarness::with_router(router, policy, cfg);
    let sink = CollectingEventSink::default();

    let reply = harness
        .run_prompt("Check project", Vec::new(), &sink)
        .unwrap();
    assert_eq!(reply, "Recovered via fallback!");

    let events = sink.events.lock().unwrap();
    assert!(events
        .iter()
        .any(|e| matches!(e, HarnessEvent::ArchitectPlanGenerated { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, HarnessEvent::ModelFailover { .. })));
    let _ = CompletionRequest::new("x", vec![Message::user("y")]);
}

#[test]
fn real_stdio_mcp_client_to_harness_mcp_server_bridge() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("demo.rs"),
        "pub fn mcp_bridge_target() -> usize { 7 }\n",
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_kestrel");
    let args = vec![
        "serve".to_string(),
        "--mcp".to_string(),
        "--workspace".to_string(),
        tmp.path().to_string_lossy().to_string(),
    ];
    let mcp = McpClient::connect_stdio("local", bin, &args, &BTreeMap::new(), &[]).unwrap();
    let bridged = mcp.bridge_all_tools().unwrap();
    assert!(bridged
        .iter()
        .any(|t| t.definition().name == "local__repo_map"));

    let (reg, cat) = ToolRegistry::with_catalog(false, false, bridged);
    assert!(reg.get("code_execute").is_some());
    assert!(reg.get("local__repo_map").is_none()); // deferred in Code Mode!

    let policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let ctx = ToolContext {
        browser: Default::default(),
        model: None,
        policy,
        checkpoints: Arc::new(CheckpointManager::new()),
        plan: Arc::new(Mutex::new(Vec::new())),
        subagent_runner: None,
        catalog: Some(cat),
        vm_state: Arc::new(Mutex::new(BTreeMap::new())),
        memory: Arc::new(kestrel::memory::MemoryStore::new(tmp.path())),
        lsp: Arc::new(kestrel::intel::lsp::LspManager::new(
            tmp.path().to_path_buf(),
            Vec::new(),
        )),
        tasks: Arc::new(kestrel::tasks::BackgroundTaskManager::new(
            tmp.path().to_path_buf(),
        )),
        skills: Arc::new(kestrel::skills::SkillManager::empty()),
        depth: 0,
        max_depth: 1,
        line_numbers: Default::default(),
        folders: Default::default(),
        gate: Default::default(),
    };

    let out = CodeExecuteTool.execute(
        json!({
            "code": "let found = search_tools('repo_map', 3); let r = tools.local__repo_map({ max_tokens: 300 }); return { found: found[0].name, has_sym: r.includes('mcp_bridge_target') };"
        }),
        &ctx,
    );
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("\"has_sym\": true"));
}

#[test]
fn http_daemon_handler_json_and_sse_modes() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("lib.rs"), "pub fn ping_fn() {}\n").unwrap();
    let client = Arc::new(LlmClient::from_spec(
        "mock://echo",
        ClientOptions::default(),
    ));
    let policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let cfg = AgentConfig {
        stream: false,
        ..Default::default()
    };
    let mut harness = AgentHarness::new(client, policy, cfg);

    let (st, _, health) = handle_http_daemon_request(&mut harness, "GET", "/health", false, b"");
    assert_eq!(st, 200);
    let hv: Value = serde_json::from_str(&health).unwrap();
    assert_eq!(hv["status"], "ok");

    let (st2, _, cm) = handle_http_daemon_request(
        &mut harness,
        "POST",
        "/v1/codemode",
        false,
        br#"{"code":"return tools.repo_map({ max_tokens: 300 }).includes('ping_fn');"}"#,
    );
    assert_eq!(st2, 200);
    assert!(cm.contains("true"));

    let (st3, ct3, sse) = handle_http_daemon_request(
        &mut harness,
        "POST",
        "/v1/prompt",
        true,
        br#"{"prompt":"Hello daemon"}"#,
    );
    assert_eq!(st3, 200);
    assert_eq!(ct3, "text/event-stream");
    assert!(sse.contains("event: done"));
    assert!(sse.contains("Echo: Hello daemon"));

    let mut prompt = |body: Value| {
        let body = body.to_string();
        let path = "/v1/prompt";
        let (status, _, answer) =
            handle_http_daemon_request(&mut harness, "POST", path, false, body.as_bytes());
        (status, serde_json::from_str::<Value>(&answer).unwrap())
    };
    let (status, none) = prompt(json!({ "prompt": "hi", "schema": { "type": "integer" } }));
    assert_eq!((status, &none["answer"]), (200, &Value::Null));
    let (status, wrong) = prompt(json!({ "prompt": "hi", "schema": { "type": "text" } }));
    assert!(
        status == 400 && wrong.to_string().contains("unknown type"),
        "{wrong}"
    );
}

#[test]
fn eval_suite_runs_real_rustc_verification() {
    let tasks = builtin_eval_tasks();
    let cfg = HarnessConfig::default();
    let report = run_eval_suite(&["mock://eval-solver".to_string()], &tasks, &cfg);
    assert_eval_passed(&report).unwrap();
    assert_eq!(report.rows.len(), 1);
    assert_eq!(report.rows[0].tasks_passed, 6);
}

#[test]
fn agent_preserves_extra_deferred_tools_across_mode_switches() {
    struct ProbeTool;
    impl Tool for ProbeTool {
        fn definition(&self) -> kestrel::llm::types::ToolDefinition {
            kestrel::llm::types::ToolDefinition {
                name: "custom_mcp_probe".into(),
                description: "Custom MCP probe tool for testing".into(),
                parameters: json!({"type": "object"}),
            }
        }
        fn is_read_only(&self) -> bool {
            true
        }
        fn execute(&self, _args: Value, _ctx: &ToolContext) -> kestrel::tools::ToolOutput {
            kestrel::tools::ToolOutput::ok("probe_ok")
        }
    }

    let tmp = TempDir::new().unwrap();
    let client = Arc::new(LlmClient::from_spec(
        "mock://echo",
        ClientOptions::default(),
    ));
    let policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let mut harness = AgentHarness::new(client, policy, AgentConfig::default());
    harness.set_extra_deferred_tools(vec![Arc::new(ProbeTool)]);

    harness.set_permission_mode(PermissionMode::ReadOnly);

    let hits = harness.catalog.search("custom_mcp_probe", 5);
    assert!(!hits.is_empty());
    assert_eq!(hits[0].name, "custom_mcp_probe");
}

#[test]
fn the_repo_map_covers_large_projects_and_says_what_it_leaves_out() {
    let dir = TempDir::new().unwrap();
    let deep = dir.path().join("zz/deep");
    std::fs::create_dir_all(&deep).unwrap();
    for i in 0..3_100 {
        std::fs::write(
            dir.path().join(format!("f{i}.rs")),
            format!("fn item_{i}() {{}}\n"),
        )
        .unwrap();
    }
    std::fs::write(deep.join("billing.rs"), "fn charge_card() {}\n").unwrap();
    let map = |query| kestrel::intel::repo_map::build_repo_map(dir.path(), query, 300);
    assert!(map(Some("billing")).contains("fn charge_card"));
    let all = map(None);
    assert!(all.contains("more files did not fit"), "{all}");
    assert!(all.contains("source files were not looked at"), "{all}");
}
