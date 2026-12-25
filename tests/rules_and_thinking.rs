//! The rules of the folders the model works in, and how much it thinks.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink, HarnessEvent};
use kestrel::config::HarnessConfig;
use kestrel::llm::thinking::ThinkingLevel;
use kestrel::llm::transport::{HttpTransport, LlmError};
use kestrel::llm::types::{CompletionRequest, Message};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// A server that answers with a function, which gets the number of earlier requests and this one.
struct Server<F>(F, Mutex<Vec<Value>>);

impl<F: Fn(usize, &Value) -> Result<Value, &'static str> + Send + Sync> HttpTransport
    for Server<F>
{
    fn send_stream(
        &self,
        _method: &str,
        _url: &str,
        _headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let body: Value = serde_json::from_slice(body.unwrap()).unwrap();
        let mut asked = self.1.lock().unwrap();
        asked.push(body.clone());
        let before = asked.len() - 1;
        drop(asked);
        match (self.0)(before, &body) {
            Ok(reply) => on_chunk(reply.to_string().as_bytes())?,
            Err(why) => {
                let body = json!({ "error": { "message": why } }).to_string();
                return Err(LlmError::HttpStatus { status: 400, body });
            }
        }
        Ok((200, Vec::new()))
    }
}

fn options(server: Arc<dyn HttpTransport>) -> ClientOptions {
    ClientOptions {
        base_url: Some("http://mock.local".into()),
        api_key: Some("k".into()),
        transport: Some(server),
        ..Default::default()
    }
}

/// A reply that every provider can read.
fn done() -> Value {
    json!({
        "choices": [{ "message": { "content": "Done." }, "finish_reason": "stop" }],
        "content": [{ "type": "text", "text": "Done." }],
        "candidates": [{ "content": { "parts": [{ "text": "Done." }] }, "finishReason": "STOP" }],
        "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "Done." }] }],
        "message": { "role": "assistant", "content": "Done." },
        "done": true,
    })
}

/// The requests that a model gets for one with this level.
fn sent(
    model: &str,
    level: Option<ThinkingLevel>,
    budget: Option<u32>,
    answer: impl Fn(usize, &Value) -> Result<Value, &'static str> + Send + Sync + 'static,
) -> Vec<Value> {
    let server = Arc::new(Server(answer, Mutex::default()));
    let client = LlmClient::from_spec(model, options(server.clone()));
    let mut req = CompletionRequest::new(client.spec.model.clone(), vec![Message::user("Hi")]);
    req.stream = false;
    req.thinking_level = level;
    req.thinking_budget_tokens = budget;
    let (reply, _) = client.complete(&req, None).unwrap();
    assert_eq!(reply.message.text_content(), "Done.", "{model}");
    let asked = server.1.lock().unwrap().clone();
    asked
}

#[test]
fn every_company_gets_the_level_in_its_own_words() {
    use ThinkingLevel::{High, Low, Max, Medium};
    let ok = |_: usize, _: &Value| Ok(done());
    for (model, level, place, value) in [
        (
            "anthropic/claude-opus-5-6",
            Max,
            "/output_config/effort",
            json!("max"),
        ),
        (
            "anthropic/claude-opus-5-6",
            Max,
            "/max_tokens",
            json!(64_000),
        ),
        (
            "anthropic/claude-sonnet-4-6",
            Low,
            "/thinking/type",
            json!("adaptive"),
        ),
        (
            "anthropic/claude-sonnet-4-6",
            Low,
            "/max_tokens",
            json!(32_000),
        ),
        (
            "anthropic/claude-haiku-4-5",
            Medium,
            "/thinking/budget_tokens",
            json!(8_192),
        ),
        ("openai/gpt-6.2-sol", Max, "/reasoning_effort", json!("max")),
        (
            "openai-responses/gpt-6.2-sol",
            Max,
            "/reasoning/effort",
            json!("max"),
        ),
        ("xai/grok-4.7", Max, "/reasoning_effort", json!("xhigh")),
        (
            "gemini/gemini-4-neon",
            Max,
            "/generationConfig/thinkingConfig",
            json!({ "includeThoughts": true, "thinkingLevel": "XHIGH" }),
        ),
        (
            "gemini/gemini-2.5-flash",
            High,
            "/generationConfig/thinkingConfig",
            json!({ "includeThoughts": true, "thinkingBudget": 16_384 }),
        ),
        ("ollama/gpt-oss:20b", High, "/think", json!("high")),
    ] {
        let requests = sent(model, Some(level), None, ok);
        assert_eq!(requests.len(), 1, "{model}");
        assert_eq!(
            requests[0].pointer(place),
            Some(&value),
            "{model}: {}",
            requests[0]
        );
    }

    // The number of tokens had no effect on Claude before.
    let request = &sent("anthropic/claude-opus-5-6", None, Some(2_000), ok)[0];
    assert_eq!(request["output_config"]["effort"], "low");
    // Nobody chose anything, or the model cannot do it.
    for (model, level) in [
        ("anthropic/claude-opus-5-6", None),
        ("anthropic/claude-3-5-haiku-latest", Some(High)),
        ("openai/gpt-4o", Some(High)),
    ] {
        let request = sent(model, level, None, ok)[0].to_string();
        let none = ["effort", "\"thinking\""];
        assert!(none.iter().all(|n| !request.contains(n)), "{request}");
    }
}

