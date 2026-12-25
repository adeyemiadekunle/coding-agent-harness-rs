use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink, HarnessEvent};
use kestrel::llm::capabilities::{ModelSpec, ProviderKind, ToolCallMode};
use kestrel::llm::transport::{classify_http_error, HttpTransport, LlmError};
use kestrel::llm::types::{
    CompletionRequest, ContentPart, Message, Role, StopReason, ToolDefinition,
};
use kestrel::llm::{ClientOptions, KeyCheck, LlmClient};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

#[derive(Debug, Clone)]
struct RecordedRequest {
    path: String,
    body: Value,
}

#[derive(Clone)]
struct MockResponse {
    status: u16,
    content_type: &'static str,
    body: String,
}

/// In-memory HTTP/SSE/NDJSON transport that streams responses in 9-byte chunks
/// to exercise incremental framing without binding OS sockets.
struct MockHttpTransport {
    responses: Mutex<VecDeque<MockResponse>>,
    recorded: Mutex<Vec<RecordedRequest>>,
}

impl MockHttpTransport {
    fn new(responses: Vec<MockResponse>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into_iter().collect()),
            recorded: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.recorded.lock().unwrap().clone()
    }
}

impl HttpTransport for MockHttpTransport {
    fn send_stream(
        &self,
        _method: &str,
        url: &str,
        _headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let path = url
            .strip_prefix("http://mock.local")
            .unwrap_or(url)
            .to_string();
        let body_val = body
            .and_then(|b| serde_json::from_slice::<Value>(b).ok())
            .unwrap_or(Value::Null);
        self.recorded.lock().unwrap().push(RecordedRequest {
            path,
            body: body_val,
        });

        let resp = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| LlmError::Transport("MockHttpTransport queue exhausted".into()))?;
        let resp_headers = vec![("Content-Type".to_string(), resp.content_type.to_string())];

        if resp.status >= 400 {
            return Err(classify_http_error(resp.status, &resp_headers, &resp.body));
        }

        for chunk in resp.body.as_bytes().chunks(9) {
            on_chunk(chunk)?;
        }
        Ok((resp.status, resp_headers))
    }
}

fn sample_tools() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "read_file".into(),
        description: "Read a file".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" }
            },
            "required": ["path"],
            "$schema": "http://json-schema.org/draft-07/schema#",
            "additionalProperties": false
        }),
    }]
}

#[test]
fn openai_chat_sse_and_reasoning_o3_and_deepseek() {
    let sse_1 = concat!(
        "data: {\"id\":\"1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_abc\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"\"}}]}}]}\n\n",
        "data: {\"id\":\"1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\\\"README.md\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"id\":\"1\",\"model\":\"gpt-4o\",\"choices\":[],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":10}}\n\n",
        "data: [DONE]\n\n"
    );
    let tr = MockHttpTransport::new(vec![MockResponse {
        status: 200,
        content_type: "text/event-stream",
        body: sse_1.to_string(),
    }]);

    let client = LlmClient::from_spec(
        "openai/gpt-4o",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("sk-test".into()),
            transport: Some(tr.clone()),
            ..Default::default()
        },
    );
    let mut req = CompletionRequest::new("gpt-4o", vec![Message::user("Read README.md")]);
    req.tools = sample_tools();

    let (resp, used_fallback) = client.complete(&req, None).unwrap();
    assert!(!used_fallback);
    assert_eq!(resp.stop_reason, StopReason::ToolUse);
    assert_eq!(resp.message.tool_calls().len(), 1);
    assert_eq!(resp.message.tool_calls()[0].name, "read_file");
    assert_eq!(resp.message.tool_calls()[0].arguments["path"], "README.md");

    // Verify o3 reasoning model uses `developer` role, `max_completion_tokens`, and omits `temperature`.
    let o3_tr = MockHttpTransport::new(vec![MockResponse {
        status: 200,
        content_type: "application/json",
        body: json!({
            "model": "o3",
            "choices": [{"message": {"role": "assistant", "content": "Done."}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })
        .to_string(),
    }]);
    let o3_client = LlmClient::from_spec(
        "openai/o3",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("sk-test".into()),
            transport: Some(o3_tr.clone()),
            ..Default::default()
        },
    );
    let mut o3_req = CompletionRequest::new(
        "o3",
        vec![Message::system("Follow rules."), Message::user("Hi")],
    );
    o3_req.stream = false;
    let _ = o3_client.complete(&o3_req, None).unwrap();
    let reqs = o3_tr.requests();
    assert_eq!(reqs[0].body["messages"][0]["role"], "developer");
    assert!(reqs[0].body.get("max_completion_tokens").is_some());
    assert!(reqs[0].body.get("temperature").is_none());

    // Verify DeepSeek `reasoning_content` round-trips in assistant messages.
    let ds_tr = MockHttpTransport::new(vec![MockResponse {
        status: 200,
        content_type: "application/json",
        body: json!({
            "model": "deepseek-flash",
            "choices": [{"message": {"role": "assistant", "content": "Ok"}, "finish_reason": "stop"}]
        })
        .to_string(),
    }]);
    let ds_client = LlmClient::from_spec(
        "deepseek/deepseek-flash",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("ds-test".into()),
            transport: Some(ds_tr.clone()),
            ..Default::default()
        },
    );
    let mut ds_req = CompletionRequest::new(
        "deepseek-flash",
        vec![
            Message::user("Q1"),
            Message {
                role: Role::Assistant,
                parts: vec![
                    ContentPart::Thinking {
                        text: "step 1".into(),
                        signature: None,
                    },
                    ContentPart::text("A1"),
                ],
            },
            Message::user("Q2"),
        ],
    );
    ds_req.stream = false;
    let _ = ds_client.complete(&ds_req, None).unwrap();
    let ds_reqs = ds_tr.requests();
    assert_eq!(
        ds_reqs[0].body["messages"][1]["reasoning_content"],
        "step 1"
    );
}

