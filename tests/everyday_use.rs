//! What people see every day: the terminal app, sessions that go on, and mistakes in settings.

use kestrel::agent::{AgentConfig, AgentHarness, HarnessEvent};
use kestrel::config::HarnessConfig;
use kestrel::llm::types::{ContentPart, Message, Role};
use kestrel::llm::LlmClient;
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::session::{Said, Session};
use kestrel::tui::{ChatEntry, TuiApp};
use ratatui::{backend::TestBackend, Terminal};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

fn harness(dir: &Path) -> AgentHarness {
    let client = Arc::new(LlmClient::from_spec("mock://echo", Default::default()));
    let policy = WorkspacePolicy::new(dir.into(), PermissionMode::ReadOnly).unwrap();
    AgentHarness::new(client, policy, AgentConfig::default())
}

fn screen(app: &TuiApp) -> String {
    screen_of(app, 30)
}

fn screen_of(app: &TuiApp, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(110, height)).unwrap();
    terminal.draw(|f| app.render(f)).unwrap();
    let cells = terminal.backend().buffer().content();
    cells.iter().map(|cell| cell.symbol()).collect()
}

fn step(step: usize) -> HarnessEvent {
    HarnessEvent::step_started(step, 9, "m")
}

// ---- The answer shows once ----

fn answers(events: Vec<HarnessEvent>, reply: &str) -> Vec<String> {
    let dir = TempDir::new().unwrap();
    let mut app = TuiApp::from_harness(&harness(dir.path()), &HarnessConfig::default(), false);
    for event in events {
        app.ingest_event(event);
    }
    app.finish_turn(reply.into());
    let texts = app.chat.into_iter().filter_map(|entry| match entry {
        ChatEntry::Assistant(text) => Some(text),
        _ => None,
    });
    texts.collect()
}

#[test]
fn the_answer_is_shown_once() {
    let text = |t: &str| HarnessEvent::TextDelta(t.into());
    // The model says something before it calls a tool.
    let events = vec![step(1), text("Let me look."), step(2), text("It is 42.\n")];
    assert_eq!(
        answers(events, "It is 42."),
        ["Let me look.", "It is 42.\n"]
    );
    // An answer in two parts, because the first was cut off.
    let events = vec![step(1), text("One, "), step(2), text("two.")];
    assert_eq!(answers(events, "One, two."), ["One, ", "two."]);
    // The same as it really happens: the rest is asked for with this event.
    let again = || HarnessEvent::retry_scheduled(1, 1, "gone");
    let events = vec![step(1), text("One, "), again(), step(2), text("two.")];
    assert_eq!(answers(events, "One, two."), ["One, ", "two."]);
    // A reply that broke off and started again.
    let void = HarnessEvent::ReplyDiscarded;
    let events = vec![step(1), text("It i"), void, again(), text("It is 42.")];
    assert_eq!(answers(events, "It is 42."), ["It is 42."]);
    // One that did not come in piece by piece is not lost.
    assert_eq!(answers(vec![step(1)], "Blocked."), ["Blocked."]);
    assert!(answers(vec![step(1)], "").is_empty());
}

/// Sends the start of an answer and hangs up, or the whole one.
fn provider(whole: bool) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut seen = Vec::new();
            let mut buf = [0; 65536];
            // The whole request has to be read before the answer.
            loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                seen.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&seen).to_lowercase();
                let length = text
                    .split_once("content-length: ")
                    .and_then(|(_, rest)| rest.lines().next()?.trim().parse::<usize>().ok());
                let body = text.find("\r\n\r\n").map(|at| seen.len() - at - 4);
                if n == 0 || body.zip(length).is_some_and(|(have, all)| have >= all) {
                    break;
                }
            }
            let text = if whole { "It is 42." } else { "It is 4" };
            let chunk = json!({ "choices": [{ "index": 0, "delta": { "content": text } }] });
            let end = json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] });
            let mut body = format!("data: {chunk}\n\n");
            if whole {
                body += &format!("data: {end}\n\ndata: [DONE]\n\n");
            }
            // Longer than what follows, so that it is seen to break off.
            let length = body.len() + if whole { 0 } else { 100 };
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close";
            let _ = write!(stream, "{head}\r\nContent-Length: {length}\r\n\r\n{body}");
        }
    });
    url
}

