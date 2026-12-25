//! The agent loop: what the model is told, and when a turn may end.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink, HarnessEvent};
use kestrel::llm::capabilities::{ModelCapabilities, ModelSpec};
use kestrel::llm::normalize::PreparedRequest;
use kestrel::llm::transport::{classify_http_error, LlmError};
use kestrel::llm::types::{
    CompletionResponse, ContentPart, Message, Role, StopReason, StreamEvent, TokenUsage, ToolCall,
};
use kestrel::llm::{LlmClient, LlmProvider};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

#[derive(Clone)]
enum Reply {
    Say(&'static str),
    Call(&'static str, Value),
    /// Several calls in one reply.
    Calls(Vec<(&'static str, Value)>),
    /// Text and thinking that end at the output limit.
    Cut(&'static str),
    /// A tool call that the provider could not read, with its error.
    Garbled(u16, &'static str),
}
use Reply::{Call, Calls, Cut, Garbled, Say};

struct Scripted {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<(Vec<Message>, usize)>>,
}

impl LlmProvider for Scripted {
    fn complete(
        &self,
        prep: &PreparedRequest,
        _caps: &ModelCapabilities,
        _on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let mut requests = self.requests.lock().unwrap();
        requests.push((prep.request.messages.clone(), prep.request.tools.len()));
        let mut message = Message::assistant_text("");
        let mut cut = false;
        match self.replies.lock().unwrap().pop_front() {
            Some(Say(text)) => message = Message::assistant_text(text),
            Some(Call(name, arguments)) => {
                message.parts = vec![ContentPart::ToolCall(ToolCall {
                    id: format!("call_{}", requests.len()),
                    name: name.into(),
                    arguments,
                    thought_signature: None,
                })]
            }
            Some(Calls(calls)) => {
                message.parts = calls
                    .into_iter()
                    .enumerate()
                    .map(|(i, (name, arguments))| {
                        ContentPart::ToolCall(ToolCall {
                            id: format!("call_{}_{i}", requests.len()),
                            name: name.into(),
                            arguments,
                            thought_signature: None,
                        })
                    })
                    .collect()
            }
            Some(Cut(text)) => {
                cut = true;
                message.parts = vec![ContentPart::Thinking {
                    text: "hmm ".repeat(9),
                    signature: None,
                }];
                if !text.is_empty() {
                    message.parts.push(ContentPart::text(text));
                }
            }
            Some(Garbled(status, body)) => return Err(classify_http_error(status, &[], body)),
            None => panic!("the script has no reply left"),
        }
        Ok(CompletionResponse {
            stop_reason: if cut {
                StopReason::MaxTokens
            } else if message.has_tool_calls() {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            },
            message,
            model: "test".into(),
            raw_provider: "test".into(),
            usage: TokenUsage::default(),
        })
    }
}

fn harness(dir: &Path, replies: Vec<Reply>, config: AgentConfig) -> (Arc<Scripted>, AgentHarness) {
    let provider = Arc::new(Scripted {
        replies: Mutex::new(replies.into()),
        requests: Mutex::default(),
    });
    let spec = ModelSpec::parse("anthropic/claude-opus-5-6");
    let caps = ModelCapabilities::infer(&spec);
    let client = LlmClient::with_custom_provider(spec, caps, provider.clone());
    let policy = WorkspacePolicy::new(dir.into(), PermissionMode::WorkspaceWrite).unwrap();
    let config = AgentConfig {
        stream: false,
        ..config
    };
    (
        provider,
        AgentHarness::new(Arc::new(client), policy, config),
    )
}

fn all_text(message: &Message) -> String {
    let mut text = message.text_content();
    for part in &message.parts {
        if let ContentPart::ToolResult(res) = part {
            text.push_str(&res.content);
        }
    }
    text
}

impl Scripted {
    fn last_message(&self, request: usize) -> String {
        all_text(self.requests.lock().unwrap()[request].0.last().unwrap())
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

fn write(path: &str, content: &str) -> Reply {
    Call("write_file", json!({ "path": path, "content": content }))
}

fn python_available() -> bool {
    std::process::Command::new(if cfg!(windows) { "python" } else { "python3" })
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

#[test]
fn a_question_holds_the_first_edit_back_once() {
    let edit = || write("a.txt", "new");
    for (prompt, replies, edited) in [
        ("Why is a.txt old?", vec![edit(), Say("Because")], false),
        (
            "Can you update a.txt?",
            vec![edit(), edit(), Say("Done")],
            true,
        ),
        (
            "Update a.txt from x.com/?q=1",
            vec![edit(), Say("Done")],
            true,
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let requests = replies.len();
        let (provider, mut h) = harness(dir.path(), replies, AgentConfig::default());
        let sink = CollectingEventSink::default();
        h.run_prompt(prompt, Vec::new(), &sink).unwrap();
        assert_eq!(provider.count(), requests, "{prompt}");
        assert_eq!(dir.path().join("a.txt").exists(), edited, "{prompt}");
        let held = provider.last_message(1).contains("not run yet");
        assert_eq!(held, prompt.ends_with('?'), "{prompt}");
    }
}

#[test]
fn what_follows_a_held_edit_waits_too() {
    let dir = TempDir::new().unwrap();
    let both = Calls(vec![
        ("read_file", json!({ "path": "b.txt" })),
        ("write_file", json!({ "path": "a.txt", "content": "new" })),
        ("bash", json!({ "command": "echo committed > log.txt" })),
    ]);
    let replies = vec![both.clone(), both, Say("Done")];
    std::fs::write(dir.path().join("b.txt"), "b").unwrap();
    let (provider, mut h) = harness(dir.path(), replies, AgentConfig::default());
    let sink = CollectingEventSink::default();
    h.run_prompt("Can you add a.txt and commit it?", Vec::new(), &sink)
        .unwrap();
    let ran: Vec<String> = sink
        .events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            HarnessEvent::ToolCallRequested { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ran, ["read_file", "read_file", "write_file", "bash"]);
    assert!(provider.last_message(1).contains("not run yet"));
    assert!(dir.path().join("log.txt").exists());
}

#[test]
fn broken_edits_go_back_to_the_model() {
    if !python_available() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let (provider, mut h) = harness(
        dir.path(),
        vec![
            write("a.py", "def f(:\n    pass\n"),
            Say("All done"),
            write("a.py", "def f():\n    pass\n"),
            Say("Fixed"),
        ],
        AgentConfig::default(),
    );
    let sink = CollectingEventSink::default();
    assert_eq!(h.run_prompt("go", Vec::new(), &sink).unwrap(), "Fixed");
    let feedback = provider.last_message(2);
    assert!(feedback.contains("a.py:1:"), "{feedback}");
    assert!(!dir.path().join("__pycache__").exists());
    let checks: Vec<bool> = sink
        .events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            HarnessEvent::EditsChecked { passed, .. } => Some(*passed),
            _ => None,
        })
        .collect();
    assert_eq!(checks, [false, true]);
}

#[test]
fn a_problem_the_model_leaves_alone_is_reported_once() {
    if !python_available() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let (provider, mut h) = harness(
        dir.path(),
        vec![
            write("a.py", "def f(:\n"),
            Say("Done"),
            Say("It is meant to be broken"),
        ],
        AgentConfig::default(),
    );
    let reply = h.run_prompt("go", Vec::new(), &CollectingEventSink::default());
    assert_eq!(reply.unwrap(), "It is meant to be broken");
    assert_eq!(provider.count(), 3);
}

#[test]
fn the_configured_check_is_used_and_can_be_turned_off() {
    let config = |verify| AgentConfig {
        verify,
        verify_command: Some("test -f ok.txt".into()),
        ..Default::default()
    };
    let script = vec![
        write("notes.txt", "x"),
        Say("Done"),
        write("ok.txt", "x"),
        Say("Now done"),
    ];
    let dir = TempDir::new().unwrap();
    let (provider, mut h) = harness(dir.path(), script.clone(), config(true));
    let sink = CollectingEventSink::default();
    assert_eq!(h.run_prompt("go", Vec::new(), &sink).unwrap(), "Now done");
    assert!(provider.last_message(2).contains("test -f ok.txt"));

    let dir = TempDir::new().unwrap();
    let (_, mut h) = harness(dir.path(), script, config(false));
    assert_eq!(h.run_prompt("go", Vec::new(), &sink).unwrap(), "Done");
}

#[test]
fn the_model_is_warned_before_the_step_limit_and_reports_at_it() {
    let dir = TempDir::new().unwrap();
    let mut script: Vec<Reply> = (0..10).map(|i| write(&format!("{i}.txt"), "x")).collect();
    script.push(Say("Wrote ten files; nothing left."));
    let config = AgentConfig {
        max_steps: 10,
        ..Default::default()
    };
    let (provider, mut h) = harness(dir.path(), script, config);
    let reply = h
        .run_prompt("go", Vec::new(), &CollectingEventSink::default())
        .unwrap();
    assert!(reply.starts_with("Wrote ten files"), "{reply}");
    assert!(reply.contains("limit of 10 steps"), "{reply}");
    assert!(!provider.last_message(4).contains("steps left"));
    assert!(provider.last_message(5).contains("5 steps left"));
    assert!(!provider.last_message(6).contains("steps left"));
    // Providers reject a conversation with tool calls when the tools are missing.
    assert!(provider.requests.lock().unwrap()[10].1 > 0);
    assert_eq!(h.session.messages.last().unwrap().role, Role::Assistant);
}

#[test]
fn alternating_failures_are_noticed_but_retries_after_edits_are_not() {
    let read = |path: &str| Call("read_file", json!({ "path": path }));
    let dir = TempDir::new().unwrap();
    let script = vec![
        read("no1"),
        read("no2"),
        read("no1"),
        read("no2"),
        read("no1"),
        Say("Giving up"),
    ];
    let (provider, mut h) = harness(dir.path(), script, AgentConfig::default());
    let sink = CollectingEventSink::default();
    h.run_prompt("go", Vec::new(), &sink).unwrap();
    assert!(!provider.last_message(4).contains("harness hint"));
    assert!(provider.last_message(5).contains("failed 3 times"));

    let script = vec![
        read("no1"),
        write("a.txt", "1"),
        read("no1"),
        write("a.txt", "2"),
        read("no1"),
        Say("Giving up"),
    ];
    let (provider, mut h) = harness(dir.path(), script, AgentConfig::default());
    h.run_prompt("go", Vec::new(), &sink).unwrap();
    assert!(!provider.last_message(5).contains("harness hint"));
}

#[test]
fn the_system_prompt_stays_the_same_when_the_repository_changes() {
    let dir = TempDir::new().unwrap();
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status();
    assert!(git.unwrap().success());
    let script = vec![Say("1"), Say("2"), Say("3")];
    let (provider, mut h) = harness(dir.path(), script, AgentConfig::default());
    let sink = CollectingEventSink::default();
    h.run_prompt("one", Vec::new(), &sink).unwrap();
    h.run_prompt("two", Vec::new(), &sink).unwrap();
    std::fs::write(dir.path().join("new.txt"), "x").unwrap();
    h.run_prompt("three", Vec::new(), &sink).unwrap();

    assert!(provider.last_message(0).contains("Git status: clean"));
    assert_eq!(provider.last_message(1), "two");
    assert!(provider.last_message(2).contains("?? new.txt"));
    let requests = provider.requests.lock().unwrap();
    // Each request starts with everything that was in the one before it.
    for pair in requests.windows(2) {
        assert_eq!(pair[1].0[..pair[0].0.len()], pair[0].0[..]);
    }
}

#[test]
fn files_changed_by_someone_else_are_not_overwritten() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "one\ntwo\n").unwrap();
    let (_, h) = harness(dir.path(), Vec::new(), AgentConfig::default());
    let run = |name: &str, args: Value| h.execute_tool(name, args);
    let read = json!({ "path": "a.txt" });
    let rewrite = json!({ "path": "a.txt", "content": "mine\n" });

    assert!(!run("read_file", read.clone()).is_error);
    std::fs::write(&file, "one\nTWO\n").unwrap();
    let out = run("write_file", rewrite.clone());
    assert!(out.is_error && out.content.contains("changed after you last read it"));

    // An exact edit is safe, but the model still has not seen the other change.
    let edit = json!({ "path": "a.txt", "old_string": "one", "new_string": "1" });
    assert!(!run("edit_file", edit).is_error);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\nTWO\n");
    assert!(run("write_file", rewrite.clone()).is_error);

    assert!(!run("read_file", read).is_error);
    assert!(!run("write_file", rewrite.clone()).is_error);
    assert!(!run("write_file", rewrite).is_error);
}

#[test]
fn a_script_can_write_after_its_dry_run() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "old\n").unwrap();
    let (_, h) = harness(dir.path(), Vec::new(), AgentConfig::default());
    let code = r#"tools.read_file({ path: "a.txt" });
return tools.write_file({ path: "a.txt", content: "new\n" });"#;
    let out = h.execute_code(json!({ "code": code, "dry_run": true }));
    assert!(!out.is_error, "{}", out.content);
    assert!(h.checkpoints.unchecked_files().is_empty());
    let code = r#"return tools.write_file({ path: "a.txt", content: "new\n" });"#;
    let out = h.execute_code(json!({ "code": code }));
    assert!(!out.is_error, "{}", out.content);
    let text = std::fs::read_to_string(dir.path().join("a.txt")).unwrap();
    assert_eq!(text, "new\n");
}

#[test]
fn searches_skip_ignored_files_and_say_when_they_stop() {
    let dir = TempDir::new().unwrap();
    let put = |path: &str, text: &str| {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    put(".gitignore", "dist/\n*.log\n");
    put("src/a.js", "needle();\n");
    put("dist/a.js", "needle();\n");
    put("target/a.js", "needle();\n");
    put("x.log", "needle\n");
    let (_, h) = harness(dir.path(), Vec::new(), AgentConfig::default());
    let grep = |args: Value| h.execute_tool("grep_search", args).content;

    assert_eq!(
        grep(json!({ "pattern": "needle" })),
        "src/a.js:1: needle();"
    );
    let all = grep(json!({ "pattern": "needle", "include_ignored": true }));
    assert_eq!(all.lines().count(), 4, "{all}");
    // A folder named outright is searched even if it is ignored.
    for path in ["dist", "target"] {
        let out = grep(json!({ "pattern": "needle", "path": path }));
        assert!(out.starts_with(path), "{path}: {out}");
    }
    let files = h.execute_tool("glob_files", json!({ "pattern": "**/*.js" }));
    assert_eq!(files.content, "src/a.js");
    let list = h.execute_tool("list_dir", json!({})).content;
    assert!(!list.contains("dist") && !list.contains("x.log"), "{list}");

    put("src/many.js", &"needle();\n".repeat(300));
    assert!(grep(json!({ "pattern": "needle" })).contains("stopped at 200 lines"));
}

#[test]
fn a_worktree_is_searchable_when_its_parent_ignores_it() {
    let dir = TempDir::new().unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@local"])
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    git(&["init", "-q"]);
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/a.js"), "needle\n").unwrap();
    std::fs::write(dir.path().join(".gitignore"), ".kestrel/**\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "x"]);
    git(&["worktree", "add", "-q", ".kestrel/worktrees/w"]);
    let worktree = dir.path().join(".kestrel/worktrees/w");
    let (_, h) = harness(&worktree, Vec::new(), AgentConfig::default());
    for path in [".", "src"] {
        let args = json!({ "pattern": "needle", "path": path });
        let out = h.execute_tool("grep_search", args).content;
        assert_eq!(out, "src/a.js:1: needle", "{path}");
    }
}

#[test]
fn web_pages_are_read_through_redirects_and_never_carry_credentials() {
    use kestrel::llm::transport::DefaultHttpTransport;
    use kestrel::tools::{web_tools::WebFetchTool, Tool};
    use std::io::{BufRead, BufReader, Write};

    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in server.incoming() {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let reply = if line.contains("/old") {
                "HTTP/1.1 302 Found\r\nLocation: /new\r\nContent-Length: 0\r\n\r\n".to_string()
            } else {
                let body = "<html><body><h1>Docs</h1><script>x</script></body></html>";
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
            };
            stream.write_all(reply.as_bytes()).unwrap();
        }
    });

    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join(".env"), "MY_API_KEY=abcd1234efgh\n").unwrap();
    let (_, h) = harness(dir.path(), Vec::new(), AgentConfig::default());
    let ctx = h.make_tool_context();
    ctx.policy
        .web_hosts
        .write()
        .unwrap()
        .push("127.0.0.1".into());
    let fetch = |allow_private, url: String| {
        let transport = Arc::new(DefaultHttpTransport);
        WebFetchTool::new(transport, allow_private).execute(json!({ "url": url }), &ctx)
    };
    let page = fetch(true, format!("{base}/old"));
    assert_eq!(page.content, format!("{base}/new\n\nDocs"));
    let blocked = fetch(false, format!("{base}/new"));
    assert!(blocked.is_error && blocked.content.contains("private network"));
    let leak = fetch(true, format!("{base}/?k=abcd1234efgh"));
    assert!(leak.is_error && leak.content.contains("credential"));
}

#[test]
fn code_mode_runs_known_tools_that_are_called_directly() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    let run = |mode| {
        let replies = vec![
            Call("read_file", json!({ "path": "a.txt" })),
            write("b.txt", "x"),
            Call("no_such_tool", json!({})),
            Say("done"),
        ];
        let (provider, _) = harness(dir.path(), replies, AgentConfig::default());
        let spec = ModelSpec::parse("anthropic/claude-opus-5-6");
        let caps = ModelCapabilities::infer(&spec);
        let client = LlmClient::with_custom_provider(spec, caps, provider.clone());
        let config = AgentConfig {
            stream: false,
            verify: false,
            ..Default::default()
        };
        let policy = WorkspacePolicy::new(dir.path().into(), mode).unwrap();
        let mut h = AgentHarness::new(Arc::new(client), policy, config);
        h.run_prompt("go", Vec::new(), &CollectingEventSink::default())
            .unwrap();
        [1, 2, 3].map(|n| provider.last_message(n))
    };
    let [read, written, unknown] = run(PermissionMode::WorkspaceWrite);
    assert_eq!(read, "   1 | hello\n");
    assert!(written.starts_with("Wrote b.txt"), "{written}");
    assert!(unknown.contains("unknown tool"), "{unknown}");
    std::fs::remove_file(dir.path().join("b.txt")).unwrap();

    let [read, written, _] = run(PermissionMode::ReadOnly);
    assert_eq!(read, "   1 | hello\n");
    assert!(written.contains("read-only"), "{written}");
    assert!(!dir.path().join("b.txt").exists());
}

#[test]
fn a_reply_cut_off_by_the_output_limit_is_continued() {
    let dir = TempDir::new().unwrap();
    let go = |replies: Vec<Reply>| {
        let (provider, mut h) = harness(dir.path(), replies, AgentConfig::default());
        let sink = CollectingEventSink::default();
        let reply = h.run_prompt("go", Vec::new(), &sink).unwrap();
        (provider, h, reply)
    };

    // Cut off while thinking: the work goes on, without the thoughts that led nowhere.
    let (provider, h, reply) = go(vec![Cut(""), write("a.txt", "x"), Say("done")]);
    assert_eq!(reply, "done");
    assert!(dir.path().join("a.txt").exists());
    assert!(provider.last_message(1).contains("cut off"));
    assert!(!format!("{:?}", h.session.messages).contains("hmm hmm"));

    // Cut off in the middle of the answer: the caller gets all of it.
    let (provider, _, reply) = go(vec![Cut("first half, "), Say("second half")]);
    assert_eq!(reply, "first half, second half");
    assert!(provider.last_message(1).contains("cut off"));

    // Text before a tool call is not part of the answer.
    let (_, _, reply) = go(vec![Cut("let me "), write("b.txt", "x"), Say("done")]);
    assert_eq!(reply, "done");

    // A model that never gets anywhere is stopped.
    let (provider, _, reply) = go(vec![Cut("a"), Cut("b"), Cut("c"), Cut("d")]);
    assert_eq!(provider.count(), 4);
    assert!(
        reply.starts_with("abcd") && reply.contains("cut off"),
        "{reply}"
    );
}

#[test]
fn a_tool_call_the_provider_cannot_read_is_tried_again() {
    let dir = TempDir::new().unwrap();
    // As sent by Ollama for three kinds of models, and by Groq.
    for (status, error) in [
        (400, "XML syntax error on line 5: unexpected EOF"),
        (
            500,
            "error parsing tool call: raw='{\"a' err=unexpected end of JSON input",
        ),
        (
            400,
            "invalid arguments in call to tool \"write_file\": invalid character 'p' looking for beginning of object key string",
        ),
        (400, "Failed to call a function. Please adjust your prompt."),
    ] {
        let replies = vec![Garbled(status, error), write("a.txt", "x"), Say("done")];
        let (provider, mut h) = harness(dir.path(), replies, AgentConfig::default());
        let reply = h.run_prompt("go", Vec::new(), &CollectingEventSink::default());
        assert_eq!(reply.unwrap(), "done", "{error}");
        let told = provider.last_message(1);
        assert!(
            told.contains("could not be read") && told.contains(error),
            "{told}"
        );
    }

    let bad = Garbled(400, "XML syntax error on line 5: unexpected EOF");
    let (provider, mut h) = harness(dir.path(), vec![bad; 4], AgentConfig::default());
    let reply = h.run_prompt("go", Vec::new(), &CollectingEventSink::default());
    assert!(format!("{:#}", reply.unwrap_err()).contains("XML syntax error"));
    assert_eq!(provider.count(), 4);

    // Other bad requests would fail again.
    let bad = Garbled(400, "invalid model name");
    let (provider, mut h) = harness(dir.path(), vec![bad], AgentConfig::default());
    assert!(h
        .run_prompt("go", Vec::new(), &CollectingEventSink::default())
        .is_err());
    assert_eq!(provider.count(), 1);
}

fn tool_names(h: &AgentHarness) -> Vec<String> {
    h.tools.definitions().into_iter().map(|d| d.name).collect()
}

#[test]
fn a_call_that_keeps_giving_the_same_result_is_pointed_out() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
    let look = || Call("read_file", json!({ "path": "a.txt" }));
    let script = || {
        Call(
            "code_execute",
            json!({ "code": "tools.write_file({path: 'a.txt', content: 'two\\n'}); console.log('Written');" }),
        )
    };
    let (provider, mut h) = harness(
        dir.path(),
        vec![
            look(),
            look(),
            script(),
            look(),
            look(),
            look(),
            script(),
            script(),
            script(),
            Say("Done"),
        ],
        AgentConfig::default(),
    );
    h.run_prompt("go", Vec::new(), &CollectingEventSink::default())
        .unwrap();
    let hinted: Vec<bool> = (1..provider.count())
        .map(|i| provider.last_message(i).contains("same result 3 times"))
        .collect();
    // The edit in between starts the count again; scripts that write the same text do not.
    assert_eq!(
        hinted,
        [false, false, false, false, false, true, false, false, true]
    );
    assert!(
        provider.last_message(3).contains("+ two"),
        "{}",
        provider.last_message(3)
    );
    let idle = provider.last_message(7);
    assert!(idle.contains("1 write(s) changed nothing"), "{idle}");
}

#[test]
fn broken_python_is_reported_right_after_the_edit() {
    if !python_available() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let (provider, mut h) = harness(
        dir.path(),
        vec![
            write("a.py", "print(1))\n"),
            write("a.py", "print(1)\n"),
            Say("Done"),
        ],
        AgentConfig::default(),
    );
    h.run_prompt("go", Vec::new(), &CollectingEventSink::default())
        .unwrap();
    let broken = provider.last_message(1);
    assert!(
        broken.contains("does not parse") && broken.contains("a.py:1:"),
        "{broken}"
    );
    assert!(!provider.last_message(2).contains("does not parse"));
}

#[test]
fn script_mistakes_come_with_advice() {
    let dir = TempDir::new().unwrap();
    let run = |code: &str| {
        let (_, h) = harness(dir.path(), Vec::new(), AgentConfig::default());
        h.execute_code(json!({ "code": code })).content
    };
    let bare = run("write_file({path: 'a', content: 'b'})");
    assert!(bare.contains("tools.write_file({ ... })"), "{bare}");
    let long = run("const text = 'one");
    assert!(long.contains("call the write_file tool directly"), "{long}");
}

/// What Qwen did 48 times in a row: the pattern matches nothing, but the script says "Updated".
#[cfg(unix)]
const IDLE_SCRIPT: &str = r#"cat > fix.sh.tmp <<'EOF'
sed "s/'' + name + ''/?/" store.py > store.tmp && cat store.tmp > store.py && rm store.tmp
echo "Updated store.py"
EOF
sh fix.sh.tmp; rm fix.sh.tmp"#;

#[cfg(unix)]
fn shell(command: &str) -> Reply {
    Call("bash", json!({ "command": command }))
}

#[cfg(unix)]
fn run_replies(dir: &Path, mut replies: Vec<Reply>) -> Vec<String> {
    replies.push(Say("Done"));
    let config = AgentConfig {
        verify: false,
        ..Default::default()
    };
    let (provider, mut h) = harness(dir, replies, config);
    h.run_prompt("go", Vec::new(), &CollectingEventSink::default())
        .unwrap();
    (1..provider.count())
        .map(|i| provider.last_message(i))
        .collect()
}

#[cfg(unix)]
#[test]
fn a_script_that_only_claims_to_edit_is_caught_and_then_refused() {
    let dir = TempDir::new().unwrap();
    let store = "rows = db.query(\"SELECT * FROM t WHERE name = '\" + name + \"'\")\n";
    std::fs::write(dir.path().join("store.py"), store).unwrap();
    let mut replies = vec![shell(IDLE_SCRIPT); 7];
    replies.push(shell(
        "sed -i.bak s/rows/lines/ store.py && rm store.py.bak",
    ));
    replies.push(shell(IDLE_SCRIPT));
    let seen = run_replies(dir.path(), replies);
    assert!(
        seen[0].contains("Updated store.py") && seen[0].contains("[no project file changed"),
        "{}",
        seen[0]
    );
    let with = |text: &str| -> Vec<usize> {
        (0..seen.len())
            .filter(|i| seen[*i].contains(text))
            .collect()
    };
    assert_eq!(with("harness hint"), [2, 3]);
    assert_eq!(with("harness: not run"), [4, 5, 6]);
    assert!(seen[4].contains("edit_file"), "{}", seen[4]);
    // A real change, even one made by a shell command, starts the count again.
    assert!(
        seen[7].contains("[1 project file(s) changed while this ran: store.py]"),
        "{}",
        seen[7]
    );
    assert!(seen[8].contains("Updated store.py"), "{}", seen[8]);
}

#[cfg(unix)]
#[test]
fn repeats_that_may_end_differently_are_not_refused() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
    let not_refused = |replies: Vec<Reply>| {
        let seen = run_replies(dir.path(), replies);
        assert!(!seen.iter().any(|s| s.contains("not run")), "{seen:#?}");
    };
    // Waiting for something.
    not_refused(vec![shell("sleep 0; echo not ready"); 7]);
    // Another command ran since, which may have changed something outside the project.
    let mut replies = Vec::new();
    for i in 0..6 {
        replies.push(shell("cat a.txt"));
        replies.push(shell(&format!("echo step {i}")));
    }
    not_refused(replies);
    // A background task is running.
    let mut replies = vec![Call("task_start", json!({ "command": "sleep 5" }))];
    replies.extend(vec![shell("cat a.txt"); 6]);
    not_refused(replies);
}