#[test]
fn a_level_that_a_server_refuses_is_lowered_and_then_left_out() {
    let effort = |request: &Value| {
        let places = [
            "/reasoning/effort",
            "/reasoning_effort",
            "/output_config/effort",
            "/think",
        ];
        let found = places
            .iter()
            .find_map(|place| request.pointer(place))
            .cloned();
        found.unwrap_or_default()
    };
    for (model, why) in [
        (
            "openai-responses/gpt-7",
            "Unsupported value: reasoning.effort",
        ),
        (
            "openai/gpt-7",
            "reasoning_effort: this value is not supported",
        ),
        (
            "anthropic/claude-opus-7",
            "output_config.effort: not a level of this model",
        ),
        (
            "anthropic/claude-opus-8",
            "output_config: Extra inputs are not permitted",
        ),
    ] {
        let requests = sent(
            model,
            Some(ThinkingLevel::Max),
            None,
            move |_, request| match effort(request).is_null() {
                true => Ok(done()),
                false => Err(why),
            },
        );
        let efforts: Vec<Value> = requests.iter().map(effort).collect();
        assert_eq!(
            efforts,
            [json!("max"), json!("high"), Value::Null],
            "{model}"
        );
    }
    let requests = sent(
        "ollama/some",
        Some(ThinkingLevel::Low),
        None,
        move |n, _| match n {
            0 => Err("think value \"low\" is not supported for this model"),
            _ => Ok(done()),
        },
    );
    let efforts: Vec<Value> = requests.iter().map(effort).collect();
    assert_eq!(efforts, [json!("low"), Value::Null]);
    let requests = sent(
        "gemini/gemini-5",
        Some(ThinkingLevel::Xhigh),
        None,
        move |n, _| match n {
            0 => Err("thinking level XHIGH is unknown"),
            _ => Ok(done()),
        },
    );
    let level = &requests[1]["generationConfig"]["thinkingConfig"]["thinkingLevel"];
    assert_eq!(level, "HIGH");
}

fn agent(dir: &Path, client: LlmClient) -> AgentHarness {
    let root = dir.canonicalize().unwrap();
    AgentHarness::new(
        Arc::new(client),
        WorkspacePolicy::new(root, PermissionMode::WorkspaceWrite).unwrap(),
        AgentConfig {
            stream: false,
            verify: false,
            ..Default::default()
        },
    )
}

fn notices(sink: &CollectingEventSink) -> Vec<String> {
    let events = sink.events.lock().unwrap();
    let notices = events.iter().filter_map(|event| match event {
        HarnessEvent::Notice { text, .. } => Some(text.clone()),
        _ => None,
    });
    notices.collect()
}

