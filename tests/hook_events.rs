//! Hooks for more than tools and prompts, and what users hear of background commands.
//! The hooks here are lines for a shell of Unix.
#![cfg(unix)]

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink as Quiet};
use kestrel::hooks::{HookConfig, HookEvent};
use kestrel::llm::capabilities::{ModelCapabilities, ModelSpec};
use kestrel::llm::normalize::PreparedRequest;
use kestrel::llm::transport::LlmError;
use kestrel::llm::types::*;
use kestrel::llm::{LlmClient, LlmProvider};
use kestrel::policy::{ApprovalHandler, AutoApprovalHandler, PermissionMode, WorkspacePolicy};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

type Reply = dyn Fn(&CompletionRequest) -> Message + Send + Sync;

struct Model(Box<Reply>);

impl LlmProvider for Model {
    fn complete(
        &self,
        prep: &PreparedRequest,
        _caps: &ModelCapabilities,
        _on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let message = (self.0)(&prep.request);
        Ok(CompletionResponse {
            stop_reason: match message.has_tool_calls() {
                true => StopReason::ToolUse,
                false => StopReason::EndTurn,
            },
            message,
            model: "test".into(),
            raw_provider: "test".into(),
            usage: TokenUsage::default(),
        })
    }
}

fn call(name: &str, arguments: Value) -> Message {
    let call = ToolCall {
        id: format!("c-{name}"),
        name: name.into(),
        arguments,
        thought_signature: None,
    };
    Message {
        role: Role::Assistant,
        parts: vec![ContentPart::ToolCall(call)],
    }
}

/// The result of the last tool, if the model has just got one.
fn last_result(request: &CompletionRequest) -> Option<String> {
    let parts = &request.messages.last()?.parts;
    parts.iter().find_map(|part| match part {
        ContentPart::ToolResult(result) => Some(result.content.clone()),
        _ => None,
    })
}

/// Calls the tool, and answers with what it gave.
fn calls(name: &'static str, arguments: Value) -> impl Fn(&CompletionRequest) -> Message {
    move |request| match last_result(request) {
        Some(result) => Message::assistant_text(&result),
        None => call(name, arguments.clone()),
    }
}

fn harness(
    dir: &Path,
    mode: PermissionMode,
    can_ask: bool,
    hooks: &[(HookEvent, Option<&str>, &str)],
    reply: impl Fn(&CompletionRequest) -> Message + Send + Sync + 'static,
) -> AgentHarness {
    let spec = ModelSpec::parse("anthropic/claude-opus-5-6");
    let caps = ModelCapabilities::infer(&spec);
    let client = LlmClient::with_custom_provider(spec, caps, Arc::new(Model(Box::new(reply))));
    let mut policy = WorkspacePolicy::new(dir.into(), mode).unwrap();
    policy.approval = Arc::new(AutoApprovalHandler { allow: can_ask });
    let config = AgentConfig {
        verify: false,
        ..Default::default()
    };
    let mut harness = AgentHarness::new(Arc::new(client), policy, config);
    let hooks = hooks.iter().map(|(event, matcher, command)| HookConfig {
        matcher: matcher.map(str::to_string),
        ..HookConfig::new(*event, *command)
    });
    harness.set_hooks(hooks.collect());
    harness
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap_or_default()
}