#[test]
fn an_edit_by_someone_else_lets_a_call_run_again() {
    struct EditBeforeSixth(std::path::PathBuf);
    impl kestrel::agent::EventSink for EditBeforeSixth {
        fn on_event(&self, event: &HarnessEvent) {
            if let HarnessEvent::StepStarted { step: 6, .. } = event {
                std::fs::write(&self.0, "one two\n").unwrap();
            }
        }
    }
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "one\n").unwrap();
    let look = Call("read_file", json!({ "path": "a.txt" }));
    let mut replies = vec![look; 6];
    replies.push(Say("Done"));
    let (provider, mut h) = harness(dir.path(), replies, AgentConfig::default());
    h.run_prompt("go", Vec::new(), &EditBeforeSixth(file))
        .unwrap();
    assert!(provider.last_message(5).contains("not run"));
    assert!(provider.last_message(6).contains("one two"));
}

#[cfg(unix)]
#[test]
fn broken_python_written_by_a_shell_command_is_reported() {
    if !python_available() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let replies = vec![shell("echo 'print(1))' > a.py"), Say("a"), Say("b")];
    let (provider, mut h) = harness(dir.path(), replies, AgentConfig::default());
    h.run_prompt("go", Vec::new(), &CollectingEventSink::default())
        .unwrap();
    let broken = provider.last_message(1);
    assert!(
        broken.contains("a.py (new)") && broken.contains("does not parse"),
        "{broken}"
    );
}

