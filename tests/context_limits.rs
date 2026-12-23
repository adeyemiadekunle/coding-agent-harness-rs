//! Context window sizes, and when and how the conversation is compacted.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink, HarnessEvent};
use kestrel::llm::capabilities::{
    builtin_model_catalog, compaction_threshold, ModelCapabilities, ModelSpec,
};
use kestrel::llm::normalize::PreparedRequest;
use kestrel::llm::transport::LlmError;
use kestrel::llm::types::{
    CompletionResponse, Message, StopReason, StreamEvent, TokenUsage, ToolCall,
};
use kestrel::llm::{LlmClient, LlmProvider};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

fn window(spec: &str) -> usize {
    ModelCapabilities::infer(&ModelSpec::parse(spec)).context_window
}

#[test]
fn windows_match_the_providers_documentation() {
    for (spec, expected) in [
        ("anthropic/claude-opus-5-6", 1_000_000),
        ("anthropic/claude-sonnet-4-6", 1_000_000),
        ("anthropic/claude-haiku-4-5-20251001", 200_000),
        ("anthropic/claude-3-7-sonnet-20250219", 200_000),
        ("compatible/anthropic/claude-opus-5-6", 1_000_000),
        ("openai/gpt-4o", 128_000),
        ("openai/gpt-4.1-mini", 1_047_576),
        ("openai/gpt-5", 272_000),
        ("openai/gpt-5-chat-latest", 128_000),
        ("openai/gpt-5.5", 922_000),
        ("openai/gpt-6.3-astra", 922_000),
        ("openai/o3", 200_000),
        ("gemini/gemini-4-neon", 1_048_576),
        ("gemini/gemma-3-27b-it", 128_000),
        ("grok/grok-3-mini", 131_072),
        ("grok/grok-4", 256_000),
        ("grok/grok-4-fast-reasoning", 2_000_000),
        ("grok/grok-4.7", 500_000),
        ("grok/grok-4.3", 1_000_000),
        ("grok/grok-4.20-0309-reasoning", 1_000_000),
        ("meta/muse-spark-1.3", 1_048_576),
        ("ollama/qwen2.5-coder:7b", 32_768),
        ("ollama/qwen2.5-coder:32b", 128_000),
        ("compatible/gpt-", 128_000),
    ] {
        assert_eq!(window(spec), expected, "{spec}");
    }
    for entry in builtin_model_catalog() {
        assert_eq!(window(entry.spec), entry.context_window, "{}", entry.spec);
    }
}

#[test]
fn the_threshold_is_configurable_within_the_window() {
    assert_eq!(compaction_threshold(1_000_000, None), 200_000);
    assert_eq!(compaction_threshold(128_000, None), 102_400);
    assert_eq!(compaction_threshold(1_000_000, Some(600_000)), 600_000);
    assert_eq!(compaction_threshold(200_000, Some(600_000)), 160_000);
    assert_eq!(compaction_threshold(1_000_000, Some(1)), 8_000);
}

/// Answers from a script. Summaries, recognized by their prompt, are not part of it.
struct Scripted {
    replies: Mutex<VecDeque<Result<(Message, u64), LlmError>>>,
    request_sizes: Mutex<Vec<usize>>,
    summaries: Mutex<Vec<usize>>,
}

impl LlmProvider for Scripted {
    fn complete(
        &self,
        prep: &PreparedRequest,
        _caps: &ModelCapabilities,
        _on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let messages = &prep.request.messages;
        let summary = messages[0]
            .text_content()
            .contains("Summarize the following coding session");
        let (message, input_tokens) = if summary {
            let size = messages.iter().map(|m| m.text_content().len()).sum();
            self.summaries.lock().unwrap().push(size);
            (Message::assistant_text("SUMMARY"), 10)
        } else {
            self.request_sizes.lock().unwrap().push(messages.len());
            self.replies.lock().unwrap().pop_front().unwrap()?
        };
        Ok(CompletionResponse {
            stop_reason: if message.has_tool_calls() {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            },
            message,
            model: "test".into(),
            raw_provider: "test".into(),
            usage: TokenUsage {
                input_tokens,
                ..Default::default()
            },
        })
    }
}

fn tool_step(input_tokens: u64) -> Result<(Message, u64), LlmError> {
    let call = ToolCall {
        id: format!("call_{input_tokens}"),
        name: "list_dir".into(),
        arguments: serde_json::json!({"path": "."}),
        thought_signature: None,
    };
    let mut message = Message::assistant_text("");
    message.parts = vec![kestrel::llm::types::ContentPart::ToolCall(call)];
    Ok((message, input_tokens))
}

