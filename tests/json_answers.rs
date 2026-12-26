//! Turns that end with JSON of a shape that a program asked for.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink, HarnessEvent, TurnOutcome};
use kestrel::llm::transport::{HttpTransport, LlmError};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// Gives these replies one after another, and keeps what it was asked.
struct Replies {
    left: Mutex<VecDeque<Value>>,
    asked: Mutex<Vec<Value>>,
}

fn call(name: &str, args: Value) -> Value {
    let function = json!({ "name": name, "arguments": args.to_string() });
    json!({ "content": null, "tool_calls": [{ "id": "c", "type": "function", "function": function }] })
}

fn text(text: &str) -> Value {
    json!({ "content": text })
}

impl HttpTransport for Replies {
    fn send_stream(
        &self,
        _method: &str,
        _url: &str,
        _headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let body = serde_json::from_slice(body.unwrap()).unwrap();
        self.asked.lock().unwrap().push(body);
        let next = self.left.lock().unwrap().pop_front();
        let message = next.unwrap_or_else(|| text("That is all."));
        let reply = json!({ "choices": [{ "message": message, "finish_reason": "stop" }] });
        on_chunk(reply.to_string().as_bytes())?;
        Ok((200, Vec::new()))
    }
}

fn agent(dir: &TempDir, replies: Vec<Value>, max_steps: usize) -> (AgentHarness, Arc<Replies>) {
    let model = Arc::new(Replies {
        left: Mutex::new(replies.into()),
        asked: Mutex::default(),
    });
    let options = ClientOptions {
        base_url: Some("http://mock.local".into()),
        api_key: Some("k".into()),
        transport: Some(model.clone()),
        ..Default::default()
    };
    let agent = AgentHarness::new(
        Arc::new(LlmClient::from_spec("openai/some-model", options)),
        WorkspacePolicy::new(dir.path().to_path_buf(), PermissionMode::ReadOnly).unwrap(),
        AgentConfig {
            stream: false,
            max_steps,
            ..Default::default()
        },
    );
    (agent, model)
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": { "risk": { "enum": ["low", "high"] }, "files": { "type": "integer" } },
        "required": ["risk"],
        "additionalProperties": false,
    })
}

fn tools_of(request: &Value) -> Vec<&str> {
    let tools = request["tools"].as_array().unwrap().iter();
    tools
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect()
}

#[test]
fn an_answer_has_to_fit_and_ends_the_turn() {
    let dir = TempDir::new().unwrap();
    let wrong = call("final_answer", json!({ "risk": "medium" }));
    let right = call("final_answer", json!({ "risk": "low", "files": 2 }));
    let (mut agent, model) = agent(&dir, vec![wrong, right, text("Hello.")], 10);
    let sink = CollectingEventSink::default();
    let reply = agent.run_for_json("Judge it", vec![], &schema(), &sink);
    let answer = json!({ "risk": "low", "files": 2 });
    assert_eq!(
        serde_json::from_str::<Value>(&reply.unwrap()).unwrap(),
        answer
    );
    assert_eq!(agent.answer, Some(answer.clone()));
    assert_eq!(agent.outcome, TurnOutcome::Finished);
    let events = sink.events.lock().unwrap();
    let end = events
        .iter()
        .find(|e| matches!(e, HarnessEvent::TurnFinished { .. }));
    assert_eq!(serde_json::to_value(end).unwrap()["answer"], answer);

    // The next turn is one like any other, and knows the answer.
    agent
        .run_prompt("Thanks", vec![], &CollectingEventSink::default())
        .unwrap();
    assert_eq!(agent.answer, None);
    let asked = model.asked.lock().unwrap();
    assert_eq!(asked.len(), 3);
    let tool = asked[0]["tools"].as_array().unwrap().iter();
    let tool = tool.map(|tool| &tool["function"]);
    let tool = tool
        .clone()
        .find(|tool| tool["name"] == "final_answer")
        .unwrap();
    assert_eq!(tool["parameters"]["required"], json!(["risk"]));
    let refused = asked[1]["messages"].as_array().unwrap().last().unwrap();
    assert!(
        refused["content"]
            .as_str()
            .unwrap()
            .contains("risk has to be one of"),
        "{refused}"
    );
    assert!(!tools_of(&asked[2]).contains(&"final_answer"));
    let roles: Vec<_> = asked[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| &m["role"])
        .collect();
    assert_eq!(roles[roles.len() - 3..], ["tool", "assistant", "user"]);
}

