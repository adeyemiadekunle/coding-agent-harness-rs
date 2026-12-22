use coding_agent_harness::agent::{AgentConfig, AgentHarness, CollectingEventSink};
use coding_agent_harness::codemode::ExecutionMode;
use coding_agent_harness::context::compact_conversation;
use coding_agent_harness::llm::capabilities::{ModelCapabilities, ModelSpec};
use coding_agent_harness::llm::providers::subproc::ScriptedProvider;
use coding_agent_harness::llm::types::{
    CompletionResponse, ContentPart, Message, Role, StopReason, TokenUsage, ToolCall,
};
use coding_agent_harness::llm::LlmClient;
use coding_agent_harness::policy::{ActionKind, PermissionMode, WorkspacePolicy};
use coding_agent_harness::tools::ToolRegistry;
use serde_json::json;
use std::sync::Arc;
use tempfile::TempDir;

fn scripted_resp(parts: Vec<ContentPart>) -> CompletionResponse {
    let has_tc = parts.iter().any(|p| matches!(p, ContentPart::ToolCall(_)));
    CompletionResponse {
        message: Message {
            role: Role::Assistant,
            parts,
        },
        stop_reason: if has_tc {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        },
        usage: TokenUsage {
            input_tokens: 50,
            output_tokens: 20,
            reasoning_tokens: 0,
            cached_tokens: 0,
        },
        model: "scripted".into(),
        raw_provider: "mock".into(),
    }
}

#[test]
fn end_to_end_coding_agent_tools_undo_and_security() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("AGENTS.md"), "Always keep functions pure.\n").unwrap();
    std::fs::write(
        root.join("src/math.rs"),
        "pub fn double(x: i32) -> i32 {\n    x * 2\n}\n\npub fn triple(x: i32) -> i32 {\n    x * 2\n}\n",
    )
    .unwrap();

    let scripted = Arc::new(ScriptedProvider::new(vec![
        // Step 1: parallel read-only search (glob_files + grep_search)
        scripted_resp(vec![
            ContentPart::ToolCall(ToolCall {
                id: "c1".into(),
                name: "glob_files".into(),
                arguments: json!({"pattern": "**/*.rs"}),
                thought_signature: None,
            }),
            ContentPart::ToolCall(ToolCall {
                id: "c2".into(),
                name: "grep_search".into(),
                arguments: json!({"pattern": "fn triple"}),
                thought_signature: None,
            }),
        ]),
        // Step 2: read_file + task_plan
        scripted_resp(vec![
            ContentPart::ToolCall(ToolCall {
                id: "c3".into(),
                name: "read_file".into(),
                arguments: json!({"path": "src/math.rs"}),
                thought_signature: None,
            }),
            ContentPart::ToolCall(ToolCall {
                id: "c4".into(),
                name: "task_plan".into(),
                arguments: json!({"steps": [{"title": "Fix triple", "status": "in_progress"}]}),
                thought_signature: None,
            }),
        ]),
        // Step 3: ambiguous edit_file (`x * 2` matches twice!) -> agent self-corrects in Step 4
        scripted_resp(vec![ContentPart::ToolCall(ToolCall {
            id: "c5".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": "src/math.rs",
                "old_string": "x * 2",
                "new_string": "x * 3"
            }),
            thought_signature: None,
        })]),
        // Step 4: apply_patch updates src/math.rs and adds src/extra.rs
        scripted_resp(vec![ContentPart::ToolCall(ToolCall {
            id: "c6".into(),
            name: "apply_patch".into(),
            arguments: json!({
                "patch": "*** Begin Patch\n*** Update File: src/math.rs\n@@\n pub fn triple(x: i32) -> i32 {\n-    x * 2\n+    x * 3\n }\n*** Add File: src/extra.rs\n+pub fn quad(x: i32) -> i32 { x * 4 }\n*** End Patch"
            }),
            thought_signature: None,
        })]),
        // Step 5: subagent explore + bash verification
        scripted_resp(vec![
            ContentPart::ToolCall(ToolCall {
                id: "c7".into(),
                name: "subagent".into(),
                arguments: json!({"prompt": "Summarize files", "mode": "explore"}),
                thought_signature: None,
            }),
            ContentPart::ToolCall(ToolCall {
                id: "c8".into(),
                name: "bash".into(),
                arguments: json!({"command": "test -f src/extra.rs && echo verified"}),
                thought_signature: None,
            }),
        ]),
        // Subagent response (consumed by child harness)
        scripted_resp(vec![ContentPart::text(
            "Explored workspace: src/math.rs and src/extra.rs",
        )]),
        // Step 6: final parent response
        scripted_resp(vec![ContentPart::text("Fixed triple() and added quad().")]),
    ]));

    let spec = ModelSpec::parse("mock://scripted");
    let caps = ModelCapabilities::infer(&spec);
    let client = Arc::new(LlmClient::with_custom_provider(spec, caps, scripted));
    let policy = WorkspacePolicy::new(root.to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let cfg = AgentConfig {
        stream: false,
        execution_mode: ExecutionMode::Classic,
        ..Default::default()
    };
    let mut harness = AgentHarness::new(client, policy, cfg);
    let sink = CollectingEventSink::default();

    let final_out = harness
        .run_prompt("Fix triple() in src/math.rs", Vec::new(), &sink)
        .unwrap();
    assert!(final_out.contains("Fixed triple()"));

    // Verify AGENTS.md was discovered in the system prompt.
    assert!(harness.session.messages[0]
        .text_content()
        .contains("Always keep functions pure."));

    // Verify edits were applied.
    let math_now = std::fs::read_to_string(root.join("src/math.rs")).unwrap();
    assert!(math_now.contains("x * 3"));
    assert!(root.join("src/extra.rs").exists());

    // Verify /diff & /undo restore modified file and remove newly created file.
    let diffs = harness.checkpoints.diff_current_vs_last_turn();
    assert_eq!(diffs.len(), 2);
    let restored = harness.checkpoints.undo_last_turn().unwrap();
    assert_eq!(restored.len(), 2);
    let math_reverted = std::fs::read_to_string(root.join("src/math.rs")).unwrap();
    assert!(!math_reverted.contains("x * 3"));
    assert!(!root.join("src/extra.rs").exists());
}