const FIRST_TOOLS: [&str; 8] = [
    "bash",
    "code_execute",
    "edit_file",
    "glob_files",
    "grep_search",
    "read_file",
    "tool_search",
    "write_file",
];

#[test]
fn every_model_starts_with_the_same_few_tools() {
    use kestrel::llm::ClientOptions;
    let dir = TempDir::new().unwrap();
    for spec in ["ollama/qwen3.5:9b", "nvidia/some-model"] {
        let policy =
            WorkspacePolicy::new(dir.path().into(), PermissionMode::WorkspaceWrite).unwrap();
        let client = LlmClient::from_spec(spec, ClientOptions::default());
        let mut h = AgentHarness::new(Arc::new(client), policy, AgentConfig::default());
        assert_eq!(tool_names(&h), FIRST_TOOLS, "{spec}");
        h.set_permission_mode(PermissionMode::ReadOnly);
        assert_eq!(
            tool_names(&h),
            [
                "code_execute",
                "glob_files",
                "grep_search",
                "read_file",
                "tool_search"
            ]
        );
    }
}

#[test]
fn other_tools_are_loaded_by_name_or_on_first_use() {
    let dir = TempDir::new().unwrap();
    let (provider, mut h) = harness(
        dir.path(),
        vec![
            Call("tool_search", json!({ "query": "subagent, `task_start`" })),
            Call("list_dir", json!({ "path": "." })),
            Call("tool_search", json!({ "query": "zzzz" })),
            Say("Done"),
        ],
        AgentConfig::default(),
    );
    h.run_prompt("go", Vec::new(), &CollectingEventSink::default())
        .unwrap();
    let system = all_text(&provider.requests.lock().unwrap()[0].0[0]);
    assert!(system.contains("subagents_parallel") && system.contains("worktree_create"));
    assert!(
        !system.contains("skill_"),
        "the list of skills explains this"
    );
    assert!(provider.last_message(1).contains("These tools are loaded"));
    assert!(!provider.last_message(3).contains("These tools are loaded"));
    let mut expected = FIRST_TOOLS.to_vec();
    expected.extend([
        "subagent",
        "task_start",
        "list_dir",
        "skill_load",
        "memory_save",
    ]);
    expected.sort_unstable();
    assert_eq!(tool_names(&h), expected);
    // They stay loaded where they are allowed.
    h.set_permission_mode(PermissionMode::ReadOnly);
    let names = tool_names(&h);
    assert!(names.contains(&"list_dir".into()) && !names.contains(&"task_start".into()));
}

