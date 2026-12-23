//! Where API keys are saved, who receives them, and that the model never sees them. Everything
//! runs the real binary against local servers, with a throwaway home directory.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// A provider that accepts one key and records every key it is sent.
struct Provider {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Provider {
    /// `accepts` of `None` answers any key; `chat_status` is the answer to completion requests.
    fn start(accepts: Option<&'static str>, chat_status: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut first, mut key, mut length) = (String::new(), String::new(), 0usize);
                reader.read_line(&mut first).unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    let (name, value) = line.trim().split_once(':').unwrap();
                    match name.to_ascii_lowercase().as_str() {
                        "authorization" => {
                            key = value.trim().trim_start_matches("Bearer ").to_string()
                        }
                        "x-api-key" => key = value.trim().to_string(),
                        "content-length" => length = value.trim().parse().unwrap(),
                        _ => {}
                    }
                }
                let _ = reader.read_exact(&mut vec![0; length]);
                log.lock().unwrap().push(key.clone());
                let (status, body) = if accepts.is_some_and(|k| k != key) {
                    let msg = format!("{{\"error\":{{\"message\":\"Incorrect key: {key}\"}}}}");
                    (401, msg)
                } else if first.starts_with("GET") {
                    (200, r#"{"data":[{"id":"some-model"}]}"#.to_string())
                } else if chat_status != 200 {
                    (chat_status, r#"{"error":{"message":"down"}}"#.into())
                } else if first.contains("/messages") {
                    (200, r#"{"content":[{"type":"text","text":"HELLO"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#.into())
                } else {
                    (200, r#"{"choices":[{"message":{"role":"assistant","content":"HELLO"},"finish_reason":"stop"}]}"#.into())
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { url, seen }
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

struct Home {
    home: TempDir,
    workspace: TempDir,
    env: Vec<(String, String)>,
}

impl Home {
    fn new() -> Self {
        Self {
            home: tempfile::tempdir().unwrap(),
            workspace: tempfile::tempdir().unwrap(),
            env: vec![("KESTREL_CREDENTIAL_STORE".into(), "file".into())],
        }
    }

    fn env(mut self, name: &str, value: &str) -> Self {
        self.env.push((name.into(), value.into()));
        self
    }

    fn start(&self, args: &[&str]) -> Child {
        Command::new(env!("CARGO_BIN_EXE_kestrel"))
            .args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", self.home.path())
            .envs(self.env.iter().cloned())
            .current_dir(self.workspace.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Sends each request to `serve --stdio` once the one before it was answered.
    fn call(&self, args: &[&str], requests: &[Value]) -> String {
        let mut child = self.start(args);
        let mut stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut said = String::new();
        for request in requests {
            writeln!(stdin, "{request}").unwrap();
            loop {
                let line = lines.next().expect(&said).unwrap();
                said.push_str(&line);
                said.push('\n');
                let message: Value = serde_json::from_str(&line).unwrap();
                if message["id"] == request["id"] {
                    break;
                }
            }
        }
        drop(stdin);
        child.wait().unwrap();
        said
    }

    fn run(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = self.start(args);
        // A command that does not read stdin may already have closed it.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn key_file(&self) -> PathBuf {
        let config = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".config"
        };
        self.home
            .path()
            .join(config)
            .join("kestrel/credentials.json")
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

const PROMPT: [&str; 5] = [
    "-m",
    "anthropic/claude-sonnet-5-6",
    "--no-stream",
    "run",
    "hi",
];

#[test]
fn login_saves_a_working_key_privately_and_logout_removes_it() {
    let provider = Provider::start(Some("good-key-12345"), 200);
    let home = Home::new().env("ANTHROPIC_BASE_URL", &provider.url);

    let missing = text(&home.run(&PROMPT, ""));
    assert!(
        missing.contains("kestrel auth login anthropic"),
        "{missing}"
    );

    let out = home.run(&["auth", "login", "anthropic"], "good-key-12345\n");
    assert!(out.status.success(), "{}", text(&out));
    assert!(!text(&out).contains("good-key-12345"));
    let mode = std::fs::metadata(home.key_file())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    for args in [&["auth", "list"][..], &["doctor"][..]] {
        let shown = text(&home.run(args, ""));
        assert!(shown.contains("credentials.json"), "{shown}");
        assert!(!shown.contains("good-key-12345"), "{shown}");
    }
    let reply = home.run(&PROMPT, "");
    assert!(text(&reply).contains("HELLO"), "{}", text(&reply));

    let out = home.run(&["auth", "logout", "anthropic"], "");
    assert!(out.status.success(), "{}", text(&out));
    assert!(!std::fs::read_to_string(home.key_file())
        .unwrap()
        .contains("good-key-12345"));
    assert!(!home.run(&PROMPT, "").status.success());
}

#[test]
fn login_refuses_keys_that_do_not_work() {
    let provider = Provider::start(Some("good-key-12345"), 200);
    let home = Home::new();
    let login = |url: &str, key: &str, extra: &[&str]| {
        let mut args = vec!["--base-url", url, "auth", "login", "openai"];
        args.extend(extra);
        home.run(&args, key)
    };

    let out = login(&provider.url, "wrong-key-999\n", &[]);
    assert!(!out.status.success());
    assert!(text(&out).contains("rejected"), "{}", text(&out));
    assert!(!text(&out).contains("wrong-key-999"), "{}", text(&out));
    assert!(!login(&provider.url, "\n", &[]).status.success());
    assert!(!login(&provider.url, "two words\n", &[]).status.success());

    let unreachable = "http://127.0.0.1:1";
    assert!(!login(unreachable, "some-key-123\n", &[]).status.success());
    assert!(!home.key_file().exists());
    assert!(login(unreachable, "some-key-123\n", &["--no-verify"])
        .status
        .success());
}

#[test]
fn login_says_when_an_endpoint_does_not_check_keys() {
    let provider = Provider::start(None, 200);
    let home = Home::new();
    let out = home.run(
        &["--base-url", &provider.url, "auth", "login", "compatible"],
        "any-key-1234\n",
    );
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("without checking keys"),
        "{}",
        text(&out)
    );
    let vague = home.run(&["auth", "login", "compatible"], "any-key-1234\n");
    assert!(text(&vague).contains("--base-url"), "{}", text(&vague));
}

#[test]
fn a_saved_key_goes_only_to_the_endpoint_it_was_saved_for() {
    let (ours, other) = (
        Provider::start(Some("good-key-12345"), 200),
        Provider::start(None, 200),
    );
    let home = Home::new();
    let out = home.run(
        &["--base-url", &ours.url, "auth", "login", "openai"],
        "good-key-12345",
    );
    assert!(out.status.success(), "{}", text(&out));
    home.run(
        &["--base-url", &other.url, "-m", "openai/x", "run", "hi"],
        "",
    );
    assert!(!other.seen().iter().any(|k| k == "good-key-12345"));

    // Nor does a key for OpenAI reach an unrelated compatible server.
    let home = Home::new().env("OPENAI_API_KEY", "openai-key-123");
    let args = [
        "--base-url",
        &other.url,
        "-m",
        "compatible/x",
        "--no-stream",
        "run",
        "hi",
    ];
    assert!(text(&home.run(&args, "")).contains("HELLO"));
    assert!(!other.seen().iter().any(|k| k == "openai-key-123"));
}

#[test]
fn the_main_models_key_is_not_sent_to_other_providers() {
    let (main, fallback) = (Provider::start(None, 503), Provider::start(None, 200));
    let home = Home::new()
        .env("KESTREL_API_KEY", "main-key-12345")
        .env("KESTREL_BASE_URL", &main.url)
        .env("ANTHROPIC_API_KEY", "claude-key-123")
        .env("ANTHROPIC_BASE_URL", &fallback.url);
    let run = |fallback_model: &str| {
        home.run(
            &[
                "-m",
                "openai/x",
                "--fallback-model",
                fallback_model,
                "--no-stream",
                "run",
                "hi",
            ],
            "",
        )
    };
    let out = run("anthropic/claude-sonnet-5-6");
    assert!(text(&out).contains("HELLO"), "{}", text(&out));
    assert!(main.seen().iter().all(|k| k == "main-key-12345"));
    assert_eq!(fallback.seen(), ["claude-key-123"]);

    // A fallback from the same provider does share the main model's key and endpoint.
    let before = main.seen().len();
    run("openai/y");
    let keys = main.seen()[before..].to_vec();
    assert!(
        keys.len() >= 2 && keys.iter().all(|k| k == "main-key-12345"),
        "{keys:?}"
    );
}

#[test]
fn switching_models_over_rpc_keeps_keys_with_their_provider() {
    let (openai, anthropic) = (Provider::start(None, 200), Provider::start(None, 200));
    let home = Home::new()
        .env("ANTHROPIC_API_KEY", "claude-key-123")
        .env("ANTHROPIC_BASE_URL", &anthropic.url);
    let first = json!({
        "model": "openai/a",
        "api_key": "rpc-key-12345",
        "base_url": openai.url,
    });
    let requests = [
        ("session.switch_model", first),
        ("session.switch_model", json!({ "model": "openai/b" })),
        ("session.prompt", json!({ "prompt": "hi" })),
        (
            "session.switch_model",
            json!({ "model": "anthropic/claude-sonnet-5-6" }),
        ),
        ("session.prompt", json!({ "prompt": "hi" })),
    ];
    let requests: Vec<Value> = requests
        .into_iter()
        .enumerate()
        .map(|(id, (method, params))| json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
        .collect();
    let said = home.call(&["--no-stream", "serve", "--stdio"], &requests);
    assert_eq!(openai.seen(), ["rpc-key-12345"], "{said}");
    assert_eq!(anthropic.seen(), ["claude-key-123"], "{said}");
}

#[test]
fn an_endpoint_without_keys_is_kept_when_switching_models() {
    let mut config = kestrel::config::HarnessConfig::default();
    let url = Some("http://10.0.0.5:11434".to_string());
    config.resolve_main_model("ollama/a", url.clone(), None, None);
    let base = |m: &str| {
        config
            .resolve_model_and_options(m, None, None, None)
            .1
            .base_url
    };
    assert_eq!(base("ollama/b"), url);
    assert_eq!(base("openai/x"), None);
}

#[test]
fn tools_do_not_reveal_workspace_keys() {
    let home = Home::new();
    let env_file = home.workspace.path().join(".env");
    let original = "PORT=3000\nMY_API_KEY=abcd1234efgh5678\nSHORT_PASSWORD=pw\n";
    std::fs::write(&env_file, original).unwrap();
    std::fs::create_dir(home.workspace.path().join("svc")).unwrap();
    std::fs::write(
        home.workspace.path().join("svc/prod.env"),
        "SVC_TOKEN=nested-token-42\n",
    )
    .unwrap();

    let show = |script: &str| text(&home.run(&["exec-code", script], ""));
    let scripts = [
        r#"print(tools.read_file({path: ".env"}));"#,
        r#"print(tools.grep_search({pattern: "KEY|PASSWORD|PORT", path: ".env"}));"#,
        r#"print(tools.grep_search({pattern: "TOKEN"}));"#,
        r#"print(tools.bash({command: "cat .env svc/prod.env"}));"#,
    ];
    for script in scripts {
        let out = show(script);
        assert!(out.contains("[hidden by kestrel]"), "{script}: {out}");
        for secret in ["abcd1234efgh5678", "nested-token-42"] {
            assert!(!out.contains(secret), "{script}: {out}");
        }
    }
    let read = show(scripts[0]);
    assert!(
        read.contains("PORT=3000") && read.contains("MY_API_KEY="),
        "{read}"
    );
    assert!(!read.contains("=pw"), "{read}");

    // Writing back what was read would destroy the key; editing another line does not.
    show(r#"tools.write_file({path: ".env", content: "MY_API_KEY=[hidden by kestrel]\n"});"#);
    assert_eq!(std::fs::read_to_string(&env_file).unwrap(), original);
    show(r#"tools.edit_file({path: ".env", old_string: "PORT=3000", new_string: "PORT=4000"});"#);
    assert_eq!(
        std::fs::read_to_string(&env_file).unwrap(),
        original.replace("3000", "4000")
    );
}
