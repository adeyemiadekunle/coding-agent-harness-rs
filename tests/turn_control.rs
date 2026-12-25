//! Steering, stopping and queueing while a turn runs, against a local model server that answers
//! when the test tells it to.
#![cfg(unix)]

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink, HarnessEvent};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Requests as they arrive, each with a way to answer it. One that is not answered hangs.
struct Model {
    url: String,
    requests: Receiver<(Value, std::net::TcpStream)>,
}

impl Model {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, requests) = channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body = serde_json::from_slice(&body).unwrap();
                let _ = tx.send((body, reader.into_inner()));
            }
        });
        Self { url, requests }
    }

    fn next(&self) -> (Value, std::net::TcpStream) {
        let limit = Duration::from_secs(20);
        self.requests.recv_timeout(limit).expect("a request")
    }

    fn answer(stream: &mut std::net::TcpStream, message: Value) {
        let reason = if message["tool_calls"].is_null() {
            "stop"
        } else {
            "tool_calls"
        };
        let body = json!({ "choices": [{ "message": message, "finish_reason": reason }] });
        let body = body.to_string();
        let len = body.len();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}").unwrap();
    }

    fn say(&self, text: &str) -> Value {
        let (request, mut stream) = self.next();
        Self::answer(&mut stream, json!({ "role": "assistant", "content": text }));
        request
    }

    fn call(&self, tool: &str, args: Value) -> Value {
        let (request, mut stream) = self.next();
        let function = json!({ "name": tool, "arguments": args.to_string() });
        let call = json!({ "id": "c1", "type": "function", "function": function });
        Self::answer(
            &mut stream,
            json!({ "role": "assistant", "content": "", "tool_calls": [call] }),
        );
        request
    }
}

fn harness(dir: &TempDir, model: &Model, stream: bool) -> AgentHarness {
    let options = ClientOptions {
        base_url: Some(model.url.clone()),
        api_key: Some("test-key".into()),
        ..Default::default()
    };
    let policy = WorkspacePolicy::new(dir.path().into(), PermissionMode::WorkspaceWrite).unwrap();
    let config = AgentConfig {
        stream,
        verify: false,
        max_retries: 3,
        ..Default::default()
    };
    let client = Arc::new(LlmClient::from_spec("openai/test", options));
    AgentHarness::new(client, policy, config)
}

/// Without this, a failed check would wait for the turn forever.
struct StopOnPanic(kestrel::turn::TurnControl);

impl Drop for StopOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.stop();
        }
    }
}

/// Runs a turn on another thread while `meanwhile` acts as the model and the user.
fn turn<T>(
    h: &mut AgentHarness,
    meanwhile: impl FnOnce(kestrel::turn::TurnControl) -> T,
) -> (String, Vec<HarnessEvent>, T) {
    let sink = CollectingEventSink::default();
    let control = h.control.clone();
    control.begin();
    let (reply, seen) = std::thread::scope(|s| {
        let running = s.spawn(|| h.run_prompt("do it", Vec::new(), &sink).unwrap());
        let _failed = StopOnPanic(control.clone());
        let seen = meanwhile(control);
        (running.join().unwrap(), seen)
    });
    let events = sink.events.lock().unwrap().clone();
    (reply, events, seen)
}

