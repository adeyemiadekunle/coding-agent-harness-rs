//! Programs that Kestrel starts, or that start Kestrel, and do not behave.
#![cfg(unix)]

use kestrel::mcp::McpClient;
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::sandbox::SandboxMode;
use kestrel::tasks::{BackgroundTaskManager, BackgroundTaskState};
use kestrel::turn::{join, StopSignal};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn policy(dir: &Path) -> WorkspacePolicy {
    let mut policy = WorkspacePolicy::new(dir.into(), PermissionMode::WorkspaceWrite).unwrap();
    policy.sandbox_mode = SandboxMode::EnvScrub;
    policy
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn runs(pid: &str) -> bool {
    let mut probe = Command::new("kill");
    let probe = probe.args(["-0", pid]).stderr(Stdio::null()).status();
    probe.unwrap().success()
}

#[test]
fn a_task_may_write_something_else_than_utf8() {
    let dir = TempDir::new().unwrap();
    let tasks = BackgroundTaskManager::new(dir.path().into());
    let command = "printf 'caf\\351\\n'; sleep 0.2; echo after && echo done > finished";
    let id = tasks
        .start(&policy(dir.path()), command, None, None)
        .unwrap()
        .id;
    until("the task did not go on", || {
        tasks.output(&id, 9).unwrap().1.contains("after")
    });
    until("the task did not finish", || {
        dir.path().join("finished").exists()
    });
}

#[test]
fn what_a_finished_task_left_running_is_stopped_too() {
    let dir = TempDir::new().unwrap();
    let tasks = BackgroundTaskManager::new(dir.path().into());
    let command = "sleep 300 & echo $! > pid.tmp; mv pid.tmp pid";
    let id = tasks
        .start(&policy(dir.path()), command, None, None)
        .unwrap()
        .id;
    until("the task did not end", || {
        tasks.status(&id).unwrap().state == BackgroundTaskState::Completed
    });
    let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
    assert!(runs(pid.trim()));
    drop(tasks);
    until("it is still running", || !runs(pid.trim()));
}

/// Answers `quick` at once and `slow` never, and writes down what it was told to cancel.
const SERVER: &str = r#"
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *notifications/cancelled*) printf '%s' "$line" > cancelled ;;
    *'"slow"'*) echo asked > asked ;;
    *'"quick"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"quick answer\"}]}}" ;;
    *initialize\"*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{\"tools\":{}}}}" ;;
    *'"id"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"error\":{\"code\":-32601,\"message\":\"no\"}}" ;;
  esac
done
"#;

#[test]
fn a_slow_mcp_call_holds_up_no_other_and_is_cancelled_with_the_turn() {
    let dir = TempDir::new().unwrap();
    let script = format!("cd '{}'\n{SERVER}", dir.path().display());
    let args = ["-c".to_string(), script];
    let client = McpClient::connect_stdio("fake", "sh", &args, &BTreeMap::new(), &[]).unwrap();
    let signal = StopSignal::default();
    let slow = std::thread::spawn({
        let (client, signal) = (client.clone(), signal.clone());
        move || {
            let _turn = join(Some(signal));
            client.call_tool("slow", json!({}))
        }
    });
    until("the server was not asked", || {
        dir.path().join("asked").exists()
    });

    let start = Instant::now();
    let quick = client.call_tool("quick", json!({})).unwrap();
    assert_eq!(quick.content, "quick answer");
    assert!(start.elapsed() < Duration::from_secs(5));

    signal.stop();
    let stopped = slow.join().unwrap().unwrap_err();
    assert!(stopped.to_string().contains("stopped"), "{stopped}");
    until("the server was not told", || {
        dir.path().join("cancelled").exists()
    });
    assert_eq!(
        client.call_tool("quick", json!({})).unwrap().content,
        "quick answer"
    );
}

#[test]
fn a_client_that_disappears_takes_the_turn_and_its_commands_with_it() {
    let (dir, home) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // Always asks for the same endless command.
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
            let _ = reader.read_exact(&mut vec![0; length]);
            let args = json!({ "command": "echo $$ > pid.tmp; mv pid.tmp pid; sleep 300; true" });
            let function = json!({ "name": "bash", "arguments": args.to_string() });
            let call = json!({ "id": "c", "type": "function", "function": function });
            let message = json!({ "role": "assistant", "content": "", "tool_calls": [call] });
            let body =
                json!({ "choices": [{ "message": message, "finish_reason": "tool_calls" }] });
            let body = body.to_string();
            let _ = write!(
                reader.into_inner(),
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_kestrel"))
        .args(["--no-stream", "-m", "openai/a", "--base-url", &url])
        .args(["--sandbox", "env-scrub", "serve", "--stdio"])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap())
        .env("HOME", home.path())
        .env("KESTREL_CREDENTIAL_STORE", "file")
        .env("OPENAI_API_KEY", "test-key")
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let prompt = json!({ "jsonrpc": "2.0", "id": 1, "method": "session.prompt", "params": { "prompt": "go" } });
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "{prompt}").unwrap();
    let file = dir.path().join("pid");
    until("the command did not start", || file.exists());
    let pid = std::fs::read_to_string(&file).unwrap();

    drop((input, child.stdout.take()));
    until("Kestrel goes on without its client", || {
        child.try_wait().unwrap().is_some()
    });
    until("the command goes on", || !runs(pid.trim()));
}
