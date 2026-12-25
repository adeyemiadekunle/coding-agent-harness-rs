//! What the model knows, and what the user learns, in sessions that go on for long.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink, HarnessEvent, TurnOutcome};
use kestrel::config::{HarnessConfig, ModelProfile};
use kestrel::llm::transport::{HttpTransport, LlmError};
use kestrel::llm::types::{ContentPart, Message, Role};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::session::Session;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// A model that answers with a function, which also gets the number of earlier requests.
struct Model<F>(F, Mutex<Vec<Value>>);

impl<F: Fn(usize, &Value) -> Value + Send + Sync> HttpTransport for Model<F> {
    fn send_stream(
        &self,
        _method: &str,
        _url: &str,
        _headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let body: Value = serde_json::from_slice(body.unwrap_or(b"null")).unwrap();
        let mut asked = self.1.lock().unwrap();
        let before = asked.len();
        asked.push(body.clone());
        drop(asked);
        on_chunk(self.0(before, &body).to_string().as_bytes())?;
        Ok((200, Vec::new()))
    }
}

impl<F> Model<F> {
    fn asked(&self, n: usize) -> String {
        self.1.lock().unwrap()[n].to_string()
    }
}

fn says(text: &str) -> Value {
    json!({
        "choices": [{ "message": { "content": text }, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 1000, "completion_tokens": 100 },
    })
}

fn calls(tool: &str, args: Value) -> Value {
    let function = json!({ "name": tool, "arguments": args.to_string() });
    let call = json!({ "id": "c1", "type": "function", "function": function });
    let message = json!({ "content": null, "tool_calls": [call] });
    json!({ "choices": [{ "message": message, "finish_reason": "tool_calls" }] })
}

fn agent<F>(dir: &Path, answer: F, max_steps: usize) -> (AgentHarness, Arc<Model<F>>)
where
    F: Fn(usize, &Value) -> Value + Send + Sync + 'static,
{
    let model = Arc::new(Model(answer, Mutex::default()));
    let options = ClientOptions {
        base_url: Some("http://mock.local".into()),
        api_key: Some("k".into()),
        transport: Some(model.clone()),
        ..Default::default()
    };
    let config = AgentConfig {
        stream: false,
        max_steps,
        ..Default::default()
    };
    let root = dir.canonicalize().unwrap();
    let agent = AgentHarness::new(
        Arc::new(LlmClient::from_spec("openai/some-model", options)),
        WorkspacePolicy::new(root, PermissionMode::WorkspaceWrite).unwrap(),
        config,
    );
    (agent, model)
}

fn ask(agent: &mut AgentHarness, prompt: &str) -> (String, Vec<HarnessEvent>) {
    let sink = CollectingEventSink::default();
    let said = agent.run_prompt(prompt, Vec::new(), &sink).unwrap();
    (said, sink.events.into_inner().unwrap())
}

#[test]
fn the_end_of_a_turn_says_how_it_went() {
    let dir = TempDir::new().unwrap();
    let (mut agent, _) = agent(
        dir.path(),
        |n, body| match body.to_string().contains("[harness] The step limit") {
            true => says("Half of it is done."),
            false => calls("glob_files", json!({ "pattern": format!("*.{n}") })),
        },
        2,
    );
    let (_, events) = ask(&mut agent, "Do it");
    assert_eq!(agent.outcome, TurnOutcome::StepLimit);
    let last: Value = serde_json::to_value(events.last().unwrap()).unwrap();
    let last = last.to_string();
    assert!(last.contains("\"outcome\":\"step_limit\""), "{last}");
    assert!(
        last.contains(&agent.session.id) && last.contains("cost_usd"),
        "{last}"
    );
}

#[cfg(unix)]
#[test]
fn a_subagent_without_steps_left_is_not_merged() {
    let dir = TempDir::new_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let git = |args: &[&str]| {
        let done = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(dir.path().join("a.txt"), "old\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "first"]);

    let (mut agent, _) = agent(
        dir.path(),
        |n, body| {
            let text = body.to_string();
            if text.contains("[harness] The step limit") {
                return says("I wrote half of it.");
            }
            if text.contains("Change it all") {
                let content = format!("half {n}\n");
                return calls("write_file", json!({ "path": "a.txt", "content": content }));
            }
            says("Seen.")
        },
        9,
    );
    let task = json!({ "prompt": "Change it all", "mode": "worker", "isolation": "worktree",
                       "auto_merge": true, "max_steps": 2 });
    let report = agent.execute_tool("subagent", task).content;
    assert!(report.contains("Not merged"), "{report}");
    assert!(report.contains("used all of its 2 steps"), "{report}");
    let kept = std::fs::read_to_string(dir.path().join("a.txt")).unwrap();
    assert_eq!(kept, "old\n");
    ask(&mut agent, "Go on");
}

#[test]
fn subagents_get_as_many_steps_as_the_user_allows() {
    let dir = TempDir::new().unwrap();
    // Counts how far a subagent comes that never ends by itself.
    let steps = |task: Value, preset: Option<usize>| {
        let (mut agent, _) = agent(
            dir.path(),
            |n, body| match body.to_string().contains("[harness] The step limit") {
                true => says("no more"),
                false => calls("glob_files", json!({ "pattern": format!("*.{n}") })),
            },
            30,
        );
        let preset = json!({ "name": "long", "max_steps": preset });
        agent.set_subagent_presets(vec![serde_json::from_value(preset).unwrap()]);
        let report = agent.execute_tool("subagent", task).content;
        let after = report.split("used all of its ").nth(1).unwrap_or(&report);
        after.split(' ').next().unwrap().parse::<usize>().unwrap()
    };
    assert_eq!(steps(json!({ "prompt": "p", "mode": "worker" }), None), 30);
    assert_eq!(steps(json!({ "prompt": "p" }), None), 20);
    assert_eq!(steps(json!({ "prompt": "p", "max_steps": 90 }), None), 30);
    assert_eq!(
        steps(json!({ "prompt": "p", "preset": "long" }), Some(35)),
        35
    );
}

#[test]
fn skills_are_listed_again_in_a_new_conversation() {
    let dir = TempDir::new().unwrap();
    let (mut agent, model) = agent(dir.path(), |_, _| says("Yes."), 5);
    let count = |n: usize| model.asked(n).matches("<available_skills>").count();
    ask(&mut agent, "First");
    ask(&mut agent, "Second");
    let whole = count(0);
    assert!(whole > 0 && count(1) == whole);
    agent.clear_conversation().unwrap();
    ask(&mut agent, "Third");
    assert!(model.asked(2).contains("Third") && count(2) == whole);
    let other = Session::new("openai/some-model", dir.path().into());
    agent.resume(other);
    ask(&mut agent, "Fourth");
    assert_eq!(count(3), whole);
}

#[test]
fn reasoning_of_another_provider_is_not_sent_on() {
    let dir = TempDir::new().unwrap();
    let (mut agent, _) = agent(dir.path(), |_, _| says("Yes."), 5);
    let with_reasoning = |model: &str| {
        let mut session = Session::new(model, dir.path().into());
        session.messages.push(Message::user("Hi"));
        session.messages.push(Message {
            role: Role::Assistant,
            parts: vec![
                ContentPart::Thinking {
                    text: "hm".into(),
                    signature: Some("s".into()),
                },
                ContentPart::text("Hello"),
            ],
        });
        session
    };
    agent.resume(with_reasoning("anthropic/claude-sonnet-5-6"));
    assert_eq!(agent.session.messages[1].parts.len(), 1);
    agent.resume(with_reasoning("openai/some-model"));
    assert_eq!(agent.session.messages[1].parts.len(), 2);
}

#[test]
fn the_model_hears_of_an_undo() {
    let dir = TempDir::new().unwrap();
    let (mut agent, model) = agent(
        dir.path(),
        |n, _| match n {
            0 => calls("write_file", json!({ "path": "new.txt", "content": "x" })),
            _ => says("Done."),
        },
        5,
    );
    ask(&mut agent, "Write new.txt");
    assert_eq!(agent.undo().unwrap().restored.len(), 1);
    ask(&mut agent, "Now add a test");
    ask(&mut agent, "And one more");
    let told = "The user undid your changes to these files: new.txt";
    assert!(model.asked(2).contains(told), "{}", model.asked(2));
    assert_eq!(model.asked(3).matches(told).count(), 1, "said once");
}

#[test]
fn a_new_profile_works_for_subagents_too() {
    let dir = TempDir::new().unwrap();
    let (mut agent, _) = agent(dir.path(), |_, _| says("Yes."), 5);
    agent.set_harness_config(HarnessConfig::default());
    let mut config = HarnessConfig::default();
    let profile = ModelProfile {
        provider: Some("mock".into()),
        model: Some("echo".into()),
        ..Default::default()
    };
    config.profiles.insert("quick".into(), profile);
    let task = json!({ "prompt": "Say it", "model": "quick" });
    assert!(agent.execute_tool("subagent", task.clone()).is_error);
    agent.set_profiles(&config);
    let done = agent.execute_tool("subagent", task);
    assert!(!done.is_error, "{}", done.content);
}

#[cfg(unix)]
#[test]
fn the_model_hears_when_a_background_task_ends() {
    let dir = TempDir::new_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (mut agent, model) = agent(
        dir.path(),
        |n, _| match n {
            0 => calls("task_start", json!({ "command": "exit 4" })),
            1 => calls("bash", json!({ "command": "sleep 1" })),
            2 => says("It failed."),
            3 => calls("task_start", json!({ "command": "sleep 1; echo built" })),
            _ => says("Later."),
        },
        9,
    );
    ask(&mut agent, "Build it");
    let told = model.asked(2);
    assert!(told.contains("ended with exit code 4: exit 4"), "{told}");

    ask(&mut agent, "Again");
    let id = agent.tasks.list().pop().unwrap().id;
    let args = json!({ "id": id, "wait_secs": 20 });
    let output = agent.execute_tool("task_output", args).content;
    assert!(
        output.contains("built") && output.contains("exit=Some(0)"),
        "{output}"
    );
    // It has just seen the end of this one.
    ask(&mut agent, "And now?");
    let last = model.1.lock().unwrap().last().unwrap().to_string();
    assert_eq!(last.matches("tasks that have ended").count(), 1, "{last}");
}

#[cfg(unix)]
#[test]
fn a_summary_costs_something_and_keeps_open_work() {
    let dir = TempDir::new_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (mut agent, _) = agent(dir.path(), |_, _| says("A summary."), 9);
    for n in 0..12 {
        let text = format!("message {n} {}", "word ".repeat(400));
        let messages = &mut agent.session.messages;
        messages.push(Message::user(&text));
        messages.push(Message::assistant_text(&text));
    }
    let step = |title: &str, status: &str| kestrel::session::PlanStep {
        title: title.into(),
        status: status.into(),
    };
    *agent.plan.lock().unwrap() = vec![step("write", "completed"), step("check", "pending")];
    let policy = agent.policy.clone();
    let task = agent.tasks.start(&policy, "sleep 60", None, None).unwrap();
    let before = agent.session.total_usage.input_tokens;
    agent.compact_now(100).unwrap();
    assert_eq!(agent.session.total_usage.input_tokens, before + 1000);
    assert!(agent.session.total_cost_usd > 0.0);
    let summary = agent.session.messages.iter().find(|m| m.role == Role::User);
    let summary = summary.unwrap().text_content();
    assert!(summary.contains("- [pending] check"), "{summary}");
    assert!(
        summary.contains(&format!("{}: sleep 60", task.id)),
        "{summary}"
    );
    agent.tasks.stop_all();
}

#[test]
fn openai_gets_its_reasoning_back() {
    let dir = TempDir::new().unwrap();
    let reasoning = json!({ "type": "reasoning", "id": "rs_1", "summary": [],
                            "encrypted_content": "secret thoughts" });
    let kept = reasoning.clone();
    let model = Arc::new(Model(
        move |n, _: &Value| {
            let next = match n {
                0 => json!({ "type": "function_call", "call_id": "c1", "name": "glob_files",
                             "arguments": "{\"pattern\":\"*.x\"}" }),
                _ => {
                    json!({ "type": "message", "content": [{ "type": "output_text", "text": "Done." }] })
                }
            };
            json!({ "output": [kept, next] })
        },
        Mutex::default(),
    ));
    let options = ClientOptions {
        api_key: Some("k".into()),
        base_url: Some("https://api.openai.com/v1".into()),
        transport: Some(model.clone()),
        ..Default::default()
    };
    let config = AgentConfig {
        stream: false,
        ..Default::default()
    };
    let mut agent = AgentHarness::new(
        Arc::new(LlmClient::from_spec("openai/gpt-6.2-sol", options.clone())),
        WorkspacePolicy::new(dir.path().canonicalize().unwrap(), PermissionMode::ReadOnly).unwrap(),
        config,
    );
    ask(&mut agent, "Look");
    let second: Value = serde_json::from_str(&model.asked(1)).unwrap();
    assert_eq!(second["store"], false);
    let input = second["input"].as_array().unwrap();
    let at = input.iter().position(|item| *item == reasoning).unwrap();
    assert_eq!(input[at + 1]["type"], "function_call");
    // Another model could not read it.
    agent.switch_model("openai/gpt-6.3-astra", options).unwrap();
    ask(&mut agent, "And now?");
    assert!(!model.asked(2).contains("secret thoughts"));
}

#[test]
fn the_cache_can_last_an_hour() {
    let reply = json!({ "content": [{ "type": "text", "text": "Hi" }], "stop_reason": "end_turn",
                        "usage": { "input_tokens": 0, "cache_creation_input_tokens": 1_000_000 } });
    let run = |long_cache: bool| {
        let reply = reply.clone();
        let model = Arc::new(Model(move |_, _: &Value| reply.clone(), Mutex::default()));
        let config = HarnessConfig {
            long_cache,
            ..Default::default()
        };
        let (spec, mut options) = config.resolve_model_and_options(
            "anthropic/claude-sonnet-5-6",
            None,
            Some("k".into()),
            None,
        );
        options.transport = Some(model.clone());
        let client = LlmClient::from_spec(&spec, options);
        let mut request = kestrel::llm::types::CompletionRequest::new(
            &client.spec.model,
            vec![Message::system("s"), Message::user("Hi")],
        );
        request.stream = false;
        let (reply, _) = client.complete(&request, None).unwrap();
        (model.asked(0), client.estimate_cost_usd(&reply.usage))
    };
    let (short, cost) = run(false);
    let (long, long_cost) = run(true);
    assert!(!short.contains("\"ttl\"") && long.matches("\"ttl\":\"1h\"").count() >= 2);
    assert!(
        (long_cost / cost - 2.0 / 1.25).abs() < 1e-9,
        "{cost} {long_cost}"
    );
}