#[test]
fn steering_reaches_the_model_at_its_next_step() {
    let (dir, model) = (TempDir::new().unwrap(), Model::start());
    let mut h = harness(&dir, &model, false);
    let (reply, events, _) = turn(&mut h, |control| {
        let (_, mut stream) = model.next();
        assert!(control.steer("leave the tests alone"));
        let call = json!({ "id": "c1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"echo hi\"}" } });
        Model::answer(
            &mut stream,
            json!({ "role": "assistant", "content": "", "tool_calls": [call] }),
        );
        // It follows the result of the tool that ran.
        let (request, mut stream) = model.next();
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages[messages.len() - 2]["role"], "tool");
        assert!(messages
            .last()
            .unwrap()
            .to_string()
            .contains("leave the tests alone"));

        // A message sent while the model gives its final answer keeps the turn going.
        assert!(control.steer("one more thing"));
        Model::answer(
            &mut stream,
            json!({ "role": "assistant", "content": "first answer" }),
        );
        assert!(model.say("second answer")["messages"]
            .to_string()
            .contains("one more thing"));
    });
    assert_eq!(reply, "second answer");
    let steered = events
        .iter()
        .filter(|e| matches!(e, HarnessEvent::Steered { .. }));
    assert_eq!(steered.count(), 2);
    assert!(!h.was_stopped && !h.control.steer("too late") && !h.control.stop());
}

#[test]
fn a_stop_ends_a_hanging_request_and_the_next_turn_goes_on() {
    let (dir, model) = (TempDir::new().unwrap(), Model::start());
    let mut h = harness(&dir, &model, true);
    let (reply, events, waited) = turn(&mut h, |control| {
        let (_, mut stream) = model.next();
        let part = json!({ "choices": [{ "delta": { "content": "Half of the" } }] });
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {part}\n\n"
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(control.steer("not seen"));
        assert!(control.stop());
        assert!(!control.steer("refused"));
        (Instant::now(), stream)
    });
    assert!(waited.0.elapsed() < Duration::from_secs(2));
    assert!(
        reply.starts_with("Half of the") && reply.contains("[Stopped by the user.]"),
        "{reply}"
    );
    assert!(h.was_stopped);
    assert!(events
        .iter()
        .any(|e| matches!(e, HarnessEvent::TurnStopped)));
    assert_eq!(h.control.take_unsent(), ["not seen"]);

    // What was said is kept, and no request was sent again.
    let (_, _, request) = turn(&mut h, |_| {
        let (request, mut stream) = model.next();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {}\n\ndata: [DONE]\n\n",
            json!({ "choices": [{ "delta": { "content": "ok" }, "finish_reason": "stop" }] })).unwrap();
        request
    });
    let messages = request["messages"].to_string();
    assert!(messages.contains("Half of the") && !messages.contains("not seen"));
    assert!(!h.was_stopped);
}

#[test]
fn a_stop_ends_commands_scripts_and_subagents() {
    let nested = json!({ "code": "tools.bash({command: 'touch started; sleep 30; touch late'}); tools.bash({command: 'touch late'});" });
    let cases = [
        (
            "bash",
            json!({ "command": "touch started; sleep 30; touch late" }),
        ),
        ("code_execute", nested),
        ("subagent", json!({ "prompt": "work", "mode": "worker" })),
    ];
    for (tool, args) in cases {
        let (dir, model) = (TempDir::new().unwrap(), Model::start());
        let mut h = harness(&dir, &model, false);
        let (_, _, stopped) = turn(&mut h, |control| {
            model.call(tool, args);
            if tool == "subagent" {
                model.call(
                    "bash",
                    json!({ "command": "touch started; sleep 30; touch late" }),
                );
            }
            let start = Instant::now();
            while !dir.path().join("started").exists() {
                // A request here means that the tool is already over.
                let early = model.requests.recv_timeout(Duration::from_millis(10));
                assert!(early.is_err(), "{tool}: {}", early.unwrap().0["messages"]);
                assert!(start.elapsed() < Duration::from_secs(10), "{tool}");
            }
            assert!(control.stop());
            Instant::now()
        });
        let took = stopped.elapsed();
        assert!(took < Duration::from_secs(4), "{tool} took {took:?}");
        assert!(h.was_stopped && !dir.path().join("late").exists(), "{tool}");
        // Every call has a result, or providers refuse the conversation.
        let messages = serde_json::to_string(&h.session.messages).unwrap();
        assert!(messages.contains("Stopped by the user"), "{messages}");
        let (_, _, next) = turn(&mut h, |_| model.say("fine"));
        let next = next["messages"].as_array().unwrap().clone();
        assert!(next
            .iter()
            .any(|m| m["role"] == "tool" && m["tool_call_id"] == "c1"));
    }
}