#[test]
fn other_ways_to_answer() {
    let dir = TempDir::new().unwrap();
    // As text that fits, also in a block.
    for said in ["{\"risk\": \"high\"}", "```json\n{\"risk\": \"high\"}\n```"] {
        let (mut agent, model) = agent(&dir, vec![text(said)], 10);
        agent
            .run_for_json(
                "Judge it",
                vec![],
                &schema(),
                &CollectingEventSink::default(),
            )
            .unwrap();
        assert_eq!(agent.answer, Some(json!({ "risk": "high" })));
        assert_eq!(model.asked.lock().unwrap().len(), 1);
    }
    // After a reminder, and not an object.
    let list = json!({
        "type": "array",
        "items": { "$ref": "#/$defs/name" },
        "$defs": { "name": { "type": "string" } },
    });
    let given = call("final_answer", json!({ "answer": ["a", "b"] }));
    let (mut one, model) = agent(&dir, vec![text("Names: a and b"), given], 10);
    let reply = one.run_for_json("Names?", vec![], &list, &CollectingEventSink::default());
    assert_eq!(one.answer, Some(json!(["a", "b"])));
    assert!(reply.unwrap().starts_with("[\n"));
    let asked = model.asked.lock().unwrap();
    let tools = asked[0]["tools"].to_string();
    assert!(
        tools.contains(r##""answer":{"items":{"$ref":"#/$defs/name"},"type":"array"}"##),
        "{tools}"
    );
    let reminder = asked[1]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .to_string();
    assert!(
        reminder.contains("A program waits for your answer"),
        "{reminder}"
    );
}

#[test]
fn no_answer_is_told_from_an_answer() {
    let dir = TempDir::new().unwrap();
    let sink = CollectingEventSink::default();
    // The model does not want to. It is only reminded twice.
    let (mut stubborn, model) = agent(&dir, vec![], 10);
    let reply = stubborn
        .run_for_json("Judge it", vec![], &schema(), &sink)
        .unwrap();
    assert_eq!((reply.as_str(), &stubborn.answer), ("That is all.", &None));
    assert_eq!(model.asked.lock().unwrap().len(), 3);
    // The steps run out.
    let look = call("glob_files", json!({ "pattern": "*.x" }));
    let (mut slow, _) = agent(&dir, vec![look], 1);
    slow.run_for_json("Judge it", vec![], &schema(), &sink)
        .unwrap();
    assert_eq!(
        (slow.outcome, &slow.answer),
        (TurnOutcome::StepLimit, &None)
    );
    // A schema that makes no sense is no reason to ask a model.
    let (mut never, model) = agent(&dir, vec![], 10);
    let bad = json!({ "type": "text" });
    let error = never
        .run_for_json("Judge it", vec![], &bad, &sink)
        .unwrap_err();
    assert!(error.to_string().contains("unknown type"), "{error}");
    assert!(model.asked.lock().unwrap().is_empty());
}

/// A server for the program itself, which gives the same reply to every request.
fn serve(message: Value) -> String {
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in server.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim().to_ascii_lowercase();
                if let Some(n) = line.strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                if line.is_empty() {
                    break;
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let body = json!({ "choices": [{ "message": message, "finish_reason": "stop" }] });
            let body = body.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    url
}

#[test]
fn the_program_writes_only_the_answer() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("schema.json"), schema().to_string()).unwrap();
    let kestrel = |message: Value, schema: &str, more: &[&str]| {
        let mut run = Command::new(env!("CARGO_BIN_EXE_kestrel"));
        let url = serve(message);
        run.args([
            "--no-stream",
            "--model",
            "openai/some-model",
            "--base-url",
            &url,
        ]);
        run.args(["run", "Judge it", "--schema", schema]).args(more);
        run.current_dir(dir.path()).env_clear();
        for name in ["PATH", "SystemRoot", "TEMP", "TMP"] {
            run.envs(std::env::var_os(name).map(|value| (name, value)));
        }
        run.env("HOME", dir.path()).env("USERPROFILE", dir.path());
        run.env("OPENAI_API_KEY", "k")
            .env("KESTREL_CREDENTIAL_STORE", "file");
        let done = run.output().unwrap();
        let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
        (done.status.code(), text(done.stdout), text(done.stderr))
    };
    let mut answer = call("final_answer", json!({ "risk": "low" }));
    answer["content"] = json!("Here it is:");
    let (code, out, err) = kestrel(answer.clone(), "schema.json", &[]);
    assert_eq!(
        (code, out.as_str()),
        (Some(0), "{\n  \"risk\": \"low\"\n}\n"),
        "{err}"
    );
    let (_, out, _) = kestrel(answer, &schema().to_string(), &["--json-events"]);
    let last: Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    assert_eq!(last["answer"]["risk"], "low");
    let (code, out, err) = kestrel(text("No."), "schema.json", &[]);
    assert_eq!((code, out.as_str()), (Some(1), ""), "{err}");
    assert!(err.contains("no answer that fits the schema"), "{err}");
    for bad in ["missing.json", "{ \"type\": \"text\" }", "{"] {
        let (code, _, err) = kestrel(text("No."), bad, &[]);
        assert!(code == Some(1) && err.contains("schema"), "{bad}: {err}");
    }
}
