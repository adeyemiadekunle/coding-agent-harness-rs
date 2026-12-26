//! Code that is suggested while the user types, through every way into Kestrel.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use tempfile::TempDir;

/// Reads the head and the JSON body of one request.
fn read_request(stream: &mut TcpStream) -> (String, Value) {
    let (mut read, mut part) = (Vec::new(), [0; 8192]);
    loop {
        let n = stream.read(&mut part).unwrap();
        read.extend_from_slice(&part[..n]);
        let text = String::from_utf8_lossy(&read).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            if let Ok(body) = serde_json::from_str(body) {
                return (head.to_string(), body);
            }
        }
        assert!(n > 0, "{text}");
    }
}

/// A server that fills gaps at once, and answers in conversations only when `release` is used.
struct Model {
    url: String,
    asked: Arc<Mutex<Vec<(String, Value)>>>,
    release: mpsc::Sender<()>,
}

fn model() -> Model {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (release, held) = mpsc::channel();
    let (noted, held) = (asked.clone(), Arc::new(Mutex::new(held)));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, noted, held) = (stream.unwrap(), noted.clone(), held.clone());
            std::thread::spawn(move || {
                let (head, body) = read_request(&mut stream);
                let is_gap = head.starts_with("POST /v1/fim/completions ");
                noted.lock().unwrap().push((head, body));
                let body = if is_gap {
                    let usage = json!({ "prompt_tokens": 1000, "completion_tokens": 0 });
                    json!({ "choices": [{ "text": "b();" }], "usage": usage }).to_string()
                } else {
                    let _ = held.lock().unwrap().recv();
                    let delta = json!({ "delta": { "content": "Done." }, "finish_reason": "stop" });
                    let event = json!({ "choices": [delta] });
                    format!("data: {event}\n\ndata: [DONE]\n\n")
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    Model {
        url,
        asked,
        release,
    }
}

struct Program {
    child: Child,
    out: BufReader<ChildStdout>,
    home: TempDir,
    ws: TempDir,
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Program {
    fn start(model: &Model, more: &str, args: &[&str]) -> Self {
        let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let settings = format!(
            "default_model = \"mine\"\n{more}\n[profiles.mine]\nprovider = \"openai\"\n\
             model = \"made-up\"\nbase_url = \"{}\"\napi_key = \"k\"\ninput_cost_per_m = 1000.0\n\
             output_cost_per_m = 1000.0\n",
            model.url
        );
        std::fs::write(home.path().join("own.toml"), settings).unwrap();
        // Else opening the project would not be allowed to choose who gets its code.
        std::fs::write(
            ws.path().join("kestrel.toml"),
            "suggestion_model = \"mock://project\"\n",
        )
        .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_kestrel"));
        command.current_dir(ws.path()).env_clear();
        for name in ["PATH", "SystemRoot", "TEMP", "TMP"] {
            command.envs(std::env::var_os(name).map(|value| (name, value)));
        }
        let mut child = command
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("KESTREL_CREDENTIAL_STORE", "file")
            .env("KESTREL_TEST_USAGE_DIR", home.path().join("usage"))
            .env("KESTREL_HTTP_TOKEN", "made-up-token")
            .arg("--config")
            .arg(home.path().join("own.toml"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            out,
            home,
            ws,
        }
    }

    fn send(&mut self, id: u64, method: &str, params: Value) {
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.child.stdin.as_mut().unwrap(), "{line}").unwrap();
    }

    /// The answer to a request, without what comes before it.
    fn reply(&mut self, id: u64) -> Value {
        loop {
            let mut line = String::new();
            assert!(self.out.read_line(&mut line).unwrap() > 0, "it ended");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id && message.get("method").is_none() {
                return message;
            }
        }
    }

    fn usage(&self) -> String {
        let dir = std::fs::read_dir(self.home.path().join("usage")).unwrap();
        let files = dir.map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap());
        files.collect()
    }
}

const ON: &str = "suggestion_model = \"mine\"";

fn cursor() -> Value {
    json!({ "path": "a.rs", "before": "let x = ", "after": ";\n" })
}

#[test]
fn suggestions_do_not_wait_for_a_turn() {
    let model = model();
    let mut kestrel = Program::start(&model, ON, &["serve", "--stdio"]);
    kestrel.send(1, "session.prompt", json!({ "prompt": "Take your time" }));
    kestrel.send(2, "code.suggest", cursor());
    let found = kestrel.reply(2)["result"].clone();
    assert_eq!(
        found,
        json!({ "text": "b()", "cost_usd": 1.0, "model": "mine" })
    );
    model.release.send(()).unwrap();
    assert_eq!(kestrel.reply(1)["result"]["reply"], "Done.");
    let usage = kestrel.usage();
    assert!(usage.contains("\"session\":\"suggestions\""), "{usage}");
    // The conversation knows nothing of it.
    kestrel.send(3, "session.messages", json!({}));
    assert!(!kestrel.reply(3).to_string().contains("let x"));
    kestrel.send(4, "code.suggest", json!({ "before": 5 }));
    assert_eq!(kestrel.reply(4)["error"]["code"], -32602);
}

#[test]
fn a_project_does_not_choose_who_gets_the_code() {
    let model = model();
    let mut kestrel = Program::start(&model, "", &["serve", "--stdio"]);
    kestrel.send(1, "code.suggest", cursor());
    let error = kestrel.reply(1)["error"]["message"].to_string();
    assert!(error.contains("no model is chosen"), "{error}");
    assert!(model.asked.lock().unwrap().is_empty());
}

#[test]
fn the_spending_limit_counts_for_suggestions() {
    let model = model();
    let settings = format!("{ON}\nmax_cost_usd = 1.5");
    let mut kestrel = Program::start(&model, &settings, &["serve", "--stdio"]);
    for id in 1..=2 {
        kestrel.send(id, "code.suggest", cursor());
        assert_eq!(kestrel.reply(id)["result"]["text"], "b()");
    }
    kestrel.send(3, "code.suggest", cursor());
    let error = kestrel.reply(3)["error"]["message"].to_string();
    assert!(error.contains("your limit"), "{error}");
    assert_eq!(model.asked.lock().unwrap().len(), 2);
}

#[test]
fn editors_can_ask_over_http_as_they_ask_openai() {
    let model = model();
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap().to_string();
    drop(free);
    let _kestrel = Program::start(&model, ON, &["serve", "--http", &address]);
    let ask = |path: &str, token: &str, body: Value| {
        let mut stream = (0..200)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(25));
                TcpStream::connect(&address).ok()
            })
            .unwrap();
        let body = body.to_string();
        write!(
            stream,
            "POST {path} HTTP/1.1\r\nhost: {address}\r\nauthorization: Bearer {token}\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    // This is what Zed sends.
    let zed = json!({
        "model": "kestrel",
        "prompt": "<|fim_prefix|>let x = <|fim_suffix|>;\n<|fim_middle|>",
        "max_tokens": 256, "temperature": 0.2, "stop": ["<|endoftext|>"],
    });
    let answer = ask("/v1/completions", "made-up-token", zed.clone());
    let body: Value = serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["choices"][0]["text"], "b()", "{answer}");
    let asked = model.asked.lock().unwrap().last().unwrap().1.clone();
    assert_eq!(
        (asked["prompt"].as_str(), asked["suffix"].as_str()),
        (Some("let x = "), Some(";\n"))
    );
    assert!(ask("/v1/suggest", "made-up-token", cursor()).contains("\"text\":\"b()\""));
    assert!(ask("/v1/completions", "wrong", zed).starts_with("HTTP/1.1 401"));
}

#[test]
fn the_extension_of_an_editor_can_ask() {
    let model = model();
    let mut kestrel = Program::start(&model, ON, &["acp"]);
    let cwd: &Path = kestrel.ws.path();
    let new = json!({ "cwd": cwd, "mcpServers": [] });
    kestrel.send(1, "session/new", new);
    let session = kestrel.reply(1)["result"].clone();
    assert_eq!(session["_meta"]["kestrel"]["suggestionModel"], "mine");
    let id = &session["sessionId"];
    let prompt = json!([{ "type": "text", "text": "Take your time" }]);
    kestrel.send(
        2,
        "session/prompt",
        json!({ "sessionId": id, "prompt": prompt }),
    );
    let params = json!({ "sessionId": id, "cursor": cursor() });
    kestrel.send(3, "_kestrel/suggest", params);
    assert_eq!(kestrel.reply(3)["result"]["text"], "b()");
    model.release.send(()).unwrap();
    assert_eq!(kestrel.reply(2)["result"]["stopReason"], "end_turn");
}