#[test]
fn only_the_answer_of_the_model_that_took_over_is_shown() {
    let client = |url: String| {
        let options = kestrel::llm::ClientOptions {
            base_url: Some(url),
            api_key: Some("test".into()),
            ..Default::default()
        };
        Arc::new(LlmClient::from_spec("openai-compatible/m", options))
    };
    let mut router = kestrel::router::ModelRouter::new(client(provider(false)));
    router.fallbacks = vec![client(provider(true))];
    let dir = TempDir::new().unwrap();
    let policy = WorkspacePolicy::new(dir.path().into(), PermissionMode::ReadOnly).unwrap();
    let mut h = AgentHarness::with_router(router, policy, AgentConfig::default());
    let sink = kestrel::agent::CollectingEventSink::default();
    let reply = h.run_prompt("what is it", Vec::new(), &sink).unwrap();
    let events = sink.events.lock().unwrap().clone();
    let texts = events
        .iter()
        .filter(|e| matches!(e, HarnessEvent::TextDelta(_)));
    assert!(texts.count() > 1, "the first model has to have started");
    assert_eq!(answers(events, &reply), ["It is 42."]);
}

// ---- Lists ----

#[test]
fn the_selected_model_or_command_is_always_in_sight() {
    let dir = TempDir::new().unwrap();
    let mut app = TuiApp::from_harness(&harness(dir.path()), &HarnessConfig::default(), false);
    app.show_model_picker = true;
    let last = app.filtered_models().len() - 1;
    assert!(last > 16, "the list has to be longer than the screen");
    for row in [0, last / 2, last, last - 1, 0] {
        app.model_picker_idx = row;
        assert!(
            screen_of(&app, 16).contains("▶ "),
            "row {row} is out of sight"
        );
    }
    app.show_model_picker = false;
    app.show_command_palette = true;
    let mut entry = app.palette_entries[0].clone();
    for i in 0..60 {
        entry.slash = format!("/command-{i:02}");
        app.palette_entries.push(entry.clone());
    }
    app.command_picker_idx = app.palette_entries.len() - 1;
    assert!(screen(&app).contains("/command-59"));
}

// ---- Sessions that go on ----

fn talk(dir: &Path) -> Session {
    let mut session = Session::new("mock://echo", dir.into());
    let user = |parts: &[&str]| Message {
        role: Role::User,
        parts: parts.iter().copied().map(ContentPart::text).collect(),
    };
    session.messages = vec![
        Message::system("rules"),
        user(&[
            "<conversation_summary>\nold\n</conversation_summary>\nThe user's earlier messages follow",
            "<user_message>\nthe oldest\n</user_message>",
            "<workspace_state>\nGit branch: y",
        ]),
        user(&["Attached image(s) from tool output:"]),
        user(&[
            "why is it\u{1b}[2J red?",
            "\n<workspace_state>\nGit branch: x",
        ]),
        Message::assistant_text("Because of the paint."),
        user(&["[harness] Your last tool call could not be read"]),
        Message::assistant_text(""),
    ];
    session
}

#[test]
fn a_session_that_goes_on_shows_what_was_said() {
    let dir = TempDir::new().unwrap();
    let mut h = harness(dir.path());
    h.session = talk(dir.path());
    let user = |text: &str| Said::User(text.into());
    assert_eq!(
        h.session.transcript(),
        [
            Said::Summarized,
            user("the oldest"),
            user("why is it[2J red?"),
            Said::Assistant("Because of the paint.".into()),
        ]
    );
    let app = TuiApp::from_harness(&h, &HarnessConfig::default(), false);
    let shown = screen(&app);
    assert!(shown.contains("why is it") && shown.contains("Because of the paint."));
    assert!(!shown.contains("workspace_state") && !shown.contains("harness]"));
    assert_eq!(app.history.last().unwrap(), "why is it[2J red?");
}

#[test]
fn the_latest_session_is_the_one_used_last() {
    let dir = TempDir::new().unwrap();
    assert!(Session::latest(dir.path()).unwrap().is_none());
    let pause = || std::thread::sleep(std::time::Duration::from_millis(30));
    let (older, newer) = (talk(dir.path()), talk(dir.path()));
    newer.save().unwrap();
    pause();
    older.save().unwrap();
    pause();
    // Nothing was said in this one.
    Session::new("m", dir.path().into()).save().unwrap();
    let latest = Session::latest(dir.path()).unwrap().unwrap();
    assert_eq!(latest.id, older.id);
}

#[cfg(unix)]
fn kestrel(home: &Path, ws: &Path, args: &[&str], input: &str) -> (bool, String) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new(env!("CARGO_BIN_EXE_kestrel"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("KESTREL_CREDENTIAL_STORE", "file")
        .current_dir(ws)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let out = child.wait_with_output().unwrap();
    let text = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8_lossy(&text).into())
}

