//! Going back to an earlier message, copies, names, search and export of sessions, and commands
//! that the user runs.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink};
use kestrel::llm::transport::{HttpTransport, LlmError};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::session::Session;
use serde_json::{json, Value};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// A model that writes a file if the last message says so, as in `write a.txt one`, and otherwise
/// answers. It keeps what it was asked.
#[derive(Default)]
struct Model(Mutex<Vec<Value>>);

impl HttpTransport for Model {
    fn send_stream(
        &self,
        _method: &str,
        _url: &str,
        _headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let body: Value = serde_json::from_slice(body.unwrap()).unwrap();
        self.0.lock().unwrap().push(body.clone());
        let last = body["messages"].as_array().unwrap().last().unwrap();
        let text = match &last["content"] {
            Value::String(text) => text.clone(),
            parts => parts[0]["text"].as_str().unwrap_or_default().to_string(),
        };
        let words: Vec<&str> = text.lines().next().unwrap_or("").split(' ').collect();
        let message = match words[..] {
            ["write", path, content] if last["role"] == "user" => {
                let args = json!({ "path": path, "content": content }).to_string();
                let function = json!({ "name": "write_file", "arguments": args });
                json!({ "content": null, "tool_calls": [{ "id": "c", "type": "function", "function": function }] })
            }
            _ => json!({ "content": "Done with that." }),
        };
        let reply = json!({ "choices": [{ "message": message, "finish_reason": "stop" }] });
        on_chunk(reply.to_string().as_bytes())?;
        Ok((200, Vec::new()))
    }
}

struct Place {
    dir: TempDir,
    undo: TempDir,
    model: Arc<Model>,
    sink: CollectingEventSink,
}

impl Place {
    fn new() -> Self {
        Self {
            dir: TempDir::new().unwrap(),
            undo: TempDir::new().unwrap(),
            model: Arc::default(),
            sink: CollectingEventSink::default(),
        }
    }

    fn root(&self) -> std::path::PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn agent(&self) -> AgentHarness {
        let options = ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("k".into()),
            transport: Some(self.model.clone()),
            ..Default::default()
        };
        let mut agent = AgentHarness::new(
            Arc::new(LlmClient::from_spec("openai/some-model", options)),
            WorkspacePolicy::new(self.root(), PermissionMode::WorkspaceWrite).unwrap(),
            AgentConfig {
                stream: false,
                verify: false,
                ..Default::default()
            },
        );
        agent.save_each_step = true;
        agent.undo_dir = Some(self.undo.path().into());
        agent
    }

    fn say(&self, agent: &mut AgentHarness, text: &str) {
        agent.run_prompt(text, Vec::new(), &self.sink).unwrap();
        agent.session.save().unwrap();
    }

    fn file(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.path().join(name)).ok()
    }

    fn last_request(&self) -> String {
        self.model.0.lock().unwrap().last().unwrap()["messages"].to_string()
    }
}

fn texts(agent: &AgentHarness) -> Vec<String> {
    let earlier = agent.session.earlier_messages();
    earlier.into_iter().map(|message| message.text).collect()
}

