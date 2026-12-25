//! How provider adapters handle errors, cut-off streams and signed reasoning.

use kestrel::llm::transport::{HttpTransport, LlmError};
use kestrel::llm::types::{
    CompletionRequest, CompletionResponse, ContentPart, Message, StopReason, ToolDefinition,
};
use kestrel::llm::{ClientOptions, LlmClient};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// At the end of a reply: the server hangs up without a proper end.
const CUT: &str = "<cut>";

struct Fake {
    replies: Mutex<VecDeque<(u16, &'static str, String)>>,
    bodies: Mutex<Vec<Value>>,
}

impl HttpTransport for Fake {
    fn send_stream(
        &self,
        _method: &str,
        _url: &str,
        _headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let body = body.and_then(|b| serde_json::from_slice(b).ok());
        self.bodies.lock().unwrap().push(body.unwrap_or_default());
        let (status, content_type, text) = self.replies.lock().unwrap().pop_front().unwrap();
        if status >= 400 {
            return Err(LlmError::HttpStatus { status, body: text });
        }
        let (sent, is_cut) = match text.strip_suffix(CUT) {
            Some(sent) => (sent, true),
            None => (text.as_str(), false),
        };
        for chunk in sent.as_bytes().chunks(11) {
            on_chunk(chunk)?;
        }
        if is_cut {
            return Err(LlmError::Transport("hung up".into()));
        }
        Ok((status, vec![("content-type".into(), content_type.into())]))
    }
}

fn run(
    model: &str,
    messages: Vec<Message>,
    stream: bool,
    budget: Option<u32>,
    replies: Vec<(u16, String)>,
) -> (Result<CompletionResponse, LlmError>, Vec<Value>) {
    let content_type = if stream {
        "text/event-stream"
    } else {
        "application/json"
    };
    let fake = Arc::new(Fake {
        replies: Mutex::new(
            replies
                .into_iter()
                .map(|(s, b)| (s, content_type, b))
                .collect(),
        ),
        bodies: Mutex::default(),
    });
    let client = LlmClient::from_spec(
        model,
        ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("k".into()),
            transport: Some(fake.clone()),
            ..Default::default()
        },
    );
    let mut req = CompletionRequest::new(model, messages);
    req.stream = stream;
    req.thinking_budget_tokens = budget.map(|b| b as _);
    req.tools = vec![ToolDefinition {
        name: "bash".into(),
        description: "run".into(),
        parameters: json!({"type": "object"}),
    }];
    let res = client.complete(&req, None).map(|(r, _)| r);
    let bodies = fake.bodies.lock().unwrap().clone();
    (res, bodies)
}

fn hello() -> Vec<Message> {
    vec![Message::user("hello")]
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| {
            let kind = e["type"].as_str().unwrap_or("message");
            format!("event: {kind}\ndata: {e}\n\n")
        })
        .collect()
}

fn claude_ok() -> String {
    json!({"content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn", "usage": {}})
        .to_string()
}

#[test]
fn claude_thinking_uses_the_form_each_model_accepts() {
    for (model, kind) in [
        ("anthropic/claude-opus-5-6", "adaptive"),
        ("anthropic/claude-sonnet-4-6", "adaptive"),
        ("anthropic/claude-sonnet-4-5", "enabled"),
    ] {
        let (res, bodies) = run(model, hello(), false, Some(2048), vec![(200, claude_ok())]);
        res.unwrap();
        assert_eq!(bodies[0]["thinking"]["type"], kind, "{model}");
        let has_budget = bodies[0]["thinking"].get("budget_tokens").is_some();
        assert_eq!(has_budget, kind == "enabled", "{model}");
    }
}

#[test]
fn claude_signed_and_redacted_thinking_is_returned_unchanged() {
    let model = "anthropic/claude-opus-5-6";
    let blocks = json!([
        {"type": "thinking", "thinking": "", "signature": "sig-1"},
        {"type": "redacted_thinking", "data": "opaque"},
        {"type": "text", "text": "hi"}
    ]);
    let first = json!({"content": blocks, "stop_reason": "end_turn", "usage": {}}).to_string();
    let (res, _) = run(model, hello(), false, Some(2048), vec![(200, first)]);
    let mut history = hello();
    history.push(res.unwrap().message);
    history.push(Message::user("more"));

    let ok = vec![(200, claude_ok())];
    let (res, bodies) = run(model, history.clone(), false, Some(2048), ok);
    res.unwrap();
    let sent = bodies[0]["messages"][1]["content"].as_array().unwrap();
    assert_eq!(sent[0]["type"], "thinking");
    assert_eq!(sent[0]["signature"], "sig-1");
    assert_eq!(sent[1]["type"], "redacted_thinking");
    assert_eq!(sent[1]["data"], "opaque");

    // When the API refuses old signatures, the turn continues without them.
    let refusal = "thinking block signature is bound to a different conversation".to_string();
    let replies = vec![(400, refusal), (200, claude_ok())];
    let (res, bodies) = run(model, history, false, Some(2048), replies);
    res.unwrap();
    assert_eq!(bodies.len(), 2);
    let resent = bodies[1]["messages"][1]["content"].to_string();
    assert!(!resent.contains("thinking"), "{resent}");
    assert_eq!(bodies[1]["thinking"]["type"], "adaptive");
}