#[test]
fn a_stopped_subagent_does_not_merge_its_worktree() {
    let (dir, model) = (TempDir::new().unwrap(), Model::start());
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "a",
        ],
    ] {
        assert!(Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success());
    }
    let mut h = harness(&dir, &model, false);
    turn(&mut h, |control| {
        model.call("subagent", json!({ "prompt": "work", "mode": "worker", "isolation": "worktree", "auto_merge": true }));
        model.call(
            "write_file",
            json!({ "path": "half.txt", "content": "half" }),
        );
        let _hangs = model.next();
        control.stop();
    });
    assert!(!dir.path().join("half.txt").exists());
    let messages = serde_json::to_string(&h.session.messages).unwrap();
    assert!(messages.contains("kept in worktree"), "{messages}");
}

struct Rpc {
    child: Child,
    lines: std::io::Lines<BufReader<std::process::ChildStdout>>,
}

impl Rpc {
    fn start(dir: &TempDir, home: &TempDir, model: &Model) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kestrel"))
            .args([
                "--no-stream",
                "-m",
                "openai/a",
                "--base-url",
                &model.url,
                "serve",
                "--stdio",
            ])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", home.path())
            .env("KESTREL_CREDENTIAL_STORE", "file")
            .env("OPENAI_API_KEY", "test-key")
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Self { child, lines }
    }

    fn send(&mut self, id: u32, method: &str, params: Value) {
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.child.stdin.as_mut().unwrap(), "{request}").unwrap();
    }

    fn reply(&mut self) -> Value {
        loop {
            let line = self.lines.next().unwrap().unwrap();
            let message: Value = serde_json::from_str(&line).unwrap();
            if !message["id"].is_null() {
                return message;
            }
        }
    }
}

#[test]
fn json_rpc_steers_queues_and_stops() {
    let (dir, home, model) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        Model::start(),
    );
    let mut rpc = Rpc::start(&dir, &home, &model);

    // Sent at once: the steering must wait for the prompt to start.
    rpc.send(1, "session.prompt", json!({ "prompt": "hi" }));
    rpc.send(2, "session.steer", json!({ "message": "be brief" }));
    assert_eq!(rpc.reply()["result"]["accepted"], true);
    let (_, mut first) = model.next();
    rpc.send(3, "session.prompt", json!({ "prompt": "no" }));
    let refused = rpc.reply();
    assert_eq!(refused["error"]["code"], -32009);
    assert!(refused.to_string().contains("queue"));
    rpc.send(
        4,
        "session.switch_model",
        json!({ "model": "openai/b", "queue": true }),
    );
    rpc.send(
        5,
        "session.prompt",
        json!({ "prompt": "next", "queue": true }),
    );
    Model::answer(&mut first, json!({ "role": "assistant", "content": "one" }));
    // It may have come before the first step or during it.
    let (mut request, mut stream) = model.next();
    if request["model"] == "a" {
        assert!(request["messages"].to_string().contains("be brief"));
        Model::answer(
            &mut stream,
            json!({ "role": "assistant", "content": "brief" }),
        );
        (request, stream) = model.next();
    }
    assert_eq!(rpc.reply()["id"], 1);
    let switched = rpc.reply();
    assert!(switched["id"] == 4 && switched["result"]["model"] == "openai/b");
    assert_eq!(request["model"], "b");

    // A stop drops prompts that wait, but not a model change.
    rpc.send(
        6,
        "session.prompt",
        json!({ "prompt": "dropped", "queue": true }),
    );
    rpc.send(
        7,
        "session.switch_model",
        json!({ "model": "openai/c", "queue": true }),
    );
    rpc.send(8, "session.stop", json!({}));
    let mut replies: Vec<Value> = (0..4).map(|_| rpc.reply()).collect();
    replies.sort_by_key(|r| r["id"].as_u64());
    assert_eq!(replies[0]["result"]["stopped"], true, "{replies:?}");
    assert_eq!(replies[1]["error"]["code"], -32010);
    assert_eq!(replies[2]["result"]["model"], "openai/c");
    assert_eq!(replies[3]["result"]["stopped"], true);
    drop(stream);

    rpc.send(9, "session.stop", json!({}));
    assert_eq!(rpc.reply()["result"]["stopped"], false);
    rpc.send(10, "session.steer", json!({ "message": "late" }));
    assert_eq!(rpc.reply()["result"]["accepted"], false);
    drop(rpc.child.stdin.take());
    assert!(rpc.child.wait().unwrap().success());
}