#[test]
fn going_back_takes_the_files_along_and_loses_nothing() {
    let place = Place::new();
    let mut agent = place.agent();
    assert!(agent.rewind(1, false).is_err());
    for text in [
        "write a.txt one",
        "write a.txt two",
        "write b.txt new",
        "Why?",
    ] {
        place.say(&mut agent, text);
    }
    assert_eq!(texts(&agent)[0], "Why?");
    for wrong in [0, 5] {
        assert!(agent.rewind(wrong, false).is_err());
    }
    // Also after Kestrel was closed.
    let id = agent.session.id.clone();
    drop(agent);
    let mut agent = place.agent();
    agent.resume(Session::load(&place.root(), &id).unwrap());

    let back = agent.rewind(3, false).unwrap();
    assert_eq!(back.text, "write a.txt two");
    assert_eq!((back.restored.len(), back.notes.len()), (2, 0), "{back:?}");
    assert_eq!(
        (place.file("a.txt"), place.file("b.txt")),
        (Some("one".into()), None)
    );
    assert_eq!(texts(&agent), ["write a.txt one"]);
    assert_eq!(
        (agent.session.id.as_str(), agent.session.turns_completed),
        (&*id, 1)
    );

    // The model knows nothing of what came after.
    place.say(&mut agent, "write c.txt three");
    let asked = place.last_request();
    assert!(
        asked.contains("write a.txt one") && !asked.contains("a.txt two"),
        "{asked}"
    );
    let back = agent.rewind(1, false).unwrap();
    assert_eq!((back.restored.len(), place.file("c.txt")), (1, None));

    // All of the first conversation is still there, and so are its changes.
    let copies = Session::overview(&place.root()).unwrap();
    let copies: Vec<_> = copies.iter().filter(|session| session.is_copy).collect();
    assert_eq!(copies.len(), 2);
    let first = Session::load(&place.root(), &copies[1].id).unwrap();
    assert_eq!(first.turns_completed, 4);
    agent.change_session(&first.id).unwrap();
    assert_eq!(texts(&agent).len(), 4);
    agent.redo().unwrap();
    agent.redo().unwrap();
    assert_eq!(
        (place.file("a.txt"), place.file("b.txt")),
        (Some("two".into()), Some("new".into()))
    );
    place.say(&mut agent, "Go on");
    assert!(place
        .last_request()
        .contains("undid your changes to these files: a.txt, b.txt"));
}

#[test]
fn going_back_can_leave_the_files_and_says_what_it_cannot_do() {
    let place = Place::new();
    let mut agent = place.agent();
    for text in ["write a.txt one", "write a.txt two", "write b.txt x"] {
        place.say(&mut agent, text);
    }
    let back = agent.rewind(2, true).unwrap();
    assert!(back.restored.is_empty() && back.notes.is_empty());
    assert_eq!(place.file("a.txt").unwrap(), "two");
    place.say(&mut agent, "Go on");
    assert!(place
        .last_request()
        .contains("kept later changes of yours to these files: a.txt, b.txt"));

    // Work of the user is not overwritten.
    place.say(&mut agent, "write a.txt three");
    std::fs::write(place.dir.path().join("a.txt"), "mine").unwrap();
    let back = agent.rewind(1, false).unwrap();
    assert!(
        back.notes[0].contains("changed after this turn"),
        "{back:?}"
    );
    assert_eq!(place.file("a.txt").unwrap(), "mine");

    // What was undone already is no loss, but a forgotten change is.
    let mut agent = place.agent();
    place.say(&mut agent, "write c.txt one");
    place.say(&mut agent, "write d.txt one");
    agent.undo().unwrap();
    agent.session.save().unwrap();
    let id = agent.session.id.clone();
    drop(agent);
    for (forget, notes) in [(false, 0), (true, 1)] {
        let mut agent = place.agent();
        let other = TempDir::new().unwrap();
        if forget {
            agent.undo_dir = Some(other.path().into());
        }
        agent.resume(Session::load(&place.root(), &id).unwrap());
        let number = if forget { 2 } else { 1 };
        let back = agent.rewind(number, false).unwrap();
        assert_eq!(back.notes.len(), notes, "{back:?}");
        if !forget {
            agent.change_session(&back.copy.unwrap()).unwrap();
            agent.session.id = id.clone();
            agent.session.save().unwrap();
        }
    }
    assert_eq!(place.file("c.txt").unwrap(), "one");
}

#[test]
fn messages_that_a_summary_replaced_are_not_offered() {
    let place = Place::new();
    let mut agent = place.agent();
    // The same words, so only their order tells them apart.
    for text in ["yes", "write a.txt one", "yes", "write a.txt two", "yes"] {
        place.say(&mut agent, text);
    }
    // As a summary does: the first messages are replaced by one.
    let messages = agent.session.messages.clone();
    let second = messages
        .iter()
        .rposition(|m| m.text_content().starts_with("write a.txt two"));
    let summary = "<conversation_summary>\nIt began.\n</conversation_summary>";
    agent.session.messages = [
        vec![
            messages[0].clone(),
            kestrel::llm::types::Message::user(summary),
        ],
        messages[second.unwrap()..].to_vec(),
    ]
    .concat();
    assert_eq!(texts(&agent), ["yes", "write a.txt two"]);
    let back = agent.rewind(2, false).unwrap();
    assert_eq!(back.restored.len(), 1);
    assert_eq!(place.file("a.txt").unwrap(), "one");
}