#[test]
fn cut_off_or_failed_streams_are_errors_not_short_answers() {
    let start = json!({"type": "message_start", "message": {"usage": {}}});
    let block = json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}});
    let delta = json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "partial"}});
    let failure =
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}});

    let cut = sse(&[start.clone(), block.clone(), delta.clone()]);
    let model = "anthropic/claude-opus-5-6";
    let (res, _) = run(model, hello(), true, None, vec![(200, cut)]);
    assert!(res.is_err());

    let failed = sse(&[start, block, delta, failure]);
    let (res, _) = run(model, hello(), true, None, vec![(200, failed)]);
    assert!(res.unwrap_err().to_string().contains("Overloaded"));

    let openai = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"choices": [{"index": 0, "delta": {"content": "par"}}]}),
        json!({"error": {"message": "upstream exploded", "type": "server_error"}})
    );
    let (res, _) = run("openai/gpt-4o", hello(), true, None, vec![(200, openai)]);
    assert!(res.unwrap_err().to_string().contains("upstream exploded"));
}

#[test]
fn malformed_tool_arguments_are_reported_not_replaced_with_nothing() {
    let reply = json!({"choices": [{"finish_reason": "tool_calls", "message": {
        "role": "assistant",
        "tool_calls": [{"id": "a", "type": "function",
            "function": {"name": "bash", "arguments": "{\"command\": \"rm"}}]
    }}]})
    .to_string();
    let (res, _) = run("openai/gpt-4o", hello(), false, None, vec![(200, reply)]);
    let resp = res.unwrap();
    let calls: Vec<_> = resp.message.tool_calls();
    assert_eq!(calls.len(), 1);
    let bad = kestrel::llm::types::malformed_arguments(&calls[0].arguments);
    assert!(bad.is_some(), "{:?}", calls[0].arguments);
}

#[test]
fn hitting_the_output_limit_is_visible() {
    let reply = json!({"choices": [{"finish_reason": "length",
        "message": {"role": "assistant", "content": "unfinis"}}]})
    .to_string();
    let (res, _) = run("openai/gpt-4o", hello(), false, None, vec![(200, reply)]);
    let resp = res.unwrap();
    assert_eq!(resp.stop_reason, StopReason::MaxTokens);
    assert!(matches!(&resp.message.parts[0], ContentPart::Text { text } if text == "unfinis"));
}

#[test]
fn a_reply_that_breaks_off_is_not_taken_for_a_whole_one() {
    let part = json!({"choices": [{"index": 0, "delta": {"content": "The three problems are"}}]});
    let end = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
    let go = |model: &str, body: String| run(model, hello(), true, None, vec![(200, body)]).0;
    let cut = go("openai/gpt-4o", format!("data: {part}\n\n"));
    assert!(cut.unwrap_err().to_string().contains("broke off"));

    // Either sign of the end is enough, and unknown servers may give none.
    for (model, body) in [
        ("openai/gpt-4o", format!("data: {part}\n\ndata: {end}\n\n")),
        ("openai/gpt-4o", format!("data: {part}\n\ndata: [DONE]\n\n")),
        ("openai-compatible/x", format!("data: {part}\n\n")),
        (
            "openai/gpt-4o",
            format!("data: {part}\n\ndata: [DONE]\n\n{CUT}"),
        ),
    ] {
        go(model, body).unwrap();
    }
    let cut = go("openai/gpt-4o", format!("data: {part}\n\n{CUT}"));
    assert!(cut.unwrap_err().to_string().contains("hung up"));
}

#[test]
fn no_provider_takes_a_broken_off_reply_for_a_whole_one() {
    let go = |model: &str, body: String| run(model, hello(), true, None, vec![(200, body)]).0;
    let lines = |items: &[Value]| items.iter().map(|v| format!("{v}\n")).collect::<String>();
    // For each provider: the start of a reply, the event that says it is whole, and what the
    // provider sends last.
    let claude = [
        json!({"type": "message_start", "message": {"usage": {}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "part"}}),
    ];
    let responses = json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "part"}]}], "usage": {}});
    let gemini = |end: Value| {
        let mut candidate = json!({"content": {"parts": [{"text": "part"}]}});
        if end.is_string() {
            candidate["finishReason"] = end;
        }
        sse(&[json!({ "candidates": [candidate] })])
    };
    let cases = [
        (
            "anthropic/claude-opus-5-6",
            sse(&claude),
            sse(&[
                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {}}),
            ]),
            sse(&[json!({"type": "message_stop"})]),
        ),
        (
            "openai-responses/gpt-6.3-astra",
            sse(&[json!({"type": "response.output_text.delta", "delta": "part"})]),
            sse(&[json!({"type": "response.completed", "response": responses})]),
            String::new(),
        ),
        (
            "gemini/gemini-3-pro",
            gemini(Value::Null),
            gemini("STOP".into()),
            String::new(),
        ),
        (
            "ollama/qwen3",
            lines(&[json!({"message": {"content": "part"}, "done": false})]),
            lines(&[json!({"message": {"content": ""}, "done": true, "done_reason": "stop"})]),
            String::new(),
        ),
    ];
    for (model, start, end, last) in cases {
        let err = go(model, start.clone()).expect_err(model);
        assert!(err.to_string().contains("broke off"), "{model}: {err}");
        assert!(err.is_unavailable(), "{model}");
        let err = go(model, format!("{start}{CUT}")).expect_err(model);
        assert!(err.to_string().contains("hung up"), "{model}: {err}");
        let reply = go(model, format!("{start}{end}{last}")).expect(model);
        assert_eq!(reply.stop_reason, StopReason::EndTurn, "{model}");
        // After the last event, a server may hang up. Gemini has none, and may still send usage.
        if !model.starts_with("gemini") {
            go(model, format!("{start}{end}{last}{CUT}")).expect(model);
        }
    }
}
