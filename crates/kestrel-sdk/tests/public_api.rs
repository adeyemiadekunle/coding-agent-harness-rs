//! Uses the SDK the way its documentation says to. If this no longer compiles without a change
//! here, programs built on the SDK break too, and the second number of the version has to go up.

use kestrel_sdk::{
    ClientOptions, ContentPart, CustomToolConfig, HarnessConfig, HarnessEvent, HeadlessHarness,
    HeadlessHarnessBuilder, HookConfig, HookEvent, LspServerConfig, McpServerConfig, ModelProfile,
    PermissionMode, SubagentPreset, TokenUsage, ToolContext, ToolDefinition, ToolOutput,
    TurnResult, WorkspacePolicy,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

#[test]
fn types_that_a_program_fills_in_can_get_new_fields() {
    let server = McpServerConfig {
        name: "files".into(),
        command: Some("files-mcp".into()),
        ..Default::default()
    };
    assert!(server.url.is_none() && server.copies.is_none());
    let hook = HookConfig {
        matcher: Some("bash".into()),
        ..HookConfig::new(HookEvent::PreToolUse, "true")
    };
    assert!(hook.matches_tool(Some("bash")));
    let tool = ToolDefinition {
        name: "clock".into(),
        ..Default::default()
    };
    assert!(tool.description.is_empty());
    let output = ToolOutput {
        content: "x".into(),
        ..Default::default()
    };
    assert!(!output.is_error);
    let _ = LspServerConfig {
        language: "zig".into(),
        ..Default::default()
    };
    let _ = CustomToolConfig {
        name: "x".into(),
        ..Default::default()
    };
    let _ = SubagentPreset {
        name: "x".into(),
        ..Default::default()
    };
    let _ = ModelProfile {
        model: Some("x".into()),
        ..Default::default()
    };
    let _ = HarnessConfig {
        stream: false,
        ..Default::default()
    };
    let _ = ClientOptions {
        base_url: Some("http://localhost".into()),
        ..Default::default()
    };
    let _ = TokenUsage {
        input_tokens: 1,
        ..Default::default()
    };
}

#[test]
fn a_tool_can_be_called_without_an_agent() {
    let dir = tempfile::tempdir().unwrap();
    let policy = WorkspacePolicy::new(dir.path().into(), PermissionMode::ReadOnly).unwrap();
    let context = ToolContext::new(policy);
    assert!(context.catalog.is_none());
}

#[test]
fn a_program_reads_events_and_results_with_room_for_more() {
    let dir = tempfile::tempdir().unwrap();
    let steps = Arc::new(Mutex::new(0));
    let mut harness: HeadlessHarness = HeadlessHarnessBuilder::new(dir.path())
        .model("mock://demo")
        .build()
        .unwrap();
    let counted = steps.clone();
    let result = harness
        .prompt_with_callback("hi", move |event| match event {
            HarnessEvent::StepStarted { step, .. } => *counted.lock().unwrap() = *step,
            HarnessEvent::TextDelta(_) => {}
            _ => {}
        })
        .unwrap();
    let TurnResult { reply, .. } = result;
    assert!(!reply.is_empty());
    assert!(*steps.lock().unwrap() > 0);
    assert!(matches!(ContentPart::text("x"), ContentPart::Text { .. }));

    // One JSON-RPC request, answered like `kestrel serve` does.
    let request = json!({ "jsonrpc": "2.0", "id": 1, "method": "models.list" });
    let answer = harness.handle_jsonrpc_line(&request.to_string()).unwrap();
    assert!(answer.contains("\"models\""), "{answer}");
}

#[test]
fn each_agent_uses_the_keys_of_its_own_project() {
    let project = |key: &str| {
        let dir = tempfile::TempDir::new().unwrap();
        // In two parts, so that nothing takes this for a real key.
        let line = format!("{}={key}\n", "ONLY_HERE_API_KEY");
        std::fs::write(dir.path().join(".env"), line).unwrap();
        dir
    };
    let (a, b) = (project("key-of-a"), project("key-of-b"));
    let build = |dir: &tempfile::TempDir| {
        HeadlessHarness::builder(dir.path())
            .model("mock/echo")
            .trust_workspace(true)
            .build()
            .unwrap()
    };
    let (mut first, mut second) = (build(&a), build(&b));
    for (agent, key) in [(&mut first, "key-of-a"), (&mut second, "key-of-b")] {
        let own = kestrel_sdk::ModelProfile {
            provider: Some("compatible".into()),
            model: Some("m".into()),
            api_key_env: Some("ONLY_HERE_API_KEY".into()),
            ..Default::default()
        };
        agent.add_custom_model("own", own);
        agent.switch_model("own").unwrap();
        let options = agent.inner().client.options();
        assert_eq!(options.api_key.as_deref(), Some(key));
    }
}

#[test]
fn an_answer_can_have_to_fit_a_schema() {
    use std::io::{Read, Write};
    let dir = tempfile::TempDir::new().unwrap();
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    // A model that always says the same.
    std::thread::spawn(move || {
        for stream in server.incoming() {
            let mut stream = stream.unwrap();
            let mut asked = String::new();
            while !asked.trim_end().ends_with('}') {
                let mut part = [0; 65536];
                let n = stream.read(&mut part).unwrap();
                asked.push_str(&String::from_utf8_lossy(&part[..n]));
            }
            let choice = r#"{"choices":[{"message":{"content":"[1, 2]"},"finish_reason":"stop"}]}"#;
            let length = choice.len();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n");
            stream.write_all((head + choice).as_bytes()).unwrap();
        }
    });
    let harness = HeadlessHarness::builder(dir.path()).model("openai/some-model");
    let harness = harness.base_url(url).api_key("made-up").stream(false);
    let mut harness = harness.build().unwrap();
    let schema = serde_json::json!({ "type": "array", "items": { "type": "integer" } });
    let turn = harness.prompt_for_json("Which?", &schema).unwrap();
    assert_eq!(turn.answer, Some(serde_json::json!([1, 2])));
    assert_eq!(harness.prompt("Which?").unwrap().answer, None);
    let bad = serde_json::json!({ "type": "text" });
    assert!(harness.prompt_for_json("hi", &bad).is_err());
}

#[test]
fn a_program_can_answer_questions_and_limit_the_cost() {
    use kestrel_sdk::{Question, TurnOutcome};
    let dir = tempfile::TempDir::new().unwrap();
    let mut harness = HeadlessHarness::builder(dir.path())
        .model("mock/echo")
        .max_cost_usd(1.0)
        .on_question(|question| question.options.last().cloned())
        .build()
        .unwrap();
    let approval = harness.inner().policy.approval.clone();
    let question = Question::new("Which?", vec!["A".into(), "B".into()]);
    assert!(approval.can_answer());
    assert_eq!(approval.ask(&question).as_deref(), Some("B"));

    assert_eq!(harness.prompt("hi").unwrap().outcome, TurnOutcome::Finished);
    let offered = |h: &HeadlessHarness| h.inner().tools.get("ask_user").is_some();
    assert!(offered(&harness));
    harness.inner_mut().session.total_cost_usd = 1.0;
    let limited = harness.prompt("hi").unwrap();
    assert_eq!(limited.outcome, TurnOutcome::SpendingLimit);
    harness.set_max_cost(None);
    assert_eq!(harness.prompt("hi").unwrap().outcome, TurnOutcome::Finished);
}

#[test]
fn code_is_suggested_at_the_cursor() {
    use kestrel_sdk::{Cursor, Part};
    use std::io::{Read, Write};
    let dir = tempfile::TempDir::new().unwrap();
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", server.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in server.incoming() {
            let mut stream = stream.unwrap();
            let mut asked = String::new();
            while !asked.ends_with('}') {
                let mut part = [0; 65536];
                let n = stream.read(&mut part).unwrap();
                asked.push_str(&String::from_utf8_lossy(&part[..n]));
            }
            assert!(asked.starts_with("POST /v1/fim/completions ") && asked.contains("fn b()"));
            let answer = r#"{"choices":[{"text":"b();"}],"usage":{"prompt_tokens":1000}}"#;
            let length = answer.len();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n");
            stream.write_all((head + answer).as_bytes()).unwrap();
        }
    });
    let config = dir.path().join("own.toml");
    let profile =
        "provider = \"openai\"\nmodel = \"small\"\napi_key = \"k\"\ninput_cost_per_m = 1000.0";
    let text = format!("[profiles.small]\n{profile}\nbase_url = \"{url}\"\n");
    std::fs::write(&config, text).unwrap();
    let builder = HeadlessHarness::builder(dir.path()).model("mock/echo");
    let builder = builder.config_path(&config).suggestion_model("small");
    let mut harness = builder.max_cost_usd(5.0).build().unwrap();
    let cursor = Cursor {
        path: "a.rs".into(),
        before: "let x = ".into(),
        after: ";\n".into(),
        others: vec![Part {
            path: "b.rs".into(),
            text: "fn b() {}".into(),
        }],
    };
    let found = harness.suggest(&cursor).unwrap();
    assert_eq!((found.text.as_deref(), found.cost_usd), (Some("b()"), 1.0));
    harness.set_max_cost(Some(1.0));
    assert!(harness.suggest(&cursor).is_err());
}
