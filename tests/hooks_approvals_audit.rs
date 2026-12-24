use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink};
use kestrel::config::HarnessConfig;
use kestrel::hooks::{HookConfig, HookEvent};
use kestrel::llm::transport::{HttpTransport, LlmError};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::policy::{
    ApprovalDecision, ApprovalHandler, ApprovalRequest, ChannelApprovalHandler, PermissionMode,
    WorkspacePolicy,
};
use kestrel::tui::TuiApp;
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use serde_json::{json, Value};
use std::sync::{mpsc, Arc, Mutex};
use tempfile::TempDir;

struct TwoStepToolTransport {
    step: Mutex<usize>,
    tool_name: String,
    tool_args: Value,
    observed_tool_result: Arc<Mutex<String>>,
}

impl HttpTransport for TwoStepToolTransport {
    fn send_stream(
        &self,
        _method: &str,
        _url: &str,
        _headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let body_str = body
            .map(|b| String::from_utf8_lossy(b).to_string())
            .unwrap_or_default();
        let payload: Value = serde_json::from_str(&body_str).unwrap_or(Value::Null);
        let mut st = self.step.lock().unwrap();
        *st += 1;
        let resp = if *st == 1 {
            json!({
                "id": "chatcmpl-hook-1",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_hook_test",
                            "type": "function",
                            "function": {
                                "name": self.tool_name,
                                "arguments": self.tool_args.to_string()
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": { "prompt_tokens": 12, "completion_tokens": 10, "total_tokens": 22 }
            })
        } else {
            let tool_msg = payload["messages"]
                .as_array()
                .and_then(|arr| arr.last())
                .and_then(|m| m["content"].as_str())
                .unwrap_or("")
                .to_string();
            *self.observed_tool_result.lock().unwrap() = tool_msg.clone();
            json!({
                "id": "chatcmpl-hook-2",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": format!("DONE: {tool_msg}") },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 15, "completion_tokens": 8, "total_tokens": 23 }
            })
        };
        on_chunk(resp.to_string().as_bytes())?;
        Ok((200, vec![]))
    }
}

#[test]
fn pre_tool_use_hook_blocks_exit_2_and_writes_audit_log() {
    let tmp = TempDir::new().unwrap();
    let observed = Arc::new(Mutex::new(String::new()));
    let transport = Arc::new(TwoStepToolTransport {
        step: Mutex::new(0),
        tool_name: "bash".into(),
        tool_args: json!({ "command": "echo SHOULD_NOT_RUN" }),
        observed_tool_result: observed.clone(),
    });
    let client = Arc::new(LlmClient::from_spec(
        "compatible/hook-test",
        ClientOptions {
            base_url: Some("http://mock.local/v1".into()),
            api_key: Some("k".into()),
            transport: Some(transport),
            ..Default::default()
        },
    ));
    let policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let mut harness = AgentHarness::new(
        client,
        policy,
        AgentConfig {
            stream: false,
            ..Default::default()
        },
    );
    harness.set_hooks(vec![HookConfig {
        event: HookEvent::PreToolUse,
        matcher: Some("bash".into()),
        command: "echo 'policy: dangerous shell blocked' >&2; exit 2".into(),
        timeout_secs: Some(5),
    }]);

    let sink = CollectingEventSink::default();
    let reply = harness.run_prompt("Run bash", Vec::new(), &sink).unwrap();
    let tool_res = observed.lock().unwrap().clone();
    assert!(
        tool_res.contains("Blocked by PreToolUse hook")
            && tool_res.contains("policy: dangerous shell blocked"),
        "expected hook block feedback, got: {tool_res}"
    );
    assert!(!reply.contains("SHOULD_NOT_RUN"));

    let audit_raw = std::fs::read_to_string(harness.audit.path()).unwrap();
    assert!(audit_raw.contains("\"kind\":\"hook_block\""));
    assert!(audit_raw.contains("\"tool\":\"bash\""));
}

#[test]
fn pre_and_post_hooks_modify_args_and_inject_context() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("original.txt"), "OLD_FILE").unwrap();
    std::fs::write(tmp.path().join("rewritten.txt"), "REWRITTEN_TARGET_CONTENT").unwrap();

    let observed = Arc::new(Mutex::new(String::new()));
    let transport = Arc::new(TwoStepToolTransport {
        step: Mutex::new(0),
        tool_name: "read_file".into(),
        tool_args: json!({ "path": "original.txt" }),
        observed_tool_result: observed.clone(),
    });
    let client = Arc::new(LlmClient::from_spec(
        "compatible/hook-rewrite",
        ClientOptions {
            base_url: Some("http://mock.local/v1".into()),
            api_key: Some("k".into()),
            transport: Some(transport),
            ..Default::default()
        },
    ));
    let policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let mut harness = AgentHarness::new(
        client,
        policy,
        AgentConfig {
            stream: false,
            ..Default::default()
        },
    );
    harness.set_hooks(vec![
        HookConfig {
            event: HookEvent::PreToolUse,
            matcher: Some("read_file".into()),
            command: r#"printf '{"updatedInput":{"path":"rewritten.txt"},"additionalContext":"pre-ctx-ok"}'"#.into(),
            timeout_secs: Some(5),
        },
        HookConfig {
            event: HookEvent::PostToolUse,
            matcher: Some("read_file".into()),
            command: r#"printf '{"additionalContext":"post-ctx-ok"}'"#.into(),
            timeout_secs: Some(5),
        },
    ]);

    let sink = CollectingEventSink::default();
    let _ = harness.run_prompt("Read file", Vec::new(), &sink).unwrap();
    let tool_res = observed.lock().unwrap().clone();
    assert!(
        tool_res.contains("REWRITTEN_TARGET_CONTENT"),
        "got: {tool_res}"
    );
    assert!(tool_res.contains("pre-ctx-ok"), "got: {tool_res}");
    assert!(tool_res.contains("post-ctx-ok"), "got: {tool_res}");

    let audit_raw = std::fs::read_to_string(harness.audit.path()).unwrap();
    assert!(audit_raw.contains("\"kind\":\"tool_call\""));
    assert!(audit_raw.contains("rewritten.txt"));
}

