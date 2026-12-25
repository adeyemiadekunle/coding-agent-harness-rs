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