#[test]
fn openai_responses_api_round_trip() {
    let tr = MockHttpTransport::new(vec![
        MockResponse {
            status: 200,
            content_type: "application/json",
            body: json!({
                "model": "gpt-6.3-astra",
                "output": [
                    {"type": "reasoning", "summary": [{"text": "checking file"}]},
                    {"type": "function_call", "call_id": "fc_1", "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}"}
                ],
                "usage": {"input_tokens": 30, "output_tokens": 12}
            })
            .to_string(),
        },
        MockResponse {
            status: 200,
            content_type: "application/json",
            body: json!({
                "model": "gpt-6.3-astra",
                "output": [
                    {"type": "message", "content": [{"type": "output_text", "text": "Looked at src/lib.rs."}]}
                ],
                "usage": {"input_tokens": 40, "output_tokens": 8}
            })
            .to_string(),
        },
    ]);

    let client = LlmClient::from_spec(
        "openai-responses/gpt-6.3-astra",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("sk-test".into()),
            transport: Some(tr.clone()),
            ..Default::default()
        },
    );
    let mut req = CompletionRequest::new(
        "gpt-6.3-astra",
        vec![Message::system("Sys"), Message::user("Hi")],
    );
    req.stream = false;
    req.tools = sample_tools();
    let (r1, _) = client.complete(&req, None).unwrap();
    assert_eq!(r1.message.tool_calls().len(), 1);
    assert_eq!(r1.message.thinking_content(), "checking file");

    req.messages.push(r1.message);
    req.messages.push(Message::tool_result(
        "fc_1",
        "read_file",
        "fn ok() {}",
        false,
    ));
    let (r2, _) = client.complete(&req, None).unwrap();
    assert_eq!(r2.message.text_content(), "Looked at src/lib.rs.");

    let sent = tr.requests();
    assert_eq!(sent[0].path, "/responses");
    assert_eq!(sent[1].body["input"][2]["type"], "function_call_output");
    assert_eq!(sent[1].body["input"][2]["call_id"], "fc_1");
}

#[test]
fn anthropic_messages_sse_thinking_signature_and_tool_use() {
    let sse_1 = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-20250514\",\"usage\":{\"input_tokens\":50}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Inspecting.\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_xyz\"}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":25}}\n\n"
    );
    let sse_2 = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-20250514\",\"usage\":{\"input_tokens\":70}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"All good.\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n"
    );

    let tr = MockHttpTransport::new(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: sse_1.to_string(),
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: sse_2.to_string(),
        },
    ]);

    let client = LlmClient::from_spec(
        "anthropic/claude-sonnet-4-20250514",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("ant-test".into()),
            transport: Some(tr.clone()),
            ..Default::default()
        },
    );
    let mut req = CompletionRequest::new(
        "claude-sonnet-4-20250514",
        vec![Message::system("Sys"), Message::user("Check a.rs")],
    );
    req.tools = sample_tools();
    req.thinking_budget_tokens = Some(2048);

    let (r1, _) = client.complete(&req, None).unwrap();
    assert_eq!(r1.stop_reason, StopReason::ToolUse);
    assert_eq!(r1.message.thinking_content(), "Inspecting.");

    req.messages.push(r1.message);
    req.messages.push(Message::tool_result(
        "toolu_1",
        "read_file",
        "fn a() {}",
        false,
    ));
    let (r2, _) = client.complete(&req, None).unwrap();
    assert_eq!(r2.message.text_content(), "All good.");

    let sent = tr.requests();
    assert_eq!(
        sent[1].body["messages"][1]["content"][0]["type"],
        "thinking"
    );
    assert_eq!(
        sent[1].body["messages"][1]["content"][0]["signature"],
        "sig_xyz"
    );
    assert_eq!(sent[1].body["messages"][2]["role"], "user");
    assert_eq!(
        sent[1].body["messages"][2]["content"][0]["type"],
        "tool_result"
    );
}

#[test]
fn gemini_sse_schema_sanitization_thought_signature_and_function_response() {
    let sse_1 = format!(
        "data: {}\n\n",
        json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        {"thought": true, "text": "Need to read file", "thoughtSignature": "gem_sig_1"},
                        {"functionCall": {"name": "read_file", "args": {"path": "b.rs"}}, "thoughtSignature": "gem_sig_2"}
                    ]
                },
                "finishReason": "STOP"
            }],
            "usageMetadata": {"promptTokenCount": 15, "candidatesTokenCount": 10, "thoughtsTokenCount": 4}
        })
    );
    let sse_2 = format!(
        "data: {}\n\n",
        json!({
            "candidates": [{
                "content": {"role": "model", "parts": [{"text": "Read b.rs."}]},
                "finishReason": "STOP"
            }]
        })
    );

    let tr = MockHttpTransport::new(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: sse_1,
        },
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: sse_2,
        },
    ]);

    let client = LlmClient::from_spec(
        "gemini/gemini-2.5-pro",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("gem-test".into()),
            transport: Some(tr.clone()),
            ..Default::default()
        },
    );
    let mut req = CompletionRequest::new("gemini-2.5-pro", vec![Message::user("Read b.rs")]);
    req.tools = sample_tools();

    let (r1, _) = client.complete(&req, None).unwrap();
    assert_eq!(r1.message.tool_calls().len(), 1);
    assert_eq!(
        r1.message.tool_calls()[0].thought_signature.as_deref(),
        Some("gem_sig_2")
    );

    req.messages.push(r1.message);
    req.messages.push(Message::tool_result(
        "gemini_call_1",
        "read_file",
        "fn b() {}",
        false,
    ));
    let (r2, _) = client.complete(&req, None).unwrap();
    assert_eq!(r2.message.text_content(), "Read b.rs.");

    let sent = tr.requests();
    let decl_params = &sent[0].body["tools"][0]["functionDeclarations"][0]["parameters"];
    assert!(decl_params.get("$schema").is_none());
    assert!(decl_params.get("additionalProperties").is_none());
    assert_eq!(
        sent[1].body["contents"][1]["parts"][1]["thoughtSignature"],
        "gem_sig_2"
    );
    assert_eq!(sent[1].body["contents"][2]["role"], "user");
    assert!(sent[1].body["contents"][2]["parts"][0]
        .get("functionResponse")
        .is_some());
}

#[test]
fn ollama_native_ndjson_streaming_with_object_tool_args() {
    let ndjson = concat!(
        "{\"message\":{\"role\":\"assistant\",\"thinking\":\"Planning...\"},\"done\":false}\n",
        "{\"message\":{\"role\":\"assistant\",\"content\":\"\",\"tool_calls\":[{\"function\":{\"name\":\"read_file\",\"arguments\":{\"path\":\"Cargo.toml\"}}}]},\"done\":true,\"prompt_eval_count\":12,\"eval_count\":7}\n"
    );
    let tr = MockHttpTransport::new(vec![MockResponse {
        status: 200,
        content_type: "application/x-ndjson",
        body: ndjson.to_string(),
    }]);

    let client = LlmClient::from_spec(
        "ollama/qwen2.5-coder:32b",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            transport: Some(tr),
            ..Default::default()
        },
    );
    let mut req =
        CompletionRequest::new("qwen2.5-coder:32b", vec![Message::user("Read Cargo.toml")]);
    req.tools = sample_tools();
    let (resp, _) = client.complete(&req, None).unwrap();
    assert_eq!(resp.message.thinking_content(), "Planning...");
    assert_eq!(resp.message.tool_calls().len(), 1);
    assert_eq!(resp.message.tool_calls()[0].arguments["path"], "Cargo.toml");
    assert_eq!(resp.usage.input_tokens, 12);
    assert_eq!(resp.usage.output_tokens, 7);
}