#[test]
fn policy_blocks_path_traversal_and_readonly_writes() {
    let tmp = TempDir::new().unwrap();
    let ro_policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::ReadOnly).unwrap();

    assert!(ro_policy
        .resolve_workspace_path("../../etc/passwd")
        .is_err());
    assert!(ro_policy
        .check_action(&ActionKind::WriteFile(tmp.path().join("a.txt")))
        .is_err());
    assert!(ro_policy
        .check_action(&ActionKind::ShellCommand("echo hi".into()))
        .is_err());

    let ro_tools = ToolRegistry::read_only_tools();
    assert!(ro_tools.get("write_file").is_none());
    assert!(ro_tools.get("read_file").is_some());
}

#[test]
fn compaction_preserves_tool_call_and_tool_result_pairs() {
    let msgs = vec![
        Message::system("Sys"),
        Message::user("Old 1"),
        Message::assistant_text("Old reply 1"),
        Message::user("Old 2"),
        Message {
            role: Role::Assistant,
            parts: vec![ContentPart::ToolCall(ToolCall {
                id: "tc_1".into(),
                name: "read_file".into(),
                arguments: json!({"path": "a.rs"}),
                thought_signature: None,
            })],
        },
        Message::tool_result("tc_1", "read_file", "fn a() {}", false),
        Message::assistant_text("Done"),
    ];

    // keep_recent = 2 would land right on ToolResult; compaction must shift boundary so
    // ToolResult is never orphaned from its Assistant ToolCall.
    let compacted = compact_conversation(None, &msgs, 2).unwrap();
    assert_eq!(compacted[0].role, Role::System);
    assert_eq!(compacted[1].role, Role::User);
    assert!(compacted[1]
        .text_content()
        .contains("<conversation_summary>"));
    for (i, m) in compacted.iter().enumerate() {
        if m.role == Role::Tool {
            assert!(
                i > 0
                    && compacted[i - 1].role == Role::Assistant
                    && compacted[i - 1].has_tool_calls()
            );
        }
    }
}
