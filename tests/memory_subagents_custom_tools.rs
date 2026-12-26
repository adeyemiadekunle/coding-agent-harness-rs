use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink};
use kestrel::checkpoint::CheckpointManager;
use kestrel::codemode::tool::CodeExecuteTool;
use kestrel::config::HarnessConfig;
use kestrel::llm::transport::{HttpTransport, LlmError};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::memory::{MemoryScope, MemoryStore};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::sandbox::SandboxMode;
use kestrel::tools::custom_tools::{CustomToolConfig, DeclarativeUserTool};
use kestrel::tools::subagent_tool::SubagentPreset;
use kestrel::tools::{Tool, ToolContext, ToolRegistry};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

#[derive(Debug, Clone)]
struct CapturedHttpRequest {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: String,
}

struct RecordingTransport {
    requests: Arc<Mutex<Vec<CapturedHttpRequest>>>,
    response_body: String,
}

impl RecordingTransport {
    fn openai_chat_reply(reply: &str) -> (Self, Arc<Mutex<Vec<CapturedHttpRequest>>>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let body = json!({
            "id": "chatcmpl-test",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": reply },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 25, "completion_tokens": 10, "total_tokens": 35 }
        })
        .to_string();
        (
            Self {
                requests: requests.clone(),
                response_body: body,
            },
            requests,
        )
    }

    fn raw_json(body: Value) -> (Self, Arc<Mutex<Vec<CapturedHttpRequest>>>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                requests: requests.clone(),
                response_body: body.to_string(),
            },
            requests,
        )
    }
}