#[test]
fn auto_mode_fallback_on_http_400_unsupported_tools() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("hello.txt"), "world\n").unwrap();

    let tr = MockHttpTransport::new(vec![
        // Request 1: server rejects `tools`
        MockResponse {
            status: 400,
            content_type: "application/json",
            body: json!({"error": {"message": "Model does not support tools"}}).to_string(),
        },
        // Request 2 (automatic XML retry): model emits <tool_call>
        MockResponse {
            status: 200,
            content_type: "application/json",
            body: json!({
                "model": "tiny-text-model",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "<tool_call>{\"name\":\"read_file\",\"arguments\":{\"path\":\"hello.txt\"}}</tool_call>"
                    },
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        },
        // Request 3: final answer after receiving <tool_result>
        MockResponse {
            status: 200,
            content_type: "application/json",
            body: json!({
                "model": "tiny-text-model",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "The file contains: world"
                    },
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        },
    ]);

    let client = Arc::new(LlmClient::from_spec(
        "compatible/tiny-text-model",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            transport: Some(tr.clone()),
            ..Default::default()
        },
    ));
    let policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let cfg = AgentConfig {
        stream: false,
        ..Default::default()
    };
    let mut harness = AgentHarness::new(client, policy, cfg);
    let sink = CollectingEventSink::default();

    let out = harness
        .run_prompt("Read hello.txt", Vec::new(), &sink)
        .unwrap();
    assert!(out.contains("world"));

    let events = sink.events.lock().unwrap();
    assert!(events
        .iter()
        .any(|e| matches!(e, HarnessEvent::FallbackActivated { .. })));

    let sent = tr.requests();
    assert_eq!(sent.len(), 3);
    assert!(sent[0].body.get("tools").is_some());
    assert!(sent[1].body.get("tools").is_none());
    assert!(sent[1].body["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("<tools>"));
    assert!(
        sent[2].body["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("<tool_result")
    );
}

#[test]
fn open_weight_text_tool_call_extraction_in_auto_mode() {
    let tr = MockHttpTransport::new(vec![MockResponse {
        status: 200,
        content_type: "application/json",
        body: json!({
            "model": "qwen2.5-7b",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "<think>Let's list dir</think>\n<tool_call>\n{\"name\":\"read_file\",\"arguments\":{\"path\":\"lib.rs\"}}\n</tool_call>"
                },
                "finish_reason": "stop"
            }]
        })
        .to_string(),
    }]);

    let client = LlmClient::from_spec(
        "compatible/qwen2.5-7b",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            transport: Some(tr),
            ..Default::default()
        },
    );
    let mut req = CompletionRequest::new("qwen2.5-7b", vec![Message::user("Read lib.rs")]);
    req.stream = false;
    req.tools = sample_tools();

    let (resp, _) = client.complete(&req, None).unwrap();
    assert_eq!(resp.stop_reason, StopReason::ToolUse);
    assert_eq!(resp.message.thinking_content(), "Let's list dir");
    assert_eq!(resp.message.tool_calls().len(), 1);
    assert_eq!(resp.message.tool_calls()[0].name, "read_file");
}

#[test]
fn non_tool_model_executes_codemode_xml_fence() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("alpha.txt"), "hello code mode").unwrap();

    let tr = MockHttpTransport::new(vec![
        MockResponse {
            status: 200,
            content_type: "application/json",
            body: json!({
                "model": "plain-text-llm",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "<think>I'll run a Code Mode script</think>\n<code_mode>\nlet f = tools.read_file({ path: 'alpha.txt' });\nreturn f.trim();\n</code_mode>"
                    },
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        },
        MockResponse {
            status: 200,
            content_type: "application/json",
            body: json!({
                "model": "plain-text-llm",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "Verified alpha.txt via Code Mode."
                    },
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        },
    ]);

    let client = Arc::new(LlmClient::from_spec(
        "compatible/plain-text-llm",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            tool_mode_override: Some(kestrel::llm::capabilities::ToolCallMode::PromptXml),
            transport: Some(tr.clone()),
            ..Default::default()
        },
    ));
    let policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let cfg = AgentConfig {
        stream: false,
        ..Default::default()
    };
    let mut harness = AgentHarness::new(client, policy, cfg);
    let sink = CollectingEventSink::default();

    let out = harness
        .run_prompt("Check alpha.txt", Vec::new(), &sink)
        .unwrap();
    assert!(out.contains("Verified alpha.txt"));

    let sent = tr.requests();
    assert!(
        sent[1].body["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("hello code mode")
    );
}

#[test]
fn gemma_system_restricted_merge_first_user_and_strict_alternation() {
    let tr = MockHttpTransport::new(vec![MockResponse {
        status: 200,
        content_type: "application/json",
        body: json!({
            "model": "gemma-2-9b-it",
            "choices": [{"message": {"role": "assistant", "content": "Hi!"}, "finish_reason": "stop"}]
        })
        .to_string(),
    }]);

    let client = LlmClient::from_spec(
        "compatible/gemma-2-9b-it",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            transport: Some(tr.clone()),
            ..Default::default()
        },
    );
    let mut req = CompletionRequest::new(
        "gemma-2-9b-it",
        vec![
            Message::system("System rule."),
            Message::user("Part 1"),
            Message::user("Part 2"),
        ],
    );
    req.stream = false;
    let _ = client.complete(&req, None).unwrap();

    let sent = tr.requests();
    let msgs = sent[0].body["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["role"], "user");
    let content = msgs[0]["content"].as_str().unwrap();
    assert!(content.contains("<system_instructions>\nSystem rule.\n</system_instructions>"));
    assert!(content.contains("Part 1"));
    assert!(content.contains("Part 2"));
}

#[test]
fn local_cli_subprocess_model_cmd_provider() {
    let client = LlmClient::from_spec(
        "cmd://printf 'Subprocess reply ready'",
        ClientOptions::default(),
    );
    let req = CompletionRequest::new("cmd", vec![Message::user("Hello")]);
    let (resp, _) = client.complete(&req, None).unwrap();
    assert_eq!(resp.message.text_content(), "Subprocess reply ready");
}

#[test]
fn hot_swap_models_mid_session() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("note.txt"), "alpha\n").unwrap();

    let ant_tr = MockHttpTransport::new(vec![
        MockResponse {
            status: 200,
            content_type: "application/json",
            body: json!({
                "model": "claude-sonnet-4-20250514",
                "content": [
                    {"type": "thinking", "thinking": "Reading note", "signature": "sig1"},
                    {"type": "tool_use", "id": "t1", "name": "read_file", "input": {"path": "note.txt"}}
                ],
                "stop_reason": "tool_use"
            })
            .to_string(),
        },
        MockResponse {
            status: 200,
            content_type: "application/json",
            body: json!({
                "model": "claude-sonnet-4-20250514",
                "content": [{"type": "text", "text": "Read alpha."}],
                "stop_reason": "end_turn"
            })
            .to_string(),
        },
    ]);

    let ollama_tr = MockHttpTransport::new(vec![MockResponse {
        status: 200,
        content_type: "application/x-ndjson",
        body: "{\"message\":{\"role\":\"assistant\",\"content\":\"Continued on Ollama!\"},\"done\":true}\n"
            .to_string(),
    }]);

    let client = Arc::new(LlmClient::from_spec(
        "anthropic/claude-sonnet-4-20250514",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("ant-key".into()),
            transport: Some(ant_tr),
            ..Default::default()
        },
    ));
    let policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let cfg = AgentConfig {
        stream: false,
        ..Default::default()
    };
    let mut harness = AgentHarness::new(client, policy, cfg);
    let sink = CollectingEventSink::default();

    let r1 = harness
        .run_prompt("Read note.txt", Vec::new(), &sink)
        .unwrap();
    assert_eq!(r1, "Read alpha.");

    harness
        .switch_model(
            "ollama/qwen2.5-coder:32b",
            ClientOptions {
                base_url: Some("http://mock.local".into()),
                transport: Some(ollama_tr),
                ..Default::default()
            },
        )
        .unwrap();

    let r2 = harness.run_prompt("Summarize", Vec::new(), &sink).unwrap();
    assert_eq!(r2, "Continued on Ollama!");
    assert_eq!(harness.session.turns_completed, 2);
}

