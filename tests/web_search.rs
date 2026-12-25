//! Searching the web with the search of the model's own company, or with Brave.

use kestrel::agent::{AgentConfig, AgentHarness, EventSink, HarnessEvent};
use kestrel::llm::transport::{classify_http_error, HttpTransport, LlmError};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::tools::web_tools::WebSearchTool;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

struct Silent;

impl EventSink for Silent {
    fn on_event(&self, _event: &HarnessEvent) {}
}

type Sent = (String, Vec<(String, String)>, Value);

/// Answers each request with the next reply.
#[derive(Default)]
struct Server {
    replies: Mutex<Vec<(u16, Value)>>,
    sent: Mutex<Vec<Sent>>,
}

impl Server {
    fn new(mut replies: Vec<(u16, Value)>) -> Arc<Self> {
        replies.reverse();
        Arc::new(Self {
            replies: Mutex::new(replies),
            sent: Mutex::default(),
        })
    }
}

impl HttpTransport for Server {
    fn send_stream(
        &self,
        _method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        let body = body.map_or(Value::Null, |b| serde_json::from_slice(b).unwrap());
        let sent = (url.to_string(), headers.collect(), body);
        self.sent.lock().unwrap().push(sent);
        let (status, reply) = self.replies.lock().unwrap().pop().expect("no reply left");
        if status >= 400 {
            return Err(classify_http_error(status, &[], &reply.to_string()));
        }
        on_chunk(reply.to_string().as_bytes())?;
        Ok((status, Vec::new()))
    }
}

fn client(spec: &str, server: &Arc<Server>) -> LlmClient {
    let opts = ClientOptions {
        api_key: Some("made-up".into()),
        transport: Some(server.clone()),
        ..Default::default()
    };
    LlmClient::from_spec(spec, opts)
}

fn claude_found(text: &str) -> Value {
    json!({
        "content": [
            { "type": "server_tool_use", "id": "s", "name": "web_search", "input": {} },
            { "type": "web_search_tool_result", "tool_use_id": "s", "content": [] },
            { "type": "text", "text": text, "citations": [{ "url": "https://a", "title": "A" }] }
        ],
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 1000, "output_tokens": 10,
            "server_tool_use": { "web_search_requests": 1 } }
    })
}

#[test]
fn each_company_is_asked_in_its_own_way() {
    let openai = json!({ "output": [
        { "type": "web_search_call", "action": { "type": "search" } },
        { "type": "message", "content": [{ "text": "found" }] }
    ], "usage": { "input_tokens": 5, "output_tokens": 5 } });
    let gemini = json!({ "candidates": [{ "content": { "parts": [{ "text": "found" }] },
        "groundingMetadata": { "webSearchQueries": ["q"] } }] });
    for (spec, reply, url, key, tool) in [
        (
            "anthropic/claude-opus-5-6",
            claude_found("found"),
            "https://api.anthropic.com/v1/messages",
            ("x-api-key", "made-up"),
            json!({ "type": "web_search_20250305", "name": "web_search", "max_uses": 3 }),
        ),
        (
            "openai/gpt-6.3-astra",
            openai.clone(),
            "https://api.openai.com/v1/responses",
            ("Authorization", "Bearer made-up"),
            json!({ "type": "web_search" }),
        ),
        // Other requests for this model go to the older API.
        (
            "openai/gpt-5.5",
            openai,
            "https://api.openai.com/v1/responses",
            ("Authorization", "Bearer made-up"),
            json!({ "type": "web_search" }),
        ),
        (
            "gemini/gemini-helium",
            gemini,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-helium:generateContent",
            ("x-goog-api-key", "made-up"),
            json!({ "googleSearch": {} }),
        ),
    ] {
        let server = Server::new(vec![(200, reply)]);
        let client = client(spec, &server);
        assert!(client.has_web_search(), "{spec}");
        let (answer, cost) = client.web_search("serde's newest version").unwrap();
        assert!(answer.text.starts_with("found"), "{spec}");
        assert_eq!(answer.searches, 1, "{spec}");
        assert!(cost >= 0.01, "{spec}: {cost}");
        let sent = server.sent.lock().unwrap();
        let (sent_url, headers, body) = &sent[0];
        assert_eq!(sent_url, url);
        let is_key = |(k, v): &(String, String)| (k.as_str(), v.as_str()) == key;
        assert!(headers.iter().any(is_key), "{spec}: {headers:?}");
        assert_eq!(body["tools"], json!([tool]), "{spec}");
        let thinks_less = body["generationConfig"]["thinkingConfig"]["thinkingLevel"] == "LOW";
        assert_eq!(thinks_less, spec.starts_with("gemini"), "{spec}");
        assert!(body.to_string().contains("serde's newest version"));
    }
}

#[test]
fn only_companies_with_a_search_are_asked() {
    let server = Server::new(Vec::new());
    for spec in ["nvidia/some-model", "ollama/qwen", "mock/echo", "xai/grok"] {
        let client = client(spec, &server);
        assert!(!client.has_web_search(), "{spec}");
        assert!(client.web_search("q").is_err(), "{spec}");
    }
    // Another server that speaks OpenAI's protocol may not have it.
    let opts = ClientOptions {
        base_url: Some("https://llm.example.com/v1".into()),
        api_key: Some("made-up".into()),
        ..Default::default()
    };
    assert!(!LlmClient::from_spec("openai/gpt-6.3-astra", opts).has_web_search());
}