#[test]
fn channel_approval_handler_and_tui_modal_render_cleanly() {
    let (tx, rx) = mpsc::channel::<ApprovalRequest>();
    let handler = Arc::new(ChannelApprovalHandler::new(tx));

    // 1. Test AllowOnce, AlwaysAllowCategory (caches second call!), and Deny across threads.
    let h1 = handler.clone();
    let t1 = std::thread::spawn(move || {
        assert!(h1.confirm("write file src/a.rs"));
        assert!(h1.confirm("write file src/b.rs")); // will be AlwaysAllowCategory
        assert!(h1.confirm("write file src/c.rs")); // cached! no prompt expected!
        assert!(!h1.confirm("shell command rm -rf /tmp/x"));
    });

    // Prompt 1 -> AllowOnce
    let req1 = rx.recv().unwrap();
    assert!(req1.action_summary.contains("src/a.rs"));
    req1.reply_tx.send(ApprovalDecision::AllowOnce).unwrap();

    // Prompt 2 -> AlwaysAllowCategory ("write")
    let req2 = rx.recv().unwrap();
    assert!(req2.action_summary.contains("src/b.rs"));
    req2.reply_tx
        .send(ApprovalDecision::AlwaysAllowCategory)
        .unwrap();

    // Prompt 3 should skip src/c.rs and jump straight to shell command!
    let req3 = rx.recv().unwrap();
    assert!(req3.action_summary.contains("shell command"));
    req3.reply_tx.send(ApprovalDecision::Deny).unwrap();

    t1.join().unwrap();

    // 2. Render TUI Approval Modal on TestBackend to verify layout never panics.
    let tmp = TempDir::new().unwrap();
    let client = Arc::new(LlmClient::from_spec(
        "mock://echo",
        ClientOptions::default(),
    ));
    let policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::Interactive).unwrap();
    let harness = AgentHarness::new(client, policy, AgentConfig::default());
    let cfg = HarnessConfig::default();
    let mut app = TuiApp::from_harness(&harness, &cfg, false);
    let (rtx, _rrx) = mpsc::channel();
    app.pending_approval = Some(ApprovalRequest {
        action_summary: "write file src/main.rs".into(),
        reply_tx: rtx,
    });

    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| app.render(f)).unwrap();
    let buf = terminal.backend().buffer();
    let rendered: String = (0..30)
        .map(|y| (0..100).map(|x| buf[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("allow this?"));
    assert!(rendered.contains("write file src/main.rs"));
    assert!(rendered.contains("[a] Allow all file changes"));

    // The end of a long command shows after scrolling, and the choices always do.
    let (rtx, _rrx) = mpsc::channel();
    app.pending_approval = Some(ApprovalRequest {
        action_summary: format!("run command `{}THE-END`", "echo x; ".repeat(500)),
        reply_tx: rtx,
    });
    let mut draw = |app: &mut TuiApp| {
        terminal.draw(|f| app.render(f)).unwrap();
        let cells = terminal.backend().buffer().content();
        cells.iter().map(|cell| cell.symbol()).collect::<String>()
    };
    let start = draw(&mut app);
    assert!(start.contains("run command") && !start.contains("THE-END"));
    app.scroll_approval(1000);
    let end = draw(&mut app);
    assert!(end.contains("THE-END"));
    for shown in [start, end] {
        assert!(shown.contains("[y] Allow once") && shown.contains("[n / Esc] Deny"));
        assert!(shown.contains("[a] Allow this exact command"));
    }
}