#[test]
fn meta_llama_api_and_openai_reasoning_effort_headers() {
    struct HeaderTransport {
        urls: Mutex<Vec<String>>,
        headers: Mutex<Vec<Vec<(String, String)>>>,
        bodies: Mutex<Vec<Value>>,
    }
    impl HttpTransport for HeaderTransport {
        fn send_stream(
            &self,
            _method: &str,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<&[u8]>,
            _timeout_secs: u64,
            on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
        ) -> Result<(u16, Vec<(String, String)>), LlmError> {
            self.urls.lock().unwrap().push(url.to_string());
            self.headers.lock().unwrap().push(
                headers
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                    .collect(),
            );
            let parsed: Value = body
                .and_then(|b| serde_json::from_slice(b).ok())
                .unwrap_or(Value::Null);
            self.bodies.lock().unwrap().push(parsed);
            let resp = json!({
                "choices": [{
                    "message": { "role": "assistant", "content": "Meta OK" },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 10, "completion_tokens": 2 }
            })
            .to_string();
            on_chunk(resp.as_bytes())?;
            Ok((
                200,
                vec![("content-type".into(), "application/json".into())],
            ))
        }
    }

    let tr = Arc::new(HeaderTransport {
        urls: Mutex::new(Vec::new()),
        headers: Mutex::new(Vec::new()),
        bodies: Mutex::new(Vec::new()),
    });
    let client = LlmClient::from_spec(
        "meta/muse-spark-1.3",
        ClientOptions {
            api_key: Some("meta-secret-123".into()),
            extra_headers: std::collections::BTreeMap::from([(
                "X-Env".to_string(),
                "prod".to_string(),
            )]),
            transport: Some(tr.clone()),
            ..Default::default()
        },
    );
    let mut req = CompletionRequest::new("muse-spark-1.3", vec![Message::user("hi")]);
    req.stream = false;
    req.max_tokens = Some(128);
    req.thinking_budget_tokens = Some(4096);
    let (resp, _) = client.complete(&req, None).unwrap();

    assert_eq!(resp.message.text_content(), "Meta OK");
    let url = &tr.urls.lock().unwrap()[0];
    assert_eq!(url, "https://api.meta.ai/v1/chat/completions");
    let hdrs = &tr.headers.lock().unwrap()[0];
    assert!(hdrs
        .iter()
        .any(|(k, v)| k == "Authorization" && v == "Bearer meta-secret-123"));
    assert!(hdrs.iter().any(|(k, v)| k == "X-Env" && v == "prod"));
    assert_eq!(tr.bodies.lock().unwrap()[0]["reasoning_effort"], "medium");
}

#[test]
fn anthropic_prompt_caching_and_custom_headers() {
    struct AntHeaderTransport {
        headers: Mutex<Vec<Vec<(String, String)>>>,
        bodies: Mutex<Vec<Value>>,
    }
    impl HttpTransport for AntHeaderTransport {
        fn send_stream(
            &self,
            _method: &str,
            _url: &str,
            headers: &[(&str, &str)],
            body: Option<&[u8]>,
            _timeout_secs: u64,
            on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
        ) -> Result<(u16, Vec<(String, String)>), LlmError> {
            self.headers.lock().unwrap().push(
                headers
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                    .collect(),
            );
            let parsed: Value = body
                .and_then(|b| serde_json::from_slice(b).ok())
                .unwrap_or(Value::Null);
            self.bodies.lock().unwrap().push(parsed);
            let resp = json!({
                "content": [{ "type": "text", "text": "Cached!" }],
                "stop_reason": "end_turn",
                "usage": {
                    "input_tokens": 20,
                    "cache_creation_input_tokens": 100,
                    "cache_read_input_tokens": 50,
                    "output_tokens": 5
                }
            })
            .to_string();
            on_chunk(resp.as_bytes())?;
            Ok((
                200,
                vec![("content-type".into(), "application/json".into())],
            ))
        }
    }

    let tr = Arc::new(AntHeaderTransport {
        headers: Mutex::new(Vec::new()),
        bodies: Mutex::new(Vec::new()),
    });
    let client = LlmClient::from_spec(
        "anthropic/claude-sonnet-4-20250514",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("ant-key".into()),
            extra_headers: std::collections::BTreeMap::from([(
                "X-Tenant".to_string(),
                "acme".to_string(),
            )]),
            transport: Some(tr.clone()),
            ..Default::default()
        },
    );
    let mut req = CompletionRequest::new(
        "anthropic/claude-sonnet-4-20250514",
        vec![Message::system("You are helpful."), Message::user("hello")],
    );
    req.tools = vec![ToolDefinition {
        name: "read_file".into(),
        description: "Read a file".into(),
        parameters: json!({"type": "object"}),
    }];
    req.stream = false;
    req.max_tokens = Some(128);
    let (resp, _) = client.complete(&req, None).unwrap();

    // Anthropic reports cache reads separately; `input_tokens` is the whole prompt.
    assert_eq!(resp.usage.input_tokens, 170);
    assert_eq!(resp.usage.cached_tokens, 50);
    let body = &tr.bodies.lock().unwrap()[0];
    assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(body["tools"][0]["cache_control"]["type"], "ephemeral");
    // The conversation is cached up to its end, so that the next step does not pay for it again.
    let last = body["messages"].as_array().unwrap().last().unwrap();
    let block = last["content"].as_array().unwrap().last().unwrap();
    assert_eq!(block["cache_control"]["type"], "ephemeral");
    let marks = body.to_string().matches("cache_control").count();
    assert!(marks <= 4, "Anthropic allows four, not {marks}");
    let hdrs = &tr.headers.lock().unwrap()[0];
    assert!(hdrs.iter().any(|(k, v)| k == "X-Tenant" && v == "acme"));
}