#[test]
fn skills_can_be_used_right_away() {
    let dir = TempDir::new().unwrap();
    let skill = dir.path().join(".claude/skills/release");
    std::fs::create_dir_all(skill.join("scripts")).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: release\ndescription: How we release\nallowed-tools: [\"Bash(git tag:*)\", TodoWrite]\n---\nRun the script.\n",
    )
    .unwrap();
    std::fs::write(skill.join("scripts/tag.sh"), "echo tagged\n").unwrap();
    let (provider, mut h) = harness(
        dir.path(),
        vec![
            Call("skill_load", json!({ "name": "release" })),
            Call(
                "skill_load",
                json!({ "name": "release", "path": "scripts/tag.sh" }),
            ),
            Say("Done"),
        ],
        AgentConfig::default(),
    );
    h.run_prompt("go", Vec::new(), &CollectingEventSink::default())
        .unwrap();
    let first = provider.last_message(0);
    assert!(first.contains("- release: How we release"), "{first}");
    let loaded = provider.last_message(1);
    for part in [
        "Folder: ",
        "scripts/tag.sh",
        "Tools it uses: bash, task_plan",
        "Read is read_file",
        "Run the script.",
    ] {
        assert!(loaded.contains(part), "{part}: {loaded}");
    }
    assert!(provider.last_message(2).contains("echo tagged"));
    let names = tool_names(&h);
    assert!(names.contains(&"skill_load".into()) && names.contains(&"task_plan".into()));
}

