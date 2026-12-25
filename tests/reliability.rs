//! Programs that Kestrel starts, or that start Kestrel, and do not behave.
#![cfg(unix)]

use kestrel::mcp::{McpClient, McpServerConfig};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::sandbox::SandboxMode;
use kestrel::tasks::{BackgroundTaskManager, BackgroundTaskState};
use kestrel::turn::{join, StopSignal};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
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

/// Like a server that does one thing at a time: `slow` waits for the file `go`, `crash` ends it,
/// and `who` says which copy answers.
const ONE_AT_A_TIME: &str = r#"
echo started >> starts
[ -e helper ] || { sleep 300 > helper.out & echo $! > helper; }
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  said=""
  case "$line" in
    *'"slow"'*) echo asked >> asked; while [ ! -e go ]; do sleep 0.05; done; said=slow ;;
    *'"crash"'*) exit 1 ;;
    *'"who"'*) said=$$ ;;
    *initialize\"*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{\"tools\":{}}}}" ;;
    *'"id"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"error\":{\"code\":-32601,\"message\":\"no\"}}" ;;
  esac
  [ -z "$said" ] || echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"$said\"}]}}"
done
"#;

fn one_at_a_time(dir: &TempDir, copies: Option<usize>) -> anyhow::Result<Arc<McpClient>> {
    let script = format!("cd '{}'\n{ONE_AT_A_TIME}", dir.path().display());
    let server = McpServerConfig {
        name: "single".into(),
        command: Some("sh".into()),
        args: vec!["-c".into(), script],
        copies,
        ..Default::default()
    };
    server.connect(&[])
}

fn lines(file: std::path::PathBuf) -> usize {
    std::fs::read_to_string(file).map_or(0, |text| text.lines().count())
}

#[test]
fn copies_of_an_mcp_server_work_side_by_side_up_to_the_limit() {
    let dir = TempDir::new().unwrap();
    let client = one_at_a_time(&dir, Some(2)).unwrap();
    // One is enough while nothing overlaps.
    let first = client.call_tool("who", json!({})).unwrap().content;
    assert_eq!(client.call_tool("who", json!({})).unwrap().content, first);
    assert_eq!(lines(dir.path().join("starts")), 1);

    let slow = |client: &Arc<McpClient>| {
        let client = client.clone();
        std::thread::spawn(move || client.call_tool("slow", json!({})).unwrap().content)
    };
    let mut running = vec![slow(&client)];
    until("the first call did not start", || {
        lines(dir.path().join("asked")) == 1
    });
    let start = Instant::now();
    let second = client.call_tool("who", json!({})).unwrap().content;
    assert_ne!(second, first);
    assert!(start.elapsed() < Duration::from_secs(4));

    running.push(slow(&client));
    until("the second call did not start", || {
        lines(dir.path().join("asked")) == 2
    });
    // Both are busy now, and there may be no third.
    let last = std::thread::spawn({
        let client = client.clone();
        move || client.call_tool("who", json!({})).unwrap().content
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(!last.is_finished());
    std::fs::write(dir.path().join("go"), "").unwrap();
    for call in running {
        assert_eq!(call.join().unwrap(), "slow");
    }
    assert!([first, second].contains(&last.join().unwrap()));
    assert_eq!(lines(dir.path().join("starts")), 2);
}

#[test]
fn an_mcp_server_that_is_stuck_or_has_stopped_is_started_again() {
    let dir = TempDir::new().unwrap();
    let client = one_at_a_time(&dir, None).unwrap();
    let first = client.call_tool("who", json!({})).unwrap().content;
    let signal = StopSignal::default();
    let slow = std::thread::spawn({
        let (client, signal) = (client.clone(), signal.clone());
        move || {
            let _turn = join(Some(signal));
            client.call_tool("slow", json!({}))
        }
    });
    until("the call did not start", || {
        lines(dir.path().join("asked")) == 1
    });
    signal.stop();
    slow.join().unwrap().unwrap_err();

    // It still works on the call that nobody waits for. Two calls at once start only one more.
    let calls = [(); 2].map(|()| {
        let client = client.clone();
        std::thread::spawn(move || client.call_tool("who", json!({})).unwrap().content)
    });
    let [one, two] = calls.map(|call| call.join().unwrap());
    assert_eq!(one, two);
    assert_ne!(one, first);
    until("the stuck server still runs", || !runs(&first));
    let helper = std::fs::read_to_string(dir.path().join("helper")).unwrap();
    until("what it started still runs", || !runs(helper.trim()));
    assert_eq!(lines(dir.path().join("starts")), 2);

    // The call that ends it is not repeated: it may have done something already.
    let crash = client.call_tool("crash", json!({})).unwrap_err();
    assert!(crash.to_string().contains("stopped"), "{crash}");
    assert_ne!(client.call_tool("who", json!({})).unwrap().content, one);
    assert_eq!(lines(dir.path().join("starts")), 3);
}

#[test]
fn the_number_of_copies_of_an_mcp_server_has_a_limit() {
    for copies in [0, 9] {
        let dir = TempDir::new().unwrap();
        let refused = one_at_a_time(&dir, Some(copies)).err().unwrap();
        assert!(refused.to_string().contains("from 1 to 8"), "{refused}");
        assert_eq!(lines(dir.path().join("starts")), 0);
    }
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