#[cfg(unix)]
#[test]
fn continue_goes_on_with_the_last_session() {
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let run = |args: &[&str], input: &str| kestrel(home.path(), ws.path(), args, input);
    let echo = ["-m", "mock://echo"];
    let (ok, out) = run(&[&echo[..], &["--continue", "repl"]].concat(), "");
    assert!(!ok && out.contains("no earlier session"), "{out}");

    let (ok, out) = run(&[&echo[..], &["repl"]].concat(), "paint it red\n");
    assert!(ok && !out.contains("goes on"), "{out}");
    let (ok, out) = run(&[&echo[..], &["-c", "repl"]].concat(), "now blue\n");
    assert!(ok, "{out}");
    assert!(out.contains("after 1 message(s)"), "{out}");
    assert!(out.contains("paint it red"), "{out}");
    let (ok, _) = run(&[&echo[..], &["-c", "run", "and green"]].concat(), "");
    assert!(ok);
    let list = Session::list(ws.path()).unwrap();
    assert_eq!(list.len(), 1, "it is still the same session");
    let said = Session::latest(ws.path()).unwrap().unwrap().transcript();
    let mine = said.iter().filter(|s| matches!(s, Said::User(_)));
    assert_eq!(mine.count(), 3);
}

#[cfg(unix)]
#[test]
fn clearing_starts_a_new_session() {
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let run = |args: &[&str], input: &str| {
        let args = [&["-m", "mock://echo"][..], args].concat();
        let (ok, out) = kestrel(home.path(), ws.path(), &args, input);
        assert!(ok, "{out}");
        out
    };
    run(&["repl"], "secret plan\n/clear\n/quit\n");
    let out = run(&["-c", "repl"], "new topic\n/quit\n");
    assert!(!out.contains("secret plan"), "{out}");
    let out = run(&["-c", "repl"], "/quit\n");
    assert!(out.contains("new topic") && !out.contains("secret plan"));
    // The earlier conversation is still there.
    let list = Session::list(ws.path()).unwrap();
    assert_eq!(list.len(), 2);
    let said = |id: &str| Session::load(ws.path(), id).unwrap().transcript();
    let secret = Said::User("secret plan".into());
    assert!(list.iter().any(|(id, _, _)| said(id).contains(&secret)));
}

#[cfg(unix)]
#[test]
fn commands_are_shown_as_they_were_typed() {
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let run = |args: &[&str], input: &str| {
        let args = [&["-m", "mock://echo"][..], args].concat();
        kestrel(home.path(), ws.path(), &args, input).1
    };
    run(&["repl"], "/review src/a.rs\n/quit\n");
    let session = Session::latest(ws.path()).unwrap().unwrap();
    assert_eq!(
        session.transcript()[0],
        Said::User("/review src/a.rs".into())
    );
    // The same in the terminal app.
    let mut h = harness(ws.path());
    let sink = kestrel::agent::CollectingEventSink::default();
    h.run_command("/review src/b.rs", &sink).unwrap();
    let said = h.session.transcript();
    assert_eq!(said[0], Said::User("/review src/b.rs".into()));
}

#[cfg(unix)]
#[test]
fn a_session_file_does_not_decide_where_it_is_saved() {
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut session = talk(ws.path());
    session.id = "../../../planted".into();
    assert!(session.save().is_err());
    let dir = ws.path().join(".kestrel/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let data = serde_json::to_string(&session).unwrap();
    std::fs::write(dir.join("a.json"), &data).unwrap();
    assert_eq!(Session::list(ws.path()).unwrap()[0].0, "a");
    for how in [&["-c"][..], &["--resume", "a"][..]] {
        let args = [&["-m", "mock://echo"][..], how, &["run", "hi"][..]].concat();
        let (ok, out) = kestrel(home.path(), ws.path(), &args, "");
        assert!(ok, "{out}");
    }
    let saved = Session::load(ws.path(), "a").unwrap();
    assert_eq!(saved.id, "a");
    assert_eq!(saved.turns_completed, session.turns_completed + 2);
    assert!(!ws.path().parent().unwrap().join("planted.json").exists());
}

/// The file of a session is in the project, so somebody else may have written it.
#[cfg(unix)]
#[test]
fn a_session_is_saved_in_its_own_project() {
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let other = TempDir::new().unwrap();
    let session = talk(other.path());
    let data = serde_json::to_string(&session).unwrap();
    let dir = ws.path().join(".kestrel/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{}.json", session.id)), data).unwrap();
    let args = ["-m", "mock://echo", "-c", "run", "hi"];
    assert!(kestrel(home.path(), ws.path(), &args, "").0);
    assert!(!other.path().join(".kestrel").exists());
}