#[test]
fn xml_stream_filter_hides_think_and_tool_call_tags() {
    use kestrel::llm::react_xml::XmlStreamFilter;
    use kestrel::llm::types::StreamEvent;
    let mut filter = XmlStreamFilter::default();
    let chunks = [
        "<th",
        "ink>internal reasoning",
        "</think>Hello ",
        "<tool_",
        "call>{\"name\":\"read_file\"}</tool_call>",
        "world!",
    ];
    let mut text_out = String::new();
    let mut think_out = String::new();
    for c in chunks {
        for ev in filter.push(c) {
            match ev {
                StreamEvent::TextDelta(t) => text_out.push_str(&t),
                StreamEvent::ThinkingDelta(th) => think_out.push_str(&th),
                _ => {}
            }
        }
    }
    for ev in filter.finish() {
        match ev {
            StreamEvent::TextDelta(t) => text_out.push_str(&t),
            StreamEvent::ThinkingDelta(th) => think_out.push_str(&th),
            _ => {}
        }
    }
    assert_eq!(text_out, "Hello world!");
    assert_eq!(think_out, "internal reasoning");
}

#[test]
fn streamlined_seven_core_providers_and_custom_models_work_cleanly() {
    use kestrel::config::{HarnessConfig, ModelProfile};
    use kestrel::llm::capabilities::{
        builtin_model_catalog, ModelCapabilities, ModelSpec, ProviderKind,
    };

    let cases = [
        ("gemini/gemini-4-neon", ProviderKind::Gemini),
        ("openai/gpt-6.2-sol", ProviderKind::OpenAi),
        (
            "openai-responses/gpt-6.3-astra",
            ProviderKind::OpenAiResponses,
        ),
        ("anthropic/claude-sonnet-5-6", ProviderKind::Anthropic),
        ("grok/grok-4.7", ProviderKind::Xai),
        ("xai/grok-4.3", ProviderKind::Xai),
        ("nvidia/qwen/qwen4-35b-a3b", ProviderKind::Nvidia),
        ("meta/muse-spark-1.3", ProviderKind::Meta),
        ("deepseek/deepseek-flash", ProviderKind::DeepSeek),
        ("openseek/deepseek-v4-pro", ProviderKind::DeepSeek),
        (
            "openrouter/anthropic/claude-opus-5.6",
            ProviderKind::OpenRouter,
        ),
    ];
    for (spec, expected_provider) in cases {
        let parsed = ModelSpec::parse(spec);
        let caps = ModelCapabilities::infer(&parsed);
        assert_eq!(caps.provider, expected_provider, "spec={spec}");
    }

    // Verify curated catalog covers every hosted provider
    let catalog = builtin_model_catalog();
    for prov in [
        ProviderKind::Gemini,
        ProviderKind::OpenAi,
        ProviderKind::Anthropic,
        ProviderKind::Xai,
        ProviderKind::Nvidia,
        ProviderKind::Meta,
        ProviderKind::DeepSeek,
        ProviderKind::OpenRouter,
    ] {
        assert!(
            catalog.iter().any(|e| e.provider == prov),
            "missing curated catalog entries for {prov}"
        );
    }

    // Verify user custom model add/load/remove round-trip
    let tmp = TempDir::new().unwrap();
    let toml_path = tmp.path().join("harness.toml");
    HarnessConfig::add_custom_model(
        &toml_path,
        "my-local-qwen",
        ModelProfile {
            provider: Some("compatible".into()),
            model: Some("qwen3-coder-32b".into()),
            base_url: Some("http://127.0.0.1:8080/v1".into()),
            context_window: Some(65_536),
            notes: Some("Local vLLM coding server".into()),
            ..Default::default()
        },
    )
    .unwrap();

    let cfg = HarnessConfig::load(Some(&toml_path), tmp.path()).unwrap();
    let custom = cfg
        .all_models()
        .into_iter()
        .find(|m| m.alias.as_deref() == Some("my-local-qwen"))
        .expect("custom model missing from all_models()");
    assert!(custom.is_custom);
    assert_eq!(custom.context_window, 65_536);

    assert!(HarnessConfig::remove_custom_model(&toml_path, "my-local-qwen").unwrap());
    let cfg_after = HarnessConfig::load(Some(&toml_path), tmp.path()).unwrap();
    assert!(!cfg_after.profiles.contains_key("my-local-qwen"));
}

#[test]
fn nvidia_nim_prefix_preserves_org_slash_model_and_uses_nvidia_api_key() {
    let s1 = ModelSpec::parse("nvidia/llama-3.1-nemotron-ultra-253b-v1");
    assert_eq!(s1.provider, ProviderKind::Nvidia);
    assert_eq!(s1.model, "nvidia/llama-3.1-nemotron-ultra-253b-v1");
    assert_eq!(ModelSpec::parse(&s1.canonical_id()), s1);

    let s2 = ModelSpec::parse("nvidia/meta/llama-3.3-70b-instruct");
    assert_eq!(s2.provider, ProviderKind::Nvidia);
    assert_eq!(s2.model, "meta/llama-3.3-70b-instruct");
    assert_eq!(ModelSpec::parse(&s2.canonical_id()), s2);

    let s3 = ModelSpec::parse("nim/deepseek-ai/deepseek-r1");
    assert_eq!(s3.provider, ProviderKind::Nvidia);
    assert_eq!(s3.model, "deepseek-ai/deepseek-r1");
    assert_eq!(ModelSpec::parse(&s3.canonical_id()), s3);
}