impl HttpTransport for RecordingTransport {
    fn send_stream(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        self.requests.lock().unwrap().push(CapturedHttpRequest {
            method: method.to_string(),
            url: url.to_string(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body
                .map(|b| String::from_utf8_lossy(b).to_string())
                .unwrap_or_default(),
        });
        on_chunk(self.response_body.as_bytes())?;
        Ok((
            200,
            vec![("content-type".into(), "application/json".into())],
        ))
    }
}

fn recording_client(reply: &str) -> (Arc<LlmClient>, Arc<Mutex<Vec<CapturedHttpRequest>>>) {
    let (transport, requests) = RecordingTransport::openai_chat_reply(reply);
    let opts = ClientOptions {
        base_url: Some("http://mock.local/v1".into()),
        api_key: Some("test-key".into()),
        transport: Some(Arc::new(transport)),
        ..Default::default()
    };
    let client = Arc::new(LlmClient::from_spec("compatible/test-coder", opts));
    (client, requests)
}

#[test]
fn durable_memory_auto_recalls_across_separate_agent_sessions() {
    let tmp = TempDir::new().unwrap();
    let policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let mem_path = tmp.path().join(".harness").join("memory.json");

    // Session 1: save a durable workspace memory through Code Mode (`memory_save` + `memory_search`).
    let store1 = Arc::new(MemoryStore::with_paths(mem_path.clone(), None));
    let (_, catalog) = ToolRegistry::with_catalog(false, false, Vec::new());
    let ctx = ToolContext {
        browser: Default::default(),
        model: None,
        policy: policy.clone(),
        checkpoints: Arc::new(CheckpointManager::new()),
        plan: Arc::new(Mutex::new(Vec::new())),
        subagent_runner: None,
        catalog: Some(catalog),
        vm_state: Arc::new(Mutex::new(BTreeMap::new())),
        memory: store1,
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
            "code": r#"
const saved = tools.memory_save({
  key: "git_workflow",
  content: "Always run cargo test --offline and never push directly to main",
  tags: ["git", "rust"],
  importance: 5
});
const found = tools.memory_search({ query: "cargo test main", limit: 3 });
return { saved, found };
"#
        }),
        &ctx,
    );
    assert!(!out.is_error, "memory_save/search failed: {}", out.content);
    assert!(out.content.contains("git_workflow"));
    assert!(mem_path.is_file(), "memory.json must persist on disk");

    // Session 2: brand new AgentHarness on the same workspace; verify automatic recall injection.
    let (client, requests) = recording_client("Understood, I will follow your git workflow.");
    let cfg = AgentConfig {
        stream: false,
        ..Default::default()
    };
    let mut harness2 = AgentHarness::new(client, policy.clone(), cfg.clone());
    harness2.memory = Arc::new(MemoryStore::with_paths(mem_path.clone(), None));
    let sink = CollectingEventSink::default();
    let reply = harness2
        .run_prompt(
            "How should we handle git branches and rust tests?",
            Vec::new(),
            &sink,
        )
        .unwrap();
    assert!(reply.contains("Understood"));

    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    let payload: Value = serde_json::from_str(&reqs[0].body).unwrap();
    let user_msg = payload["messages"][1]["content"].as_str().unwrap_or("");
    assert!(
        user_msg.contains("Durable Cross-Session Memory"),
        "expected Durable Cross-Session Memory section with the prompt, got:\n{user_msg}"
    );
    assert!(
        user_msg.contains("Always run cargo test --offline and never push directly to main"),
        "expected persisted memory content in Session 2"
    );

    // Delete via `memory_delete` and confirm Session 3 no longer receives the deleted fact.
    let del_out = CodeExecuteTool.execute(
        json!({ "code": r#"return tools.memory_delete({ id_or_key: "git_workflow" });"# }),
        &ctx,
    );
    assert!(
        !del_out.is_error,
        "memory_delete failed: {}",
        del_out.content
    );

    let (client3, requests3) = recording_client("No memories left.");
    let mut harness3 = AgentHarness::new(client3, policy, cfg);
    harness3.memory = Arc::new(MemoryStore::with_paths(mem_path, None));
    let _ = harness3
        .run_prompt("How should we handle git branches?", Vec::new(), &sink)
        .unwrap();
    let reqs3 = requests3.lock().unwrap();
    let payload3: Value = serde_json::from_str(&reqs3[0].body).unwrap();
    let system_msg3 = payload3["messages"][0]["content"].as_str().unwrap_or("");
    assert!(!system_msg3.contains("never push directly to main"));
}

#[test]
fn dynamic_subagent_custom_role_preset_tool_filter_and_parallel_fanout() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("auth.rs"),
        "pub fn verify() -> bool { true }\n",
    )
    .unwrap();
    let policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();

    // 1. Verify ToolRegistry::with_catalog_filtered enforces dynamic allowed_tools restriction.
    let (_, filtered_cat) = ToolRegistry::with_catalog_filtered(
        true,
        false,
        Vec::new(),
        Some(&["read_file".to_string(), "grep_search".to_string()]),
    );
    assert!(filtered_cat.get("read_file").is_some());
    assert!(filtered_cat.get("grep_search").is_some());
    assert!(filtered_cat.get("bash").is_none());
    assert!(filtered_cat.get("write_file").is_none());
    assert!(filtered_cat.get("glob_files").is_none());

    // 2. Run a parent AgentHarness backed by a recording transport and invoke both
    //    `subagent` (with preset) and `subagents_parallel` (2 concurrent read-only roles).
    let (client, requests) = recording_client("Audit report complete.");
    let cfg = AgentConfig {
        stream: false,
        ..Default::default()
    };
    let mut harness = AgentHarness::new(client, policy, cfg);
    harness.set_subagent_presets(vec![SubagentPreset {
        name: "security-auditor".into(),
        role: Some("Security Auditor".into()),
        system_prompt: Some("Only report authentication and injection risks.".into()),
        mode: "explore".into(),
        model: None,
        allowed_tools: vec!["read_file".into(), "grep_search".into()],
        max_steps: Some(4),
        ..Default::default()
    }]);

    // Build a ToolContext wired to the harness's subagent runner by invoking a single turn
    // via a Code Mode script through the harness's catalog + spawner:
    // We can trigger `subagent` and `subagents_parallel` directly via a scripted client
    // or by calling the tool through `run_prompt` when the model emits a code_execute call.
    // Even better: test via a 2-step scripted OpenAI transport so the real AgentHarness loop
    // executes both `subagent` and `subagents_parallel` end-to-end!
    let _ = requests;
    let _ = harness;

    struct ScriptedLoopTransport {
        step: Mutex<usize>,
        captured: Arc<Mutex<Vec<CapturedHttpRequest>>>,
    }

    impl HttpTransport for ScriptedLoopTransport {
        fn send_stream(
            &self,
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<&[u8]>,
            _timeout_secs: u64,
            on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
        ) -> Result<(u16, Vec<(String, String)>), LlmError> {
            let body_str = body
                .map(|b| String::from_utf8_lossy(b).to_string())
                .unwrap_or_default();
            self.captured.lock().unwrap().push(CapturedHttpRequest {
                method: method.to_string(),
                url: url.to_string(),
                headers: headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                body: body_str.clone(),
            });

            // Identify if this request is a child subagent (its system prompt includes "Dynamic Subagent Role:")
            let payload: Value = serde_json::from_str(&body_str).unwrap_or(Value::Null);
            let sys = payload["messages"][0]["content"].as_str().unwrap_or("");
            if sys.contains("Dynamic Subagent Role:") {
                let role_line = sys
                    .lines()
                    .find(|l| l.contains("Dynamic Subagent Role:"))
                    .unwrap_or("unknown");
                let resp = json!({
                    "id": "chatcmpl-child",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": format!("Child OK ({role_line})") },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                })
                .to_string();
                on_chunk(resp.as_bytes())?;
                return Ok((200, vec![]));
            }

            let mut step = self.step.lock().unwrap();
            *step += 1;
            let resp = if *step == 1 {
                json!({
                    "id": "chatcmpl-parent-1",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_sub_1",
                                "type": "function",
                                "function": {
                                    "name": "code_execute",
                                    "arguments": json!({
                                        "code": r#"
const single = tools.subagent({
  preset: "security-auditor",
  prompt: "Check auth.rs for vulnerabilities"
});
const parallel = tools.subagents_parallel({
  tasks: [
    { role: "API Reviewer", mode: "explore", prompt: "Review API", allowed_tools: ["read_file"] },
    { role: "Test Reviewer", mode: "explore", prompt: "Review tests", allowed_tools: ["read_file"] }
  ]
});
return { single, parallel };
"#
                                    }).to_string()
                                }
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }],
                    "usage": { "prompt_tokens": 20, "completion_tokens": 20, "total_tokens": 40 }
                })
            } else {
                // Return the last tool result echoed back so we can assert it easily
                let tool_content = payload["messages"]
                    .as_array()
                    .and_then(|arr| arr.last())
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("");
                json!({
                    "id": "chatcmpl-parent-2",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": format!("FINAL: {tool_content}") },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 20, "completion_tokens": 10, "total_tokens": 30 }
                })
            };
            on_chunk(resp.to_string().as_bytes())?;
            Ok((200, vec![]))
        }
    }

    let captured = Arc::new(Mutex::new(Vec::new()));
    let transport = Arc::new(ScriptedLoopTransport {
        step: Mutex::new(0),
        captured: captured.clone(),
    });
    let client = Arc::new(LlmClient::from_spec(
        "compatible/test-orchestrator",
        ClientOptions {
            base_url: Some("http://mock.local/v1".into()),
            api_key: Some("test-key".into()),
            transport: Some(transport),
            ..Default::default()
        },
    ));
    let policy2 =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let mut parent = AgentHarness::new(
        client,
        policy2,
        AgentConfig {
            stream: false,
            ..Default::default()
        },
    );
    parent.set_subagent_presets(vec![SubagentPreset {
        name: "security-auditor".into(),
        role: Some("Security Auditor".into()),
        system_prompt: Some("Only report authentication and injection risks.".into()),
        mode: "explore".into(),
        model: None,
        allowed_tools: vec!["read_file".into(), "grep_search".into()],
        max_steps: Some(4),
        ..Default::default()
    }]);

    let sink = CollectingEventSink::default();
    let final_reply = parent
        .run_prompt("Run security and parallel reviews", Vec::new(), &sink)
        .unwrap();

    assert!(
        final_reply.contains("Child OK (Dynamic Subagent Role: Security Auditor)"),
        "expected preset child reply in parent output, got:\n{final_reply}"
    );
    assert!(
        final_reply.contains("Child OK (Dynamic Subagent Role: API Reviewer)"),
        "expected parallel API Reviewer reply, got:\n{final_reply}"
    );
    assert!(
        final_reply.contains("Child OK (Dynamic Subagent Role: Test Reviewer)"),
        "expected parallel Test Reviewer reply, got:\n{final_reply}"
    );

    // Verify the security-auditor child actually received the preset's system_prompt!
    let all_reqs = captured.lock().unwrap();
    let sec_req = all_reqs
        .iter()
        .find(|r| r.body.contains("Dynamic Subagent Role: Security Auditor"))
        .expect("captured request for Security Auditor child");
    assert!(
        sec_req
            .body
            .contains("Only report authentication and injection risks."),
        "child request must include preset system_prompt"
    );
}