fn done(input_tokens: u64) -> Result<(Message, u64), LlmError> {
    Ok((Message::assistant_text("DONE"), input_tokens))
}

/// Runs one prompt after a 30-message conversation with a 1M-token model.
fn run(
    replies: Vec<Result<(Message, u64), LlmError>>,
    message_chars: usize,
) -> (Arc<Scripted>, Vec<(usize, usize)>, AgentHarness, String) {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(Scripted {
        replies: Mutex::new(replies.into()),
        request_sizes: Mutex::default(),
        summaries: Mutex::default(),
    });
    let spec = ModelSpec::parse("anthropic/claude-opus-5-6");
    let caps = ModelCapabilities::infer(&spec);
    let client = LlmClient::with_custom_provider(spec, caps, provider.clone());
    let policy = WorkspacePolicy::new(dir.path().into(), PermissionMode::WorkspaceWrite).unwrap();
    let config = AgentConfig {
        stream: false,
        execution_mode: kestrel::codemode::ExecutionMode::Classic,
        ..Default::default()
    };
    let mut harness = AgentHarness::new(Arc::new(client), policy, config);
    for i in 0..15 {
        let text = format!("{i} {}", "x".repeat(message_chars));
        harness.session.messages.push(Message::user(text.clone()));
        harness.session.messages.push(Message::assistant_text(text));
    }
    let sink = CollectingEventSink::default();
    let reply = harness.run_prompt("go", Vec::new(), &sink).unwrap();
    let compactions = sink
        .events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            HarnessEvent::ContextCompacted {
                before_est_tokens,
                after_est_tokens,
            } => Some((*before_est_tokens, *after_est_tokens)),
            _ => None,
        })
        .collect();
    (provider, compactions, harness, reply)
}

#[test]
fn compaction_follows_the_usage_the_provider_reports() {
    // Far below the threshold by our own estimate, but not by the provider's count.
    let (provider, compactions, _, reply) = run(vec![tool_step(5_000), done(5_000)], 4_000);
    assert_eq!((reply.as_str(), compactions.len()), ("DONE", 0));
    assert!(provider.summaries.lock().unwrap().is_empty());

    let (provider, compactions, harness, _) = run(vec![tool_step(210_000), done(60_000)], 4_000);
    assert_eq!(compactions.len(), 1, "{compactions:?}");
    let (before, after) = compactions[0];
    assert!((205_000..225_000).contains(&before), "{before}");
    assert!(after < 150_000, "{after}");
    let sizes = provider.request_sizes.lock().unwrap().clone();
    assert!(sizes[1] < sizes[0], "{sizes:?}");
    assert!((55_000..65_000).contains(&harness.context_tokens()));
}

#[test]
fn a_request_that_is_too_long_is_compacted_and_sent_again() {
    let too_long = || {
        Err(LlmError::HttpStatus {
            status: 400,
            body: r#"{"error":{"message":"prompt is too long: 1000001 tokens > 1000000"}}"#.into(),
        })
    };
    let (provider, compactions, _, reply) = run(vec![too_long(), done(5_000)], 4_000);
    assert_eq!((reply.as_str(), compactions.len()), ("DONE", 1));
    assert_eq!(provider.request_sizes.lock().unwrap().len(), 2);
}

#[test]
fn compaction_does_not_repeat_every_step_when_it_cannot_help() {
    // The provider keeps reporting a context just over the threshold.
    let steps: Vec<_> = (0..8)
        .map(|i| tool_step(201_000 + i))
        .chain([done(201_000)])
        .collect();
    let (provider, _, _, _) = run(steps, 10);
    let summaries = provider.summaries.lock().unwrap().len();
    assert!(summaries <= 3, "{summaries} summaries in 9 steps");
}

#[test]
fn the_text_to_summarize_fits_the_summarizer() {
    // 30 messages of 80,000 characters: more than fits in half of the window.
    let (provider, compactions, _, _) = run(vec![done(100)], 80_000);
    assert_eq!(compactions.len(), 1);
    let size = provider.summaries.lock().unwrap()[0];
    assert!((900_000..1_001_000).contains(&size), "{size}");
}

#[test]
fn only_size_errors_count_as_overflow() {
    let http = |status, body: &str| LlmError::HttpStatus {
        status,
        body: body.into(),
    };
    assert!(http(400, "This model's maximum context length is 128000").is_context_overflow());
    assert!(http(400, r#"{"code":"context_length_exceeded"}"#).is_context_overflow());
    assert!(!http(400, "invalid tool schema").is_context_overflow());
    assert!(!http(500, "context window").is_context_overflow());
}