#[test]
fn failing_commands_in_a_row_get_a_hint() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
    let fail = |n: usize| Call("bash", json!({ "command": format!("exit {n}") }));
    let (provider, mut h) = harness(
        dir.path(),
        vec![
            fail(1),
            fail(2),
            Call("read_file", json!({ "path": "a.txt" })),
            fail(3),
            fail(4),
            fail(5),
            Say("Done"),
        ],
        AgentConfig::default(),
    );
    h.run_prompt("go", Vec::new(), &CollectingEventSink::default())
        .unwrap();
    let hinted: Vec<bool> = (1..provider.count())
        .map(|i| provider.last_message(i).contains("in a row have failed"))
        .collect();
    assert_eq!(hinted, [false, false, false, false, false, true]);
}

#[test]
fn an_edit_that_is_already_done_says_so() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "limit = 20\n").unwrap();
    let edit = |new: &str| {
        Call(
            "edit_file",
            json!({ "path": "a.txt", "old_string": "limit = 10", "new_string": new }),
        )
    };
    let (provider, mut h) = harness(
        dir.path(),
        vec![edit("limit = 20"), edit("limit = 30"), Say("Done")],
        AgentConfig::default(),
    );
    h.run_prompt("go", Vec::new(), &CollectingEventSink::default())
        .unwrap();
    assert!(provider.last_message(1).contains("already contains"));
    assert!(!provider.last_message(2).contains("already contains"));
}

#[test]
fn old_settings_for_the_execution_mode_still_load() {
    let dir = TempDir::new().unwrap();
    for mode in ["code", "classic", "hybrid"] {
        let file = dir.path().join("kestrel.toml");
        std::fs::write(
            &file,
            format!("default_execution_mode = \"{mode}\"\nmax_steps = 7\n"),
        )
        .unwrap();
        let config = kestrel::config::HarnessConfig::load(Some(&file), dir.path()).unwrap();
        assert_eq!(config.max_steps, 7);
    }
    use clap::Parser;
    kestrel::cli::Cli::try_parse_from(["kestrel", "--execution-mode", "classic", "run", "hi"])
        .unwrap();
}