#[test]
fn sessions_have_names_and_can_be_found_and_exported() {
    let place = Place::new();
    let root = place.root();
    let mut agent = place.agent();
    place.say(&mut agent, "Explain the Parser of dates");
    agent.session.rename("  Date\n parser ").unwrap();
    agent.session.save().unwrap();
    assert!(agent.session.rename("12").is_err());
    let named = agent.session.id.clone();
    agent.clear_conversation().unwrap();
    std::fs::write(
        root.join(".env"),
        "SERVICE_TOKEN=made-up-0123456789abcdef\n",
    )
    .unwrap();
    place.say(&mut agent, "Is made-up-0123456789abcdef ``` right?");

    for name in ["date parser", "Date parser", &named] {
        assert_eq!(Session::find(&root, name).unwrap().id, named);
    }
    assert!(Session::find(&root, "nothing like it").is_err());
    let found = |words: &str| {
        let found = Session::search(&root, words).unwrap();
        found
            .iter()
            .map(|f| (f.number, f.excerpt.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(found("parser DATES"), [(2, "Date parser".to_string())]);
    assert_eq!(found("done").len(), 2);
    assert!(found("parser nowhere").is_empty() && found(" ").is_empty());

    let path = kestrel::session::export_to(&agent.session, &root, "").unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("## You\n\nIs ") && text.contains("Done with that."),
        "{text}"
    );
    assert!(!text.contains("made-up-0123456789abcdef") && !text.contains("<available_skills>"));
    let second = kestrel::session::export_to(&agent.session, &root, "").unwrap();
    assert_ne!(path, second);
    assert!(kestrel::session::export_to(&agent.session, &root, ".env").is_err());

    // The same on the command line.
    let home = TempDir::new().unwrap();
    let kestrel = |args: &[&str]| {
        let mut run = Command::new(env!("CARGO_BIN_EXE_kestrel"));
        run.args(args).current_dir(&root).env_clear();
        for name in ["PATH", "SystemRoot"] {
            run.envs(std::env::var_os(name).map(|value| (name, value)));
        }
        run.env("HOME", home.path()).env("USERPROFILE", home.path());
        let run = run
            .env("KESTREL_CREDENTIAL_STORE", "file")
            .output()
            .unwrap();
        String::from_utf8_lossy(&[run.stdout, run.stderr].concat()).into_owned()
    };
    assert!(kestrel(&["sessions"]).contains("Date parser"));
    assert!(kestrel(&["sessions", "search", "dates"]).contains("  2. "));
    assert!(kestrel(&["sessions", "rename", "date parser", "Other"]).contains("called Other now"));
    assert!(kestrel(&["sessions", "export", "other", "-"]).starts_with("# Other\n"));
}

#[test]
#[cfg_attr(windows, ignore = "needs a shell")]
fn the_model_sees_the_commands_of_the_user() {
    let place = Place::new();
    let mut agent = place.agent();
    std::fs::write(
        place.dir.path().join(".env"),
        "SERVICE_TOKEN=made-up-0123456789abcdef\n",
    )
    .unwrap();
    let shown = agent
        .run_own_command("cat .env; echo oops >&2; exit 3")
        .unwrap();
    // The user sees all of it, and the model no keys.
    assert_eq!(
        shown,
        "SERVICE_TOKEN=made-up-0123456789abcdef\noops\n(exit code 3)"
    );
    place.say(&mut agent, "What went wrong?");
    let asked = place.last_request();
    assert!(
        asked.contains("oops") && asked.contains("(exit code 3)"),
        "{asked}"
    );
    assert!(!asked.contains("made-up-0123456789abcdef"), "{asked}");
    // It is not a message to go back to, and stays when the user goes back.
    assert_eq!(texts(&agent), ["What went wrong?"]);
    agent.rewind(1, false).unwrap();
    place.say(&mut agent, "And now?");
    assert!(place.last_request().contains("oops"));
}