#[test]
fn a_hook_can_answer_for_the_user() {
    use PermissionMode::Interactive;
    let event = HookEvent::PermissionRequest;
    let says = |decision: &str| {
        format!("cat > asked.json; echo '{{\"decision\":\"{decision}\",\"reason\":\"no way\"}}'")
    };
    let (allow, deny) = (says("allow"), says("deny"));
    let run = |can_ask: bool, hooks: &[(HookEvent, Option<&str>, &str)]| {
        let dir = TempDir::new().unwrap();
        let tool = calls("bash", json!({ "command": "echo done > made" }));
        let mut harness = harness(dir.path(), Interactive, can_ask, hooks, tool);
        let said = harness.run_prompt("go", Vec::new(), &Quiet::default());
        let made = dir.path().join("made").exists();
        let asked = read(dir.path(), "asked.json");
        (made, said.unwrap(), asked)
    };
    let (made, said, asked) = run(false, &[(event, None, &allow)]);
    assert!(made, "{said}");
    let asked: Value = serde_json::from_str(&asked).unwrap();
    assert_eq!(asked["tool"], "bash");
    assert_eq!(asked["event"], "PermissionRequest");
    // Hooks compare with this, as the one in the README does.
    assert_eq!(asked["request"], "run command `echo done > made`");

    // A refusal counts before the user and before other hooks.
    let hooks = [(event, None, allow.as_str()), (event, None, &deny)];
    let (made, said, _) = run(true, &hooks);
    assert!(!made && said.contains("no way"), "{said}");
    let (made, said, _) = run(true, &[(event, None, "echo 'not here' >&2; exit 2")]);
    assert!(!made && said.contains("not here"), "{said}");

    // Without a decision, the user is asked, or nobody.
    for undecided in ["true", "echo '{}'", "echo nonsense", "exit 1"] {
        assert!(run(true, &[(event, None, undecided)]).0, "{undecided}");
        let (made, said, _) = run(false, &[(event, None, undecided)]);
        assert!(!made && said.contains("nobody can be asked"), "{said}");
    }
    // One for another tool does not count.
    assert!(!run(false, &[(event, Some("write_file"), &allow)]).0);
    assert!(run(false, &[(event, Some("bash|write_file"), &allow)]).0);
}

#[test]
fn a_hook_cannot_allow_what_is_forbidden() {
    let dir = TempDir::new().unwrap();
    let allow = "echo '{\"decision\":\"allow\"}'";
    let hooks = [(HookEvent::PermissionRequest, None, allow)];
    let command = json!({ "command": "echo x > made" });
    let config = json!({ "path": ".git/config", "content": "x" });
    for (mode, tool, args) in [
        (PermissionMode::ReadOnly, "bash", command),
        (PermissionMode::Interactive, "write_file", config),
    ] {
        let mut harness = harness(dir.path(), mode, true, &hooks, calls(tool, args));
        harness
            .run_prompt("go", Vec::new(), &Quiet::default())
            .unwrap();
        let parts = harness.session.messages.iter().flat_map(|m| &m.parts);
        let results: Vec<_> = parts
            .filter_map(|part| match part {
                ContentPart::ToolResult(result) => Some(result),
                _ => None,
            })
            .collect();
        assert!(!results.is_empty(), "{tool}");
        assert!(results.iter().all(|result| result.is_error), "{tool}");
    }
    assert!(!dir.path().join("made").exists() && !dir.path().join(".git").exists());
}

#[test]
fn sessions_begin_and_end_once() {
    let dir = TempDir::new().unwrap();
    let note = "cat >> events; echo >> events";
    let hooks = [
        (HookEvent::SessionStart, None, note),
        (HookEvent::SessionEnd, None, note),
    ];
    let mode = PermissionMode::WorkspaceWrite;
    let reply = |_: &CompletionRequest| Message::assistant_text("ok");
    let mut harness = harness(dir.path(), mode, false, &hooks, reply);
    // Nothing was said in it yet.
    harness.clear_conversation().unwrap();
    assert_eq!(read(dir.path(), "events"), "");
    let go = |harness: &mut AgentHarness| {
        harness
            .run_prompt("go", Vec::new(), &Quiet::default())
            .unwrap();
        harness.session.id.clone()
    };
    let first = go(&mut harness);
    go(&mut harness);
    harness.clear_conversation().unwrap();
    let second = go(&mut harness);
    drop(harness);
    let events: Vec<(String, String)> = read(dir.path(), "events")
        .lines()
        .map(|line| {
            let event: Value = serde_json::from_str(line).unwrap();
            let text = |name: &str| event[name].as_str().unwrap().to_string();
            (text("event"), text("session_id"))
        })
        .collect();
    let of = |event: &str, id: &String| (event.to_string(), id.clone());
    assert_eq!(
        events,
        [
            of("SessionStart", &first),
            of("SessionEnd", &first),
            of("SessionStart", &second),
            of("SessionEnd", &second),
        ]
    );
}