#[test]
fn json_rpc_passes_questions_on_to_the_program() {
    let (dir, home, model) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        Model::start(),
    );
    let mut rpc = Rpc::start(&dir, &home, &model);
    let question = json!({ "question": "Which color?", "options": ["Red", "Blue"] });
    let answer = |rpc: &mut Rpc, id: &Value, text: &str| {
        let answer = json!({ "jsonrpc": "2.0", "id": id, "result": { "answer": text } });
        writeln!(rpc.child.stdin.as_mut().unwrap(), "{answer}").unwrap();
    };

    // A program that does not say so cannot answer.
    rpc.send(1, "session.prompt", json!({ "prompt": "hi" }));
    assert!(!model.say("one")["tools"].to_string().contains("ask_user"));
    assert_eq!(rpc.reply()["result"]["outcome"], "finished");

    let ask = json!({ "prompt": "hi", "questions": true });
    rpc.send(2, "session.prompt", ask.clone());
    model.call("ask_user", question.clone());
    let asked = rpc.reply();
    assert_eq!(asked["method"], "question.ask");
    let expected = json!({ "text": "Which color?", "options": ["Red", "Blue"] });
    assert_eq!(asked["params"], expected);
    answer(&mut rpc, &asked["id"], " Green ");
    let told = model.say("two")["messages"].to_string();
    assert!(told.contains("The user answered: Green"), "{told}");
    assert_eq!(rpc.reply()["result"]["reply"], "two");

    // A stop does not wait for the answer, and one that comes too late does no harm.
    rpc.send(3, "session.prompt", ask.clone());
    model.call("ask_user", question.clone());
    let asked = rpc.reply();
    rpc.send(4, "session.stop", json!({}));
    let mut replies = [rpc.reply(), rpc.reply()];
    replies.sort_by_key(|r| r["id"].as_u64());
    assert_eq!(replies[0]["result"]["outcome"], "stopped");
    answer(&mut rpc, &asked["id"], "Red");

    for (limit, is_fine) in [(json!(0), false), (json!("1"), false), (json!(2.5), true)] {
        rpc.send(5, "session.set_max_cost", json!({ "max_cost_usd": limit }));
        assert_eq!(rpc.reply()["error"].is_null(), is_fine, "{limit}");
    }
    rpc.send(6, "session.set_max_cost", json!({ "max_cost_usd": null }));
    assert!(rpc.reply()["result"]["max_cost_usd"].is_null());

    // Once the input has ended, nobody can answer.
    rpc.send(7, "session.prompt", ask);
    let (_, mut stream) = model.next();
    drop(rpc.child.stdin.take());
    std::thread::sleep(Duration::from_millis(200));
    let function = json!({ "name": "ask_user", "arguments": question.to_string() });
    let call = json!({ "id": "c1", "type": "function", "function": function });
    let message = json!({ "role": "assistant", "content": "", "tool_calls": [call] });
    Model::answer(&mut stream, message);
    let told = model.say("three")["messages"].to_string();
    assert!(told.contains("The user gave no answer"), "{told}");
    assert!(rpc.child.wait().unwrap().success());
}