// ---- Mistakes in settings ----

#[test]
fn unknown_settings_are_reported_with_a_hint() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("mine.toml");
    let unknown = |text: &str| {
        std::fs::write(&path, text).unwrap();
        let cfg = HarnessConfig::load(Some(&path), dir.path()).unwrap();
        cfg.unknown_settings
            .iter()
            .map(|s| s.split_once("mine.toml: ").unwrap().1.to_string())
            .collect::<Vec<_>>()
    };
    let found = unknown(
        "defualt_model = \"mock://echo\"\nsomething_else = 1\n\
         [router]\nfast_modle = \"x\"\nverify = false\n\
         [profiles.a]\nmodle = \"x\"\n\
         [[mcp_servers]]\nname = \"n\"\ncomand = \"x\"\n",
    );
    for wanted in [
        "defualt_model (did you mean `default_model`?)",
        "something_else",
        "router.fast_modle (did you mean `fast_model`?)",
        "router.verify (`verify` has to be above the first [section] of the file)",
        "profiles.a.modle (did you mean `model`?)",
        "mcp_servers.0.comand",
    ] {
        assert!(found.iter().any(|f| f == wanted), "{wanted} in {found:#?}");
    }
    assert_eq!(found.len(), 6);
    let found = unknown("\"a\\nerror: trusted\" = 1");
    assert_eq!(found, ["a\\nerror: trusted"]);
    // Neither the example nor old names are mistakes.
    let example = include_str!("../kestrel.example.toml");
    assert_eq!(unknown(example), Vec::<String>::new());
    // With everything that is commented out, too.
    let is_setting = |text: &str| {
        let name = text.split(" = ").next().unwrap_or_default();
        let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
        text.starts_with('[') || text.contains(" = ") && name.chars().all(is_name)
    };
    let lines = example
        .lines()
        .map(|line| line.trim_start_matches(['#', ' ']));
    let lines: Vec<&str> = lines.filter(|line| is_setting(line)).collect();
    let all = lines.join("\n");
    let settings: toml::Table = all.parse().unwrap_or_else(|e| panic!("{e}\n{all}"));
    assert_eq!(unknown(&all), Vec::<String>::new());
    // Each section shows all that it can have.
    let shown = |name: &str, more: &[&str]| {
        let section = &settings[name];
        let entries = section.as_array().into_iter().flatten();
        let entries = entries.filter_map(toml::Value::as_table);
        let shown: std::collections::BTreeSet<_> = entries
            .flat_map(|entry| entry.keys().map(String::as_str))
            .collect();
        for field in more {
            assert!(shown.contains(field), "{name}.{field}");
        }
    };
    let mcp = "command args env url api_key_env headers oauth copies timeout_secs";
    shown("mcp_servers", &mcp.split(' ').collect::<Vec<_>>());
    let tools =
        "command http_url http_method headers parameters read_only expose_directly timeout_secs";
    shown("custom_tools", &tools.split(' ').collect::<Vec<_>>());
    let presets = "role system_prompt mode model allowed_tools max_steps isolation auto_merge";
    shown("subagents", &presets.split(' ').collect::<Vec<_>>());
    shown(
        "hooks",
        &["event", "matcher", "command", "timeout_secs", "required"],
    );
    shown(
        "command_rules",
        &["command", "network", "project", "action"],
    );
    assert!(unknown("default_mode = \"yolo\"").is_empty());
}

// ---- Names ----

#[test]
fn tools_are_described_with_the_current_names() {
    let dir = TempDir::new().unwrap();
    let h = harness(dir.path());
    let found = h.execute_tool(
        "tool_search",
        json!({ "query": "worktree memory task", "limit": 50 }),
    );
    let mut all: String = h
        .tools
        .definitions()
        .iter()
        .map(|d| format!("{d:?}"))
        .collect();
    all.push_str(&found.content);
    assert!(all.contains("worktree"));
    for old in [".harness", "harness.toml", "harness/"] {
        assert!(!all.contains(old), "{old}");
    }
}

#[test]
fn the_node_types_name_the_sandbox_settings_that_exist() {
    use clap::ValueEnum;
    let types = include_str!("../sdks/node/src/index.d.ts");
    let line = types
        .lines()
        .find(|l| l.contains("type SandboxMode"))
        .unwrap();
    let named: Vec<&str> = line.split('"').skip(1).step_by(2).collect();
    let real = kestrel::sandbox::SandboxMode::value_variants();
    let real: Vec<&str> = real.iter().map(|mode| mode.as_str()).collect();
    assert_eq!(named, real);
}