#[test]
fn a_long_search_of_claude_goes_on_where_it_paused() {
    let paused = json!({
        "content": [{ "type": "server_tool_use", "id": "s", "name": "web_search", "input": {} }],
        "stop_reason": "pause_turn",
        "usage": { "input_tokens": 100, "output_tokens": 1 }
    });
    let server = Server::new(vec![(200, paused.clone()), (200, claude_found("done"))]);
    let (answer, _) = client("anthropic/claude-opus-5-6", &server)
        .web_search("q")
        .unwrap();
    assert_eq!(answer.text, "done[1]");
    assert_eq!(answer.usage.input_tokens, 1100);
    let sent = server.sent.lock().unwrap();
    assert_eq!(sent[1].2["messages"][1]["role"], "assistant");
    assert_eq!(sent[1].2["messages"][1]["content"], paused["content"]);
}

fn harness(
    spec: &str,
    server: &Arc<Server>,
    brave: Option<&str>,
) -> (tempfile::TempDir, AgentHarness) {
    let dir = tempfile::tempdir().unwrap();
    let policy =
        WorkspacePolicy::new(dir.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let config = AgentConfig {
        stream: false,
        ..Default::default()
    };
    let mut harness = AgentHarness::new(Arc::new(client(spec, server)), policy, config);
    let mut tool = WebSearchTool::new(server.clone(), "");
    tool.api_key = brave.map(Into::into);
    tool.use_model = true;
    harness.set_extra_deferred_tools(vec![Arc::new(tool)]);
    (dir, harness)
}

#[test]
fn the_tool_comes_and_goes_with_the_model() {
    let server = Server::new(Vec::new());
    let (_dir, mut with_search) = harness("anthropic/claude-opus-5-6", &server, None);
    assert!(with_search.catalog.get("web_search").is_some());
    with_search
        .switch_model("mock/echo", ClientOptions::default())
        .unwrap();
    assert!(with_search.catalog.get("web_search").is_none());
    let opts = ClientOptions {
        api_key: Some("made-up".into()),
        ..Default::default()
    };
    with_search
        .switch_model("gemini/gemini-helium", opts)
        .unwrap();
    assert!(with_search.catalog.get("web_search").is_some());

    // Brave can search for any model.
    let (_dir, with_brave) = harness("mock/echo", &server, Some("made-up"));
    assert!(with_brave.catalog.get("web_search").is_some());
}

#[test]
fn brave_is_asked_if_the_company_cannot_search() {
    let off = json!({ "error": { "type": "invalid_request_error", "message": "Web search is not enabled" } });
    let brave = json!({ "web": { "results": [
        { "title": "Serde", "url": "https://serde.rs", "description": "A <b>framework</b>" }
    ] } });
    let server = Server::new(vec![(400, off.clone()), (200, brave), (400, off)]);
    let (_dir, with_brave) = harness("anthropic/claude-opus-5-6", &server, Some("made-up"));
    let found = with_brave.execute_tool("web_search", json!({ "query": "a & b" }));
    assert!(!found.is_error, "{}", found.content);
    assert_eq!(found.content, "Serde\nhttps://serde.rs\nA framework");
    let url = server.sent.lock().unwrap()[1].0.clone();
    assert!(url.ends_with("?q=a%20%26%20b&count=10"), "{url}");

    let (_dir, without) = harness("anthropic/claude-opus-5-6", &server, None);
    let refused = without.execute_tool("web_search", json!({ "query": "q" }));
    assert!(refused.is_error);
    assert!(
        refused.content.contains("Web search is not enabled"),
        "{}",
        refused.content
    );
}

#[test]
fn a_search_counts_toward_the_cost_of_the_session() {
    let call = json!({
        "content": [{ "type": "tool_use", "id": "t", "name": "web_search", "input": { "query": "q" } }],
        "stop_reason": "tool_use",
        "usage": { "input_tokens": 0, "output_tokens": 0 }
    });
    let mut found = claude_found("1.2");
    found["usage"]["server_tool_use"]["web_search_requests"] = json!(3);
    let end = json!({
        "content": [{ "type": "text", "text": "It is 1.2." }],
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 0, "output_tokens": 0 }
    });
    let server = Server::new(vec![(200, call.clone()), (200, found.clone()), (200, end)]);
    let (_dir, mut agent) = harness("anthropic/claude-opus-5-6", &server, None);
    let answer = agent.run_prompt("q", Vec::new(), &Silent).unwrap();
    assert_eq!(answer, "It is 1.2.");
    let cost = agent.session.total_cost_usd;
    assert!((0.03..0.1).contains(&cost), "{cost}");
    assert_eq!(agent.session.total_usage.input_tokens, 1000);
    // What the model got to read.
    let last = server.sent.lock().unwrap()[2].2.to_string();
    assert!(last.contains("Sources:\\n[1] A: https://a"), "{last}");

    // Three searches use up this limit, so the model is not asked again.
    let server = Server::new(vec![(200, call), (200, found)]);
    let (_dir, mut agent) = harness("anthropic/claude-opus-5-6", &server, None);
    agent.config.max_cost_usd = Some(0.02);
    let answer = agent.run_prompt("q", Vec::new(), &Silent).unwrap();
    assert!(answer.contains("spending limit"), "{answer}");
}