#[test]
fn live_model_discovery_parses_openai_nvidia_gemini_anthropic_and_ollama_endpoints() {
    use kestrel::llm::list_provider_models;

    struct DiscoveryTransport {
        expected_urls: Mutex<Vec<String>>,
    }
    impl HttpTransport for DiscoveryTransport {
        fn send_stream(
            &self,
            _method: &str,
            url: &str,
            _headers: &[(&str, &str)],
            _body: Option<&[u8]>,
            _timeout_secs: u64,
            on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
        ) -> Result<(u16, Vec<(String, String)>), LlmError> {
            self.expected_urls.lock().unwrap().push(url.to_string());
            let body = if url.contains("generativelanguage.googleapis.com") {
                json!({
                    "models": [
                        {
                            "name": "models/gemini-next-pro",
                            "displayName": "Gemini Next Pro",
                            "inputTokenLimit": 2000000,
                            "supportedGenerationMethods": ["generateContent"]
                        },
                        {
                            "name": "models/embedding-001",
                            "supportedGenerationMethods": ["embedContent"]
                        }
                    ]
                })
            } else if url.contains("api.anthropic.com") {
                json!({
                    "data": [{ "id": "claude-next-opus", "display_name": "Claude Next Opus" }]
                })
            } else if url.contains("/api/tags") {
                json!({
                    "models": [{ "name": "qwen3-coder:latest" }]
                })
            } else {
                json!({
                    "data": [
                        { "id": "nvidia/llama-3.1-nemotron-ultra-253b-v1", "context_length": 131072 },
                        { "id": "meta/llama-3.3-70b-instruct" }
                    ]
                })
            }
            .to_string();
            on_chunk(body.as_bytes())?;
            Ok((
                200,
                vec![("content-type".into(), "application/json".into())],
            ))
        }
    }

    let tr = Arc::new(DiscoveryTransport {
        expected_urls: Mutex::new(Vec::new()),
    });

    let nim = list_provider_models(
        ProviderKind::Nvidia,
        &ClientOptions {
            api_key: Some("nvapi-test".into()),
            transport: Some(tr.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(nim.len(), 2);
    assert_eq!(nim[0].spec, "nvidia/llama-3.1-nemotron-ultra-253b-v1");
    assert_eq!(nim[0].context_window, Some(131072));
    assert_eq!(nim[1].spec, "nvidia/meta/llama-3.3-70b-instruct");

    let gem = list_provider_models(
        ProviderKind::Gemini,
        &ClientOptions {
            api_key: Some("gem-test".into()),
            transport: Some(tr.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(gem.len(), 1);
    assert_eq!(gem[0].id, "gemini-next-pro");
    assert_eq!(gem[0].spec, "gemini/gemini-next-pro");
    assert_eq!(gem[0].context_window, Some(2_000_000));

    let ant = list_provider_models(
        ProviderKind::Anthropic,
        &ClientOptions {
            api_key: Some("ant-test".into()),
            transport: Some(tr.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(ant[0].spec, "anthropic/claude-next-opus");

    let oll = list_provider_models(
        ProviderKind::Ollama,
        &ClientOptions {
            transport: Some(tr),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(oll[0].spec, "ollama/qwen3-coder:latest");
}

#[test]
fn self_healing_runtime_adaptation_handles_unknown_future_models_without_hardcoding() {
    struct AdaptiveMockTransport {
        bodies: Mutex<Vec<Value>>,
        responses: Mutex<VecDeque<(u16, String)>>,
    }
    impl HttpTransport for AdaptiveMockTransport {
        fn send_stream(
            &self,
            _method: &str,
            _url: &str,
            _headers: &[(&str, &str)],
            body: Option<&[u8]>,
            _timeout_secs: u64,
            on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
        ) -> Result<(u16, Vec<(String, String)>), LlmError> {
            let parsed: Value = body
                .and_then(|b| serde_json::from_slice(b).ok())
                .unwrap_or(Value::Null);
            self.bodies.lock().unwrap().push(parsed);
            let (status, resp_body) = self.responses.lock().unwrap().pop_front().unwrap();
            if status >= 400 {
                return Err(classify_http_error(status, &[], &resp_body));
            }
            on_chunk(resp_body.as_bytes())?;
            Ok((
                status,
                vec![("content-type".into(), "application/json".into())],
            ))
        }
    }

    // 1. Unknown OpenAI model rejects max_tokens + temperature on attempt 1 -> adapts & remembers
    let oai_tr = Arc::new(AdaptiveMockTransport {
        bodies: Mutex::new(Vec::new()),
        responses: Mutex::new(VecDeque::from([
            (
                400,
                "Unsupported parameter: 'max_tokens' is not supported with this model. Use 'max_completion_tokens' instead. Unsupported value: 'temperature' does not support 0.2".to_string(),
            ),
            (
                200,
                json!({
                    "choices": [{"message": {"role": "assistant", "content": "Adapted OK"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 5, "completion_tokens": 2}
                })
                .to_string(),
            ),
            (
                200,
                json!({
                    "choices": [{"message": {"role": "assistant", "content": "Remembered OK"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 5, "completion_tokens": 2}
                })
                .to_string(),
            ),
        ])),
    });
    let oai_client = LlmClient::from_spec(
        "openai/future-quantum-x1",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("sk-test".into()),
            transport: Some(oai_tr.clone()),
            ..Default::default()
        },
    );
    let mut req = CompletionRequest::new("future-quantum-x1", vec![Message::user("hi")]);
    req.stream = false;
    req.temperature = Some(0.2);
    req.max_tokens = Some(256);
    req.thinking_budget_tokens = Some(4096);

    let (r1, _) = oai_client.complete(&req, None).unwrap();
    assert_eq!(r1.message.text_content(), "Adapted OK");
    let (r2, _) = oai_client.complete(&req, None).unwrap();
    assert_eq!(r2.message.text_content(), "Remembered OK");

    let bodies = oai_tr.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert!(bodies[0].get("max_tokens").is_some());
    assert!(bodies[1].get("max_tokens").is_none());
    assert_eq!(bodies[1]["max_completion_tokens"], 256);
    assert!(bodies[1].get("temperature").is_none());
    assert_eq!(bodies[2]["max_completion_tokens"], 256);

    // 2. Unknown Gemini model rejects thinkingBudget -> adapts to thinkingLevel automatically
    let gem_tr = Arc::new(AdaptiveMockTransport {
        bodies: Mutex::new(Vec::new()),
        responses: Mutex::new(VecDeque::from([
            (
                400,
                "thinkingBudget is not supported for this model; use thinkingLevel instead".to_string(),
            ),
            (
                200,
                json!({
                    "candidates": [{"content": {"parts": [{"text": "Gemini Level OK"}]}, "finishReason": "STOP"}],
                    "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 3}
                })
                .to_string(),
            ),
        ])),
    });
    let gem_client = LlmClient::from_spec(
        "gemini/gemini-next-ultra",
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("gem-test".into()),
            transport: Some(gem_tr.clone()),
            ..Default::default()
        },
    );
    let mut gem_req = CompletionRequest::new("gemini-next-ultra", vec![Message::user("hi")]);
    gem_req.stream = false;
    gem_req.thinking_budget_tokens = Some(4096);
    let (g1, _) = gem_client.complete(&gem_req, None).unwrap();
    assert_eq!(g1.message.text_content(), "Gemini Level OK");

    let gem_bodies = gem_tr.bodies.lock().unwrap();
    assert_eq!(gem_bodies.len(), 2);
    assert_eq!(
        gem_bodies[0]["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        4096
    );
    assert_eq!(
        gem_bodies[1]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "MEDIUM"
    );
}

#[test]
fn coding_suitability_filter_excludes_non_coding_modalities() {
    use kestrel::llm::is_coding_suitable_model;

    assert!(is_coding_suitable_model(
        "gemini-3.5-flash",
        Some("Gemini 3.5 Flash")
    ));
    assert!(is_coding_suitable_model("nvidia/qwen/qwen4-35b-a3b", None));
    assert!(is_coding_suitable_model("claude-sonnet-4-20250514", None));

    assert!(!is_coding_suitable_model(
        "gemini-2.5-flash-preview-tts",
        Some("Gemini 2.5 Flash Preview TTS")
    ));
    assert!(!is_coding_suitable_model(
        "gemini-3.1-flash-image",
        Some("Nano Banana 2")
    ));
    assert!(!is_coding_suitable_model(
        "lyria-3-pro-preview",
        Some("Lyria 3 Pro Preview")
    ));
    assert!(!is_coding_suitable_model(
        "gemini-3.5-transcribe",
        Some("Gemini 3.5 Transcribe")
    ));
    assert!(!is_coding_suitable_model(
        "nvidia/llama-3.1-nemoguard-8b-topic-control",
        None
    ));
    assert!(!is_coding_suitable_model(
        "nvidia/nv-embedqa-mistral-7b-v2",
        None
    ));
    assert!(!is_coding_suitable_model(
        "gemini-robotics-er-2-preview",
        None
    ));
}

#[test]
fn text_only_compatible_model_omits_image_parts_safely() {
    use kestrel::llm::capabilities::ModelCapabilities;
    use kestrel::llm::normalize::prepare_request;

    let spec = ModelSpec::parse("compatible/gemma-2-9b-it");
    let caps = ModelCapabilities::infer(&spec);
    assert!(!caps.supports_vision);

    let req = CompletionRequest::new(
        "gemma-2-9b-it",
        vec![Message {
            role: Role::User,
            parts: vec![
                ContentPart::text("Describe this"),
                ContentPart::Image {
                    media_type: "image/png".into(),
                    data_base64: "AAAA".into(),
                },
            ],
        }],
    );
    let prep = prepare_request(&req, &caps, false);
    assert!(prep.request.messages[0]
        .text_content()
        .contains("Image omitted"));
    assert!(!prep.request.messages[0]
        .parts
        .iter()
        .any(|p| matches!(p, ContentPart::Image { .. })));
}

#[test]
fn gpt_6_uses_the_responses_api_on_openai_itself() {
    struct Urls(Mutex<Vec<String>>);
    impl HttpTransport for Urls {
        fn send_stream(
            &self,
            _method: &str,
            url: &str,
            _headers: &[(&str, &str)],
            body: Option<&[u8]>,
            _timeout_secs: u64,
            _on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
        ) -> Result<(u16, Vec<(String, String)>), LlmError> {
            self.0.lock().unwrap().push(url.to_string());
            let body = String::from_utf8_lossy(body.unwrap());
            assert_eq!(
                body.contains("prompt_cache_key"),
                url.contains("api.openai.com")
            );
            Err(LlmError::Transport("offline".into()))
        }
    }
    for (model, base_url, expected) in [
        ("gpt-6-luna", "https://api.openai.com/v1", "/responses"),
        ("gpt-5.4", "https://api.openai.com/v1", "/chat/completions"),
        ("gpt-6-luna", "http://proxy.local/v1", "/chat/completions"),
    ] {
        let urls = Arc::new(Urls(Mutex::default()));
        let client = LlmClient::from_spec(
            &format!("openai/{model}"),
            ClientOptions {
                base_url: Some(base_url.into()),
                api_key: Some("test".into()),
                transport: Some(urls.clone()),
                ..Default::default()
            },
        );
        let mut req = CompletionRequest::new(model, vec![Message::user("hi")]);
        req.stream = false;
        assert!(client.complete(&req, None).is_err());
        let sent = urls.0.lock().unwrap();
        assert_eq!(sent[0], format!("{base_url}{expected}"));
    }
}

const OPENROUTER_MODELS: &str = r#"{"data":[
  {"id":"anthropic/claude-opus-5.6","name":"Claude Opus 5.6","context_length":1000000,
   "architecture":{"input_modalities":["text","image"]},
   "top_provider":{"context_length":1000000,"max_completion_tokens":128000},
   "supported_parameters":["max_tokens","reasoning","tools"]},
  {"id":"small/coder:free","name":"Small Coder","context_length":65536,
   "architecture":{"input_modalities":["text"]},
   "top_provider":{"context_length":40000,"max_completion_tokens":8000},
   "supported_parameters":["max_tokens","temperature"]},
  {"id":"anthropic/claude-opus-5.6:batch","context_length":1000000,"supported_parameters":["tools"]},
  {"id":"openrouter/free","context_length":200000,"supported_parameters":["tools"]}
]}"#;

fn json_reply(body: impl ToString) -> MockResponse {
    MockResponse {
        status: 200,
        content_type: "application/json",
        body: body.to_string(),
    }
}

fn openrouter(model: &str, tr: &Arc<MockHttpTransport>, opts: ClientOptions) -> LlmClient {
    LlmClient::from_spec(
        model,
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("sk-or-test".into()),
            transport: Some(tr.clone()),
            ..opts
        },
    )
}

#[test]
fn openrouter_sends_reasoning_back_unchanged_and_uses_the_reported_cost() {
    let sse = concat!(
        ": OPENROUTER PROCESSING\n\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning\":\"Look \",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"index\":0,\"text\":\"Look \",\"format\":\"anthropic-claude-v1\"}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning\":\"first.\",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"index\":0,\"text\":\"first.\"}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.text\",\"index\":0,\"signature\":\"c2ln\"}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000000,\"completion_tokens\":10,\"cost\":0.0123,\"cost_details\":{\"upstream_inference_cost\":5}}}\n\n",
        "data: [DONE]\n\n"
    );
    let tr = MockHttpTransport::new(vec![
        json_reply(OPENROUTER_MODELS),
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: sse.into(),
        },
        json_reply(json!({
            "choices": [{"message": {"content": "Done."}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 1, "cost": 0.001,
                      "is_byok": true, "cost_details": {"upstream_inference_cost": 0.02}}
        })),
    ]);
    let client = openrouter(
        "openrouter/anthropic/claude-opus-5.6",
        &tr,
        ClientOptions::default(),
    );
    assert_eq!(client.capabilities.context_window, 1_000_000);

    let mut req = CompletionRequest::new(&client.spec.model, vec![Message::user("Hi")]);
    req.tools = sample_tools();
    req.temperature = Some(0.2);
    req.thinking_budget_tokens = Some(4_000);
    let (resp, fallback) = client.complete(&req, None).unwrap();
    assert!(!fallback);
    assert_eq!(resp.message.thinking_content(), "Look first.");
    assert_eq!(client.estimate_cost_usd(&resp.usage), 0.0123);

    let mut history = vec![Message::user("Hi"), resp.message];
    history.push(Message {
        role: Role::Tool,
        parts: vec![ContentPart::ToolResult(
            kestrel::llm::types::ToolResultData {
                tool_call_id: "c1".into(),
                name: "read_file".into(),
                content: "text".into(),
                is_error: false,
            },
        )],
    });
    let mut second = CompletionRequest::new(&client.spec.model, history);
    second.stream = false;
    let (resp, _) = client.complete(&second, None).unwrap();
    // With the user's own key, the company's bill comes on top of OpenRouter's fee.
    assert!((client.estimate_cost_usd(&resp.usage) - 0.021).abs() < 1e-9);

    let sent = tr.requests();
    assert_eq!(sent[1].path, "/chat/completions");
    assert_eq!(sent[1].body["model"], "anthropic/claude-opus-5.6");
    assert_eq!(sent[1].body["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(sent[1].body["reasoning"], json!({"effort": "medium"}));
    assert!(sent[1].body.get("temperature").is_none());
    assert_eq!(
        sent[2].body["messages"][1]["reasoning_details"],
        json!([{"type": "reasoning.text", "index": 0, "text": "Look first.",
                "format": "anthropic-claude-v1", "signature": "c2ln"}])
    );
}

#[test]
fn openrouter_models_get_their_real_limits() {
    let list = || MockHttpTransport::new(vec![json_reply(OPENROUTER_MODELS)]);
    let small = openrouter(
        "openrouter/small/coder:free",
        &list(),
        ClientOptions::default(),
    )
    .capabilities;
    assert_eq!(small.context_window, 40_000);
    assert_eq!(small.default_max_tokens, 8_000);
    assert_eq!(small.tool_call_mode, ToolCallMode::PromptXml);
    assert!(small.supports_temperature && !small.supports_vision);

    // What the user configured wins, and without the list the name has to do.
    let chosen = ClientOptions {
        context_window_override: Some(9_000),
        ..Default::default()
    };
    let caps = openrouter("openrouter/small/coder:free", &list(), chosen).capabilities;
    assert_eq!(caps.context_window, 9_000);
    let offline = MockHttpTransport::new(vec![]);
    let caps = openrouter(
        "openrouter/anthropic/claude-opus-5.6",
        &offline,
        ClientOptions::default(),
    )
    .capabilities;
    assert_eq!(caps.context_window, 1_000_000);

    // Its own models are named after it.
    for spec in ["openrouter/free", "openrouter/openrouter/free"] {
        assert_eq!(ModelSpec::parse(spec).model, "openrouter/free");
    }
}

#[test]
fn openrouter_keys_are_checked_although_its_model_list_is_public() {
    let check = |replies| {
        let tr = MockHttpTransport::new(replies);
        let outcome = kestrel::llm::check_api_key(
            ProviderKind::OpenRouter,
            "http://mock.local",
            "sk-or-test",
            Some(tr.clone()),
        );
        (outcome, tr.requests())
    };
    let (outcome, sent) = check(vec![
        json_reply(r#"{"data":{"label":"x"}}"#),
        json_reply(OPENROUTER_MODELS),
    ]);
    assert_eq!(sent[0].path, "/key");
    let KeyCheck::Accepted(models) = outcome else {
        panic!("{outcome:?}")
    };
    let listed: Vec<_> = models
        .iter()
        .map(|m| (m.spec.as_str(), m.coding_suitable))
        .collect();
    assert_eq!(
        listed,
        [
            ("openrouter/anthropic/claude-opus-5.6", true),
            ("openrouter/small/coder:free", false),
            ("openrouter/anthropic/claude-opus-5.6:batch", false),
            ("openrouter/free", true),
        ]
    );
    let (outcome, _) = check(vec![MockResponse {
        status: 401,
        content_type: "application/json",
        body: r#"{"error":{"message":"User not found.","code":401}}"#.into(),
    }]);
    assert!(matches!(outcome, KeyCheck::Rejected(why) if why == "User not found."));
}

#[test]
fn the_status_follows_what_the_agent_does_and_ends_when_it_fails() {
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning\":\"Hm\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning\":\"m.\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let tr = MockHttpTransport::new(vec![
        MockResponse {
            status: 200,
            content_type: "text/event-stream",
            body: sse.into(),
        },
        MockResponse {
            status: 400,
            content_type: "application/json",
            body: "{}".into(),
        },
    ]);
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let client = openrouter("compatible/acme/coder", &tr, ClientOptions::default());
    let policy = WorkspacePolicy::new(dir.path().to_path_buf(), PermissionMode::ReadOnly).unwrap();
    let mut harness = AgentHarness::new(Arc::new(client), policy, AgentConfig::default());
    let sink = CollectingEventSink::default();
    harness.run_prompt("Hi", Vec::new(), &sink).unwrap_err();

    let events = sink.events.lock().unwrap();
    let seen: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            HarnessEvent::Status {
                activity, detail, ..
            } => Some(
                activity
                    .label(detail)
                    .unwrap_or_else(|| format!("{activity:?}")),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(
        seen,
        [
            "Waiting for coder",
            "Thinking",
            "Choosing the next step",
            "Reading a.txt",
            "Waiting for coder",
            "Idle"
        ]
    );
}

#[test]
fn openai_is_told_which_requests_share_a_beginning() {
    let reply = json!({
        "model": "gpt-4o",
        "choices": [{"message": {"role": "assistant", "content": "Ok"}, "finish_reason": "stop"}]
    });
    let key = |base_url: &str, messages: Vec<Message>| {
        let transport = MockHttpTransport::new(vec![MockResponse {
            status: 200,
            content_type: "application/json",
            body: reply.to_string(),
        }]);
        let options = ClientOptions {
            base_url: Some(base_url.into()),
            api_key: Some("sk-test".into()),
            transport: Some(transport.clone()),
            ..Default::default()
        };
        let mut req = CompletionRequest::new("gpt-4o", messages);
        req.stream = false;
        let client = LlmClient::from_spec("openai/gpt-4o", options);
        client.complete(&req, None).unwrap();
        transport.requests()[0].body["prompt_cache_key"].clone()
    };
    let openai = "https://api.openai.com/v1";
    let first = key(openai, vec![Message::user("Q1")]);
    let answered = vec![
        Message::user("Q1"),
        Message::assistant_text("A1"),
        Message::user("Q2"),
    ];
    assert!(first.is_string());
    assert_eq!(first, key(openai, answered));
    assert_ne!(first, key(openai, vec![Message::user("Q2")]));
    // Other servers may refuse what they do not know.
    assert!(key("http://mock.local", vec![Message::user("Q1")]).is_null());
}
