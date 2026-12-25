//! Questions of the model to the user, and what a session may cost.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink, TurnOutcome};
use kestrel::config::parse_usd;
use kestrel::llm::transport::{HttpTransport, LlmError};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::policy::{ApprovalHandler, PermissionMode, Question, WorkspacePolicy};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// A model that answers with a function, which gets the number of earlier requests.
struct Model<F>(F, Mutex<Vec<String>>);

impl<F: Fn(usize, &str) -> Value + Send + Sync> HttpTransport for Model<F> {
    fn send_stream(
        &self,
        _method: &str,
        _url: &str,
        _headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let body = String::from_utf8(body.unwrap_or_default().to_vec()).unwrap();
        let mut asked = self.1.lock().unwrap();
        let before = asked.len();
        asked.push(body.clone());
        drop(asked);
        on_chunk(self.0(before, &body).to_string().as_bytes())?;
        Ok((200, Vec::new()))
    }
}

/// Each reply costs one dollar.
fn reply(message: Value) -> Value {
    json!({
        "choices": [{ "message": message, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 1000, "completion_tokens": 0 },
    })
}

fn says(text: &str) -> Value {
    reply(json!({ "content": text }))
}

fn calls(tool: &str, args: Value) -> Value {
    let function = json!({ "name": tool, "arguments": args.to_string() });
    let call = json!({ "id": "c1", "type": "function", "function": function });
    reply(json!({ "content": null, "tool_calls": [call] }))
}

fn agent<F>(dir: &Path, limit: Option<f64>, answer: F) -> (AgentHarness, Arc<Model<F>>)
where
    F: Fn(usize, &str) -> Value + Send + Sync + 'static,
{
    let model = Arc::new(Model(answer, Mutex::default()));
    let options = ClientOptions {
        base_url: Some("http://mock.local".into()),
        api_key: Some("k".into()),
        transport: Some(model.clone()),
        input_cost_per_m: Some(1000.0),
        output_cost_per_m: Some(1000.0),
        ..Default::default()
    };
    let config = AgentConfig {
        stream: false,
        max_cost_usd: limit,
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

fn ask(agent: &mut AgentHarness, prompt: &str) -> String {
    agent
        .run_prompt(prompt, Vec::new(), &CollectingEventSink::default())
        .unwrap()
}

fn look(n: usize) -> Value {
    calls("glob_files", json!({ "pattern": format!("*.{n}") }))
}

#[test]
fn a_session_stops_at_its_spending_limit() {
    let dir = TempDir::new().unwrap();
    let (mut agent, model) = agent(dir.path(), Some(10.0), |n, _| match n {
        0..12 => look(n),
        _ => says("Done."),
    });
    let said = ask(&mut agent, "Do it");
    assert_eq!(agent.outcome, TurnOutcome::SpendingLimit);
    assert!(
        said.contains("limit of $10.00") && said.contains("cost $10.00"),
        "{said}"
    );
    let asked = || model.1.lock().unwrap().len();
    assert_eq!(asked(), 10);
    // The model heard of it once, while there was enough left to finish something.
    let last = model.1.lock().unwrap()[9].clone();
    assert_eq!(
        last.matches("left of the user's limit").count(),
        1,
        "{last}"
    );

    agent.config.max_cost_usd = Some(0.004);
    let said = ask(&mut agent, "Go on");
    assert!(said.contains("limit of $0.0040"), "{said}");
    agent.config.max_cost_usd = Some(10.0);

    // It holds for the whole session, not for one turn.
    ask(&mut agent, "Go on");
    assert_eq!((asked(), agent.outcome), (10, TurnOutcome::SpendingLimit));
    agent.config.max_cost_usd = Some(20.0);
    assert_eq!(ask(&mut agent, "Go on"), "Done.");
    assert_eq!((asked(), agent.outcome), (13, TurnOutcome::Finished));
}

#[test]
fn no_report_is_paid_for_once_the_money_is_spent() {
    let dir = TempDir::new().unwrap();
    let (mut agent, model) = agent(dir.path(), Some(2.0), |n, _| look(n));
    agent.config.max_steps = 2;
    ask(&mut agent, "Do it");
    assert_eq!(agent.outcome, TurnOutcome::SpendingLimit);
    assert_eq!(model.1.lock().unwrap().len(), 2);
}

#[test]
fn subagents_share_the_spending_limit() {
    let dir = TempDir::new().unwrap();
    let (mut agent, model) = agent(dir.path(), Some(8.0), |n, body| {
        if body.contains("Look around") && !body.contains("Send them") {
            return look(n);
        }
        let task = |n: usize| json!({ "prompt": format!("Look around {n}"), "preset": "explore" });
        calls(
            "subagents_parallel",
            json!({ "tasks": [task(1), task(2), task(3)] }),
        )
    });
    ask(&mut agent, "Send them");
    assert_eq!(agent.outcome, TurnOutcome::SpendingLimit);
    // Requests that run at the same time can each go over it once.
    let asked = model.1.lock().unwrap().len();
    assert!((8..=10).contains(&asked), "{asked}");
    assert_eq!(agent.session.total_cost_usd.round() as usize, asked);
}

#[test]
fn amounts_are_dollars() {
    for (text, amount) in [("2", 2.0), ("$2.50", 2.5), (" 0.1 ", 0.1)] {
        assert_eq!(parse_usd(text), Ok(amount));
    }
    for text in ["", "0", "-1", "nan", "inf", "two"] {
        assert!(parse_usd(text).is_err(), "{text}");
    }
}

/// A user with this answer, who keeps the question.
struct User(Option<&'static str>, Mutex<Vec<Question>>);

impl ApprovalHandler for User {
    fn confirm(&self, _: &str) -> bool {
        true
    }

    fn can_answer(&self) -> bool {
        true
    }

    fn ask(&self, question: &Question) -> Option<String> {
        self.1.lock().unwrap().push(question.clone());
        self.0.map(Into::into)
    }
}

fn question() -> Value {
    let options = ["Keep it", "Delete\nit", "Keep it"];
    calls(
        "ask_user",
        json!({ "question": "What about old.rs?\u{1b}[2J", "options": options }),
    )
}

#[test]
fn the_model_can_ask_the_user() {
    let dir = TempDir::new().unwrap();
    for (answer, told) in [
        (Some("Delete it"), "The user answered: Delete it"),
        (None, "The user gave no answer"),
    ] {
        let (mut agent, model) = agent(dir.path(), None, |n, _| match n {
            0 => question(),
            _ => says("Done."),
        });
        let user = Arc::new(User(answer, Mutex::default()));
        agent.policy.approval = user.clone();
        assert_eq!(ask(&mut agent, "Clean up"), "Done.");
        let asked = user.1.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].options, ["Keep it", "Delete it"]);
        assert!(!asked[0].text.contains('\u{1b}'), "{:?}", asked[0].text);
        let requests = model.1.lock().unwrap();
        assert!(requests[0].contains("\"ask_user\""));
        assert!(requests[1].contains(told), "{}", requests[1]);
        drop(requests);

        // Still there in another mode.
        agent.set_permission_mode(PermissionMode::ReadOnly);
        ask(&mut agent, "And now");
        assert!(model.1.lock().unwrap()[2].contains("\"ask_user\""));
    }
}

#[test]
fn there_are_no_questions_without_anybody_to_answer() {
    let dir = TempDir::new().unwrap();
    let (mut agent, model) = agent(dir.path(), None, |_, _| says("Done."));
    // No terminal, as in a script.
    agent.policy.approval = Arc::new(kestrel::policy::AutoApprovalHandler { allow: true });
    ask(&mut agent, "Clean up");
    assert!(!model.1.lock().unwrap()[0].contains("ask_user"));
}

#[test]
fn a_subagent_asks_nothing() {
    let dir = TempDir::new().unwrap();
    let (mut agent, model) = agent(dir.path(), None, |n, _| match n {
        0 => calls("subagent", json!({ "prompt": "Clean up a part" })),
        _ => says("Done."),
    });
    agent.policy.approval = Arc::new(User(None, Mutex::default()));
    ask(&mut agent, "Clean up");
    let requests = model.1.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].contains("\"ask_user\""));
    assert!(!requests[1].contains("\"ask_user\""), "{}", requests[1]);
}