#[test]
fn hooks_hear_of_summaries_and_of_subagents() {
    let dir = TempDir::new().unwrap();
    let hooks = [
        (
            HookEvent::PreCompact,
            None,
            "cat > compact.json; echo '{\"additionalContext\":\"keep the ticket KES-7\"}'",
        ),
        (
            HookEvent::SubagentFinished,
            Some("explorer"),
            "cat > subagent.json; echo '{\"additionalContext\":\"seen by the hook\"}'",
        ),
    ];
    let asked = Arc::new(Mutex::new(String::new()));
    let seen = asked.clone();
    let reply = move |request: &CompletionRequest| {
        let all = format!("{:?}", request.messages);
        if all.contains("KES-7") {
            *seen.lock().unwrap() = all;
            return Message::assistant_text("a summary");
        }
        if all.contains("look for birds") && !all.contains("delegate this") {
            return Message::assistant_text("three birds");
        }
        match last_result(request) {
            Some(result) => Message::assistant_text(&result),
            None if !all.contains("three birds") => call(
                "subagent",
                json!({ "prompt": "look for birds", "role": "explorer" }),
            ),
            None => Message::assistant_text("words ".repeat(300)),
        }
    };
    let mode = PermissionMode::WorkspaceWrite;
    let mut harness = harness(dir.path(), mode, false, &hooks, reply);
    let said = harness
        .run_prompt("delegate this", Vec::new(), &Quiet::default())
        .unwrap();
    assert!(said.contains("three birds"), "{said}");
    assert!(said.contains("seen by the hook"), "{said}");
    let told: Value = serde_json::from_str(&read(dir.path(), "subagent.json")).unwrap();
    assert_eq!(told["prompt"], "look for birds");
    assert_eq!(told["result"], "three birds");
    assert_eq!(told["is_error"], false);

    for _ in 0..8 {
        harness
            .run_prompt("more", Vec::new(), &Quiet::default())
            .unwrap();
    }
    harness.compact(Some("the birds")).unwrap();
    let asked = asked.lock().unwrap();
    assert!(asked.contains("the birds"), "{asked}");
    let told: Value = serde_json::from_str(&read(dir.path(), "compact.json")).unwrap();
    assert_eq!(told["prompt"], "the birds");
}

#[test]
fn the_end_of_a_background_command_is_told_at_once() {
    let dir = TempDir::new().unwrap();
    // First written elsewhere, so that the test never reads half of it.
    let hook = "cat > part && mv part ended.json";
    let hooks = [(HookEvent::TaskFinished, None, hook)];
    let command = "sleep 0.5; echo out; exit 3";
    let tool = calls("task_start", json!({ "command": command }));
    let mode = PermissionMode::WorkspaceWrite;
    let mut harness = harness(dir.path(), mode, false, &hooks, tool);
    let (tell, told) = mpsc::channel();
    let tell = Mutex::new(tell);
    harness.tasks.on_end(move |task| {
        tell.lock().unwrap().send(task.clone()).unwrap();
    });
    harness
        .run_prompt("go", Vec::new(), &Quiet::default())
        .unwrap();
    // No turn runs now.
    let task = told.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(task.exit_code, Some(3));
    let news = task.news();
    assert!(news.ends_with("ended with exit code 3."), "{news}");
    // The hook came before.
    let event: Value = serde_json::from_str(&read(dir.path(), "ended.json")).unwrap();
    assert_eq!(event["args"]["command"], command);
    assert_eq!(event["exit_code"], 3);
    assert_eq!(event["is_error"], true);
    let log = std::fs::read_to_string(event["log"].as_str().unwrap()).unwrap();
    assert_eq!(log.trim(), "out");

    // The model still hears of it, and nobody is told of one that was stopped.
    harness
        .run_prompt("go", Vec::new(), &Quiet::default())
        .unwrap();
    let said = format!("{:?}", harness.session.messages);
    assert!(said.contains("ended with exit code 3"), "{said}");
    let policy = harness.policy.clone();
    let task = harness
        .tasks
        .start(&policy, "sleep 30", None, None)
        .unwrap();
    harness.tasks.stop(&task.id).unwrap();
    std::thread::sleep(Duration::from_millis(700));
    let more: Vec<_> = told.try_iter().filter(|t| t.id == task.id).collect();
    assert!(more.is_empty(), "{more:?}");
}

/// Handlers of others go on working as they are.
#[test]
fn decisions_in_person_are_usual_ones_by_default() {
    let yes = AutoApprovalHandler { allow: true };
    assert_eq!(yes.decide_in_person("x"), yes.decide("x"));
}
