//! What Kestrel remembers of what the user says, and that the user sees it.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink, HarnessEvent};
use kestrel::llm::transport::{HttpTransport, LlmError};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::memory::{MemoryScope, MemoryStore};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// Gives one answer after the other, and keeps what it was asked.
#[derive(Default)]
struct Script {
    answers: Mutex<Vec<Value>>,
    asked: Mutex<Vec<Value>>,
}

impl HttpTransport for Script {
    fn send_stream(
        &self,
        _method: &str,
        _url: &str,
        _headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let body = serde_json::from_slice(body.unwrap_or_default()).unwrap_or_default();
        self.asked.lock().unwrap().push(body);
        let mut answers = self.answers.lock().unwrap();
        let message = match answers.is_empty() {
            true => json!({ "content": "Done." }),
            false => answers.remove(0),
        };
        let answer = json!({ "choices": [{ "message": message }] });
        on_chunk(answer.to_string().as_bytes())?;
        Ok((200, Vec::new()))
    }
}

/// An answer that calls tools.
fn calls(calls: &[(&str, Value)]) -> Value {
    let calls = calls.iter().enumerate().map(|(i, (name, args))| {
        json!({ "id": format!("c{i}"), "type": "function",
                "function": { "name": name, "arguments": args.to_string() } })
    });
    json!({ "content": null, "tool_calls": calls.collect::<Vec<_>>() })
}

struct Setup {
    dir: TempDir,
    script: Arc<Script>,
    harness: AgentHarness,
}

fn setup(mode: PermissionMode) -> Setup {
    let dir = TempDir::new().unwrap();
    let script = Arc::new(Script::default());
    let options = ClientOptions {
        base_url: Some("http://mock.local/v1".into()),
        api_key: Some("k".into()),
        transport: Some(script.clone()),
        ..Default::default()
    };
    let client = Arc::new(LlmClient::from_spec("compatible/test-coder", options));
    let project = dir.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let policy = WorkspacePolicy::new(project.clone(), mode).unwrap();
    let config = AgentConfig {
        stream: false,
        ..Default::default()
    };
    let mut harness = AgentHarness::new(client, policy, config);
    harness.memory = Arc::new(MemoryStore::with_paths(
        project.join(".kestrel/memory.json"),
        Some(dir.path().join("global.json")),
    ));
    Setup {
        dir,
        script,
        harness,
    }
}

impl Setup {
    /// Runs a turn, and returns what the user was told besides the reply.
    fn turn(&mut self, prompt: &str, answers: Vec<Value>) -> Vec<String> {
        *self.script.answers.lock().unwrap() = answers;
        let sink = CollectingEventSink::default();
        self.harness.run_prompt(prompt, Vec::new(), &sink).unwrap();
        let events = sink.events.lock().unwrap();
        let notes = events.iter().filter_map(|event| match event {
            HarnessEvent::Notice { text, .. } => Some(text.clone()),
            _ => None,
        });
        notes.collect()
    }

    /// The last message of the user in the last request, with what Kestrel added.
    fn last_user_message(&self) -> String {
        let asked = self.script.asked.lock().unwrap();
        let messages = asked.last().unwrap()["messages"].as_array().unwrap();
        let theirs = messages.iter().rev().find(|m| m["role"] == "user");
        theirs.unwrap()["content"].to_string()
    }

    fn system_prompt(&self) -> String {
        let asked = self.script.asked.lock().unwrap();
        asked.last().unwrap()["messages"][0]["content"].to_string()
    }

    fn saved(&self) -> Vec<String> {
        let all = self.harness.memory.list(None);
        all.into_iter().map(|entry| entry.content).collect()
    }
}

#[test]
fn the_user_sees_what_is_remembered() {
    let mut s = setup(PermissionMode::WorkspaceWrite);
    let save = |content: &str| {
        let args = json!({ "content": content, "key": "packages", "scope": "global" });
        calls(&[("memory_save", args)])
    };
    let told = s.turn("no, never use npm", vec![save("Use pnpm,\nnot npm")]);
    assert_eq!(told, ["Remembered for all projects: Use pnpm, not npm"]);
    let told = s.turn("bun from now on", vec![save("Use bun")]);
    assert_eq!(
        told,
        ["Remembered for all projects: Use bun (instead of: Use pnpm, not npm)"]
    );
    // Nothing new.
    assert!(s.turn("as I said", vec![save("Use bun")]).is_empty());
    // A script can do it too.
    let script = json!({ "code": "tools.memory_delete({ id_or_key: 'Packages' }); \
         return tools.memory_save({ content: 'Tests need Docker \\u001b[2J' });" });
    let told = s.turn("forget that", vec![calls(&[("code_execute", script)])]);
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[0], "No longer remembered for all projects: Use bun");
    assert!(told[1].starts_with("Remembered for this project: Tests need Docker"));
    assert!(!told[1].contains('\u{1b}'));
}