#[test]
fn a_session_goes_before_a_profile_and_that_before_the_settings() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("kestrel.toml");
    let text = "thinking_level = \"low\"\n\
                [profiles.deep]\nprovider = \"openai\"\nmodel = \"gpt-7\"\nthinking_level = \"max\"\n\
                [profiles.tokens]\nprovider = \"openai\"\nmodel = \"gpt-7\"\nthinking_budget_tokens = 5000\n";
    std::fs::write(&file, text).unwrap();
    let config = HarnessConfig::load(Some(&file), dir.path()).unwrap();
    let server = Arc::new(Server(
        |_: usize, request: &Value| match request["reasoning_effort"] == "xhigh" {
            true => Err("reasoning_effort does not support xhigh"),
            false => Ok(done()),
        },
        Mutex::default(),
    ));
    let client = |name: &str| {
        let (spec, found) = config.resolve_model_and_options(name, None, None, None);
        let options = ClientOptions {
            thinking_level: found.thinking_level,
            thinking_budget_tokens: found.thinking_budget_tokens,
            ..options(server.clone())
        };
        LlmClient::from_spec(&spec, options)
    };
    let effort = || server.1.lock().unwrap().last().unwrap()["reasoning_effort"].clone();
    let sink = CollectingEventSink::default();

    for (name, wanted) in [
        ("openai/gpt-7", "low"),
        ("deep", "max"),
        ("tokens", "medium"),
    ] {
        let mut agent = agent(dir.path(), client(name));
        agent.run_prompt("Hi", Vec::new(), &sink).unwrap();
        assert_eq!(effort(), wanted, "{name}");
        agent.set_thinking_level(Some(ThinkingLevel::High));
        agent.run_prompt("Hi", Vec::new(), &sink).unwrap();
        assert_eq!(effort(), "high", "{name}");
        agent.set_thinking_level(None);
        agent.run_prompt("Hi", Vec::new(), &sink).unwrap();
        assert_eq!(effort(), wanted, "{name}");
    }
    assert_eq!(notices(&sink), [""; 0]);

    // The user learns that a level has no effect, once.
    let mut agent = agent(dir.path(), client("deep"));
    agent.set_thinking_level(Some(ThinkingLevel::Xhigh));
    for _ in 0..2 {
        agent.run_prompt("Hi", Vec::new(), &sink).unwrap();
        assert_eq!(effort(), "high");
    }
    let told = notices(&sink);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("no thinking level `xhigh`, so it gets `high`"));

    std::fs::write(&file, "thinking_level = \"much\"\n").unwrap();
    assert!(HarnessConfig::load(Some(&file), dir.path()).is_err());
}

#[test]
fn a_folder_brings_its_rules_once() {
    let dir = TempDir::new().unwrap();
    let write = |path: &str, text: &str| {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("AGENTS.md", "TOP RULES");
    write("web/AGENTS.md", "WEB RULES, and @style.md");
    write("web/style.md", "STYLE RULES");
    write("web/a.txt", "one\n");
    write("api/CLAUDE.md", "API RULES");
    let call = |tool: &str, args: Value| {
        let function = json!({ "name": tool, "arguments": args.to_string() });
        let call = json!({ "id": "c1", "type": "function", "function": function });
        let message = json!({ "content": null, "tool_calls": [call] });
        Ok(json!({ "choices": [{ "message": message, "finish_reason": "tool_calls" }] }))
    };
    let server = Arc::new(Server(
        move |n: usize, _: &Value| match n {
            0 => call("list_files", json!({ "path": "web" })),
            1 => call("read_file", json!({ "path": "web/a.txt" })),
            2 => call(
                "edit_file",
                json!({ "path": "web/a.txt", "old_string": "one", "new_string": "two" }),
            ),
            3 => call(
                "write_file",
                json!({ "path": "api/new.txt", "content": "x" }),
            ),
            5 => call("read_file", json!({ "path": "web/a.txt" })),
            _ => Ok(done()),
        },
        Mutex::default(),
    ));
    let client = LlmClient::from_spec("openai/some-model", options(server.clone()));
    let mut agent = agent(dir.path(), client);
    let sink = CollectingEventSink::default();
    agent.run_prompt("Change it", Vec::new(), &sink).unwrap();
    let count = |request: usize, text: &str| {
        let asked = server.1.lock().unwrap();
        asked[request].to_string().matches(text).count()
    };
    assert_eq!((count(0, "TOP RULES"), count(0, "WEB RULES")), (1, 0));
    assert_eq!(count(1, "WEB RULES"), 0);
    // With the first file from there, and not again with the next.
    assert_eq!((count(2, "WEB RULES"), count(2, "STYLE RULES")), (1, 1));
    assert_eq!((count(4, "WEB RULES"), count(4, "API RULES")), (1, 1));

    // A new conversation does not have them yet.
    agent.clear_conversation().unwrap();
    agent.run_prompt("Read it", Vec::new(), &sink).unwrap();
    assert_eq!((count(5, "WEB RULES"), count(6, "WEB RULES")), (0, 1));
}