#[test]
fn declarative_user_custom_tools_shell_http_and_toml_persistence() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("README.txt"), "built-in read_file works").unwrap();
    let toml_path = tmp.path().join("harness.toml");

    // 1. Add a declarative shell tool via HarnessConfig::add_custom_tool and reload via HarnessConfig::load.
    let shell_cfg = CustomToolConfig {
        name: "greet_user".into(),
        description: "Greets a user with template interpolation and env vars".into(),
        command: Some("printf 'tpl=%s|env=%s' {{who}} \"$HARNESS_ARG_WHO\"".into()),
        http_url: None,
        http_method: None,
        headers: BTreeMap::new(),
        parameters: Some(json!({
            "type": "object",
            "properties": { "who": { "type": "string" } },
            "required": ["who"]
        })),
        read_only: true,
        expose_directly: false,
        plugin_root: None,
        timeout_secs: None,
    };
    HarnessConfig::add_custom_tool(&toml_path, shell_cfg).unwrap();

    let mut loaded = HarnessConfig::load(Some(&toml_path), tmp.path()).unwrap();
    // It would come with a tool of its own, where there is one.
    loaded.browser = false;
    assert_eq!(loaded.custom_tools.len(), 1);
    let custom_tools = loaded.build_custom_tools();
    assert_eq!(custom_tools.len(), 1);

    // 2. Merge custom tool with built-ins in ToolCatalog and execute inside Code Mode,
    //    testing both normal invocation and shell injection defense.
    let mut policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    policy.sandbox_mode = SandboxMode::EnvScrub;
    let (_, catalog) = ToolRegistry::with_catalog(false, false, custom_tools);
    let ctx = ToolContext {
        browser: Default::default(),
        model: None,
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
            "code": r#"
const hits = search_tools("greet template", 3);
const safe = call(hits[0].name, { who: "ada'; echo PWNED #" });
const readme = tools.read_file({ path: "README.txt" });
return { tool: hits[0].name, safe: safe.content, hasReadme: readme.includes("built-in read_file works") };
"#
        }),
        &ctx,
    );
    assert!(!out.is_error, "custom shell tool failed: {}", out.content);
    assert!(out.content.contains("greet_user"));
    assert!(out.content.contains("\"hasReadme\": true"));
    // Single-quote escaping must preserve literal string and NEVER execute `echo PWNED`!
    assert!(
        out.content
            .contains("tpl=ada'; echo PWNED #|env=ada'; echo PWNED #"),
        "expected safely escaped literal output, got:\n{}",
        out.content
    );

    // 3. Test declarative HTTP webhook custom tool with an in-memory recording transport.
    let (http_transport, http_reqs) =
        RecordingTransport::raw_json(json!({ "ok": true, "ticket": "ENG-99" }));
    let mut hdrs = BTreeMap::new();
    hdrs.insert("X-Ticket".into(), "{{id}}".into());
    let http_tool = DeclarativeUserTool::with_transport(
        CustomToolConfig {
            name: "update_ticket".into(),
            description: "Updates an issue via HTTP webhook".into(),
            command: None,
            http_url: Some("https://api.example.test/tickets/{{id}}".into()),
            http_method: Some("PUT".into()),
            headers: hdrs,
            parameters: None,
            read_only: false,
            expose_directly: false,
            plugin_root: None,
            timeout_secs: None,
        },
        Arc::new(http_transport),
    );
    let http_out = http_tool.execute(json!({ "id": "ENG-99", "status": "done" }), &ctx);
    assert!(
        !http_out.is_error,
        "http custom tool error: {}",
        http_out.content
    );
    assert!(http_out.content.contains("ENG-99"));

    let recorded = http_reqs.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].method, "PUT");
    assert_eq!(recorded[0].url, "https://api.example.test/tickets/ENG-99");
    assert!(recorded[0]
        .headers
        .iter()
        .any(|(k, v)| k == "X-Ticket" && v == "ENG-99"));
    assert!(recorded[0].body.contains("\"status\":\"done\""));

    // 4. Remove custom tool from harness.toml and verify persistence.
    assert!(HarnessConfig::remove_custom_tool(&toml_path, "greet_user").unwrap());
    let reloaded = HarnessConfig::load(Some(&toml_path), tmp.path()).unwrap();
    assert!(reloaded.custom_tools.is_empty());

    // Quick sanity check on MemoryScope::parse
    assert_eq!(
        MemoryScope::parse("workspace"),
        Some(MemoryScope::Workspace)
    );
    assert_eq!(MemoryScope::parse("global"), Some(MemoryScope::Global));
}