#[test]
fn passwords_and_keys_are_not_remembered() {
    let mut s = setup(PermissionMode::WorkspaceWrite);
    let root = s.dir.path().join("project");
    std::fs::write(root.join(".env"), "DB_PASSWORD=correct-horse-7-battery\n").unwrap();
    for secret in [
        "Log in with correct-horse-7-battery",
        "The key is sk-abcdefghij0123456789",
        "Set `GH=ghp_abcdefghij0123456789`",
        "DB_PASSWORD=hunter2",
        "Use [hidden by kestrel] to log in",
    ] {
        let save = calls(&[("memory_save", json!({ "content": secret }))]);
        assert!(s.turn("remember it", vec![save]).is_empty(), "{secret}");
    }
    assert!(s.saved().is_empty(), "{:?}", s.saved());
    let fine = "Never commit API keys; the token is read from DB_PASSWORD in .env";
    s.turn(
        "remember it",
        vec![calls(&[("memory_save", json!({ "content": fine }))])],
    );
    assert_eq!(s.saved(), [fine]);
}

#[test]
fn preferences_reach_the_model_whatever_the_user_asks() {
    let mut s = setup(PermissionMode::WorkspaceWrite);
    let memory = s.harness.memory.clone();
    let save = |text: &str, key: &str, scope| {
        memory
            .save(text, Some(key.into()), Vec::new(), scope, 3)
            .unwrap();
    };
    save("Answer in German", "language", MemoryScope::Global);
    save("Deploys run on Fridays", "deploys", MemoryScope::Workspace);

    s.turn("install packages", Vec::new());
    let sent = s.last_user_message();
    assert!(sent.contains("- [language] Answer in German"), "{sent}");
    // A fact of the project comes too, although it shares no word with the request.
    assert!(sent.contains("Deploys run on Fridays"), "{sent}");

    // It has the preferences already, and does not get them again.
    s.turn("which language for the deploys?", Vec::new());
    let sent = s.last_user_message();
    assert!(!sent.contains("Answer in German"), "{sent}");

    save("Answer in English", "language", MemoryScope::Global);
    s.turn("go on", Vec::new());
    assert!(s.last_user_message().contains("Answer in English"));

    memory.delete("language", None).unwrap();
    s.turn("go on", Vec::new());
    assert!(s.last_user_message().contains("There are none any more."));
    s.turn("go on", Vec::new());
    assert!(!s.last_user_message().contains("user_preferences"));
}

#[test]
fn preferences_have_a_limit_and_the_rest_can_be_found() {
    let mut s = setup(PermissionMode::WorkspaceWrite);
    let memory = s.harness.memory.clone();
    let long = format!("Zebra rules: {}", "word ".repeat(1000));
    memory
        .save(long, None, Vec::new(), MemoryScope::Global, 5)
        .unwrap();
    memory
        .save("Be brief", None, Vec::new(), MemoryScope::Global, 1)
        .unwrap();
    s.turn("what are the zebra rules?", Vec::new());
    let sent = s.last_user_message();
    let start = sent.find("<user_preferences>").unwrap();
    let end = sent.find("</user_preferences>").unwrap();
    let block = &sent[start..end];
    assert!(block.contains("Be brief") && !block.contains("Zebra"));
    assert!(sent[end..].contains("Zebra rules"));
}

#[test]
fn a_message_that_sounds_like_a_rule_comes_with_a_reminder() {
    let mut s = setup(PermissionMode::WorkspaceWrite);
    let mut is_reminded = |prompt: &str| {
        s.turn(prompt, Vec::new());
        s.last_user_message()
            .contains("save it with `memory_save` before")
    };
    for rule in [
        "Never put comments in my code!",
        "I don’t like long answers",
        "please, from now\non use tabs",
        "In this project we use pnpm.",
    ] {
        assert!(is_reminded(rule), "{rule}");
    }
    for task in ["rename add to plus", "why is nevermore.py so stopped?", ""] {
        assert!(!is_reminded(task), "{task}");
    }
    assert!(!is_reminded(&format!(
        "fix this: {}",
        "never mind ".repeat(300)
    )));
}

#[test]
fn only_an_agent_that_talks_to_the_user_is_told_to_learn() {
    let rule = "call `memory_save` before you go";
    let has = |text: String| text.replace("\\n", " ").contains(rule);
    let mut s = setup(PermissionMode::WorkspaceWrite);
    let task = json!({ "prompt": "look around", "mode": "worker" });
    s.turn("ask someone", vec![calls(&[("subagent", task)])]);
    let asked = s.script.asked.lock().unwrap().clone();
    let told: Vec<bool> = asked
        .iter()
        .map(|body| has(body["messages"][0]["content"].to_string()))
        .collect();
    assert_eq!(told, [true, false, true], "{}", asked[1]["messages"]);

    // It could not save anything here.
    let mut s = setup(PermissionMode::ReadOnly);
    s.turn("hello", Vec::new());
    assert!(!has(s.system_prompt()));
}