#[test]
fn codex_review_regressions_readonly_refresh_and_alias() {
    let tmp = TempDir::new().unwrap();

    // 1. Write-capable custom tools are excluded from read-only catalogs AND blocked at execution,
    //    while read-only custom tools stay available, AND Classic mode exposes custom tools directly.
    let ro_tool = CustomToolConfig {
        name: "ro_check".into(),
        description: "Read-only check".into(),
        command: Some("echo ok".into()),
        http_url: None,
        http_method: None,
        headers: BTreeMap::new(),
        parameters: None,
        read_only: true,
        expose_directly: false,
        plugin_root: None,
        timeout_secs: None,
    }
    .build_tool()
    .unwrap();
    let rw_tool = CustomToolConfig {
        name: "rw_deploy".into(),
        description: "Mutating deploy".into(),
        command: Some("echo mutated".into()),
        http_url: None,
        http_method: None,
        headers: BTreeMap::new(),
        parameters: None,
        read_only: false,
        expose_directly: false,
        plugin_root: None,
        timeout_secs: None,
    }
    .build_tool()
    .unwrap();

    let (_, ro_catalog) =
        ToolRegistry::with_catalog(true, false, vec![ro_tool.clone(), rw_tool.clone()]);
    assert!(ro_catalog.get("ro_check").is_some());
    assert!(
        ro_catalog.get("rw_deploy").is_none(),
        "non-read-only custom tool must be excluded from read-only catalog"
    );

    let ro_policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::ReadOnly).unwrap();
    let ro_ctx = ToolContext {
        browser: Default::default(),
        model: None,
        policy: ro_policy,
        checkpoints: Arc::new(CheckpointManager::new()),
        plan: Arc::new(Mutex::new(Vec::new())),
        subagent_runner: None,
        catalog: Some(ro_catalog),
        vm_state: Arc::new(Mutex::new(BTreeMap::new())),
        memory: Arc::new(MemoryStore::with_paths(
            tmp.path().join(".harness/memory.json"),
            None,
        )),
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
    let blocked = rw_tool.execute(json!({}), &ro_ctx);
    assert!(
        blocked.is_error && blocked.content.contains("read-only"),
        "non-read-only custom tool must be rejected at execution under ReadOnly policy"
    );

    let (_, all) = ToolRegistry::with_catalog(false, false, vec![ro_tool, rw_tool]);
    assert!(
        all.get("ro_check").is_some() && all.get("rw_deploy").is_some(),
        "custom tools can be loaded when writing is allowed"
    );

    // 2. Durable-memory recall refreshes on later prompts within the same AgentHarness session.
    let (client, requests) = recording_client("Ack.");
    let policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let mut harness = AgentHarness::new(
        client,
        policy.clone(),
        AgentConfig {
            stream: false,
            ..Default::default()
        },
    );
    harness.memory = Arc::new(MemoryStore::with_paths(
        tmp.path().join(".harness/mem-refresh.json"),
        None,
    ));
    let sink = CollectingEventSink::default();

    // Turn 1: no memory yet
    let _ = harness
        .run_prompt("Initial greeting", Vec::new(), &sink)
        .unwrap();
    // Save a memory mid-session
    harness
        .memory
        .save(
            "Database migrations must use sqlx offline mode",
            Some("db_rule".into()),
            vec!["db".into()],
            MemoryScope::Workspace,
            5,
        )
        .unwrap();
    // Turn 2 on the SAME harness gets the new memory, and keeps the same system prompt.
    let _ = harness
        .run_prompt("How should we run database migrations?", Vec::new(), &sink)
        .unwrap();
    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    let p1: Value = serde_json::from_str(&reqs[0].body).unwrap();
    let p2: Value = serde_json::from_str(&reqs[1].body).unwrap();
    assert!(!reqs[0].body.contains("sqlx offline mode"));
    let last = p2["messages"].as_array().unwrap().last().unwrap();
    assert!(last["content"]
        .as_str()
        .unwrap_or("")
        .contains("sqlx offline mode"));
    assert_eq!(p1["messages"][0], p2["messages"][0]);

    // 3. Subagent `model` alias resolves via loaded HarnessConfig `[profiles.<alias>]`.
    let mut cfg = HarnessConfig::default();
    cfg.profiles.insert(
        "fast-alias".into(),
        kestrel::config::ModelProfile {
            provider: Some("mock".into()),
            model: Some("echo".into()),
            ..Default::default()
        },
    );
    harness.set_harness_config(cfg);
    let ctx = harness.make_tool_context();
    let runner = ctx.subagent_runner.as_ref().expect("subagent runner");
    let reply = runner
        .run_subagent(
            &kestrel::tools::subagent_tool::SubagentSpec {
                prompt: "Hello via alias".into(),
                preset: None,
                role: Some("Alias Tester".into()),
                system_prompt: None,
                mode: "explore".into(),
                model: Some("fast-alias".into()),
                allowed_tools: vec![],
                max_steps: Some(2),
                ..Default::default()
            },
            1,
        )
        .unwrap();
    assert!(
        reply.contains("Echo: Hello via alias"),
        "expected subagent alias to resolve to mock://echo, got: {reply}"
    );
}
