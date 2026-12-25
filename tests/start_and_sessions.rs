//! Starting Kestrel, and going on with what was done before.

use kestrel::session::Session;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn kestrel(home: &Path, ws: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kestrel"));
    command.args(args).current_dir(ws).env_clear();
    for name in ["PATH", "SystemRoot", "TEMP", "TMP"] {
        command.envs(std::env::var_os(name).map(|value| (name, value)));
    }
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("KESTREL_CREDENTIAL_STORE", "file")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn text(out: &Output) -> String {
    let (said, errors) = (&out.stdout, &out.stderr);
    String::from_utf8_lossy(said).into_owned() + &String::from_utf8_lossy(errors)
}

fn save(ws: &Path, id: &str, model: &str, asked: &str) {
    let mut session = Session::new(model, ws.into());
    session.id = id.into();
    session
        .messages
        .push(kestrel::llm::types::Message::user(asked));
    session.save().unwrap();
}

#[test]
fn text_that_is_piped_in_reaches_the_model() {
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let run = |prompt: &str, piped: &str| {
        let args = ["-m", "mock://echo", "run", prompt];
        let mut child = kestrel(home.path(), ws.path(), &args)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(piped.as_bytes()).unwrap();
        drop(input);
        child.wait_with_output().unwrap();
        let session = Session::latest(ws.path()).unwrap().unwrap();
        let asked = session.messages.iter();
        let mut asked = asked.filter(|m| m.role == kestrel::llm::types::Role::User);
        asked.next_back().unwrap().text_content()
    };
    let both = run("Explain this", "error: line 7\n");
    assert!(
        both.starts_with("Explain this") && both.contains("error: line 7"),
        "{both}"
    );
    assert!(run("-", "Only this\n").starts_with("Only this"));
    assert!(!run("Nothing else", "").contains("piped"));
}

#[test]
fn an_input_that_stays_open_does_not_hold_up_a_run() {
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let args = ["-m", "mock://echo", "run", "hello"];
    let mut child = kestrel(home.path(), ws.path(), &args)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let input = child.stdin.take();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(input);
}

#[test]
fn sessions_are_listed_by_title_and_chosen_by_number() {
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    // The times of files may be coarse.
    for (id, asked) in [("z-old", "Fix the\n parser"), ("a-new", "Write the docs")] {
        save(ws.path(), id, "mock://echo", asked);
        std::thread::sleep(Duration::from_millis(30));
    }
    let list = kestrel::session::session_list(ws.path()).unwrap().unwrap();
    let lines: Vec<_> = list.lines().collect();
    assert!(
        lines[0].contains("1. just now") && lines[0].contains("Write the docs"),
        "{list}"
    );
    assert!(lines[1].contains("2.") && lines[1].contains("Fix the parser"));

    let shown = kestrel(home.path(), ws.path(), &["sessions"])
        .output()
        .unwrap();
    assert!(text(&shown).contains("Fix the parser"));
    // Nobody is there to choose.
    let args = ["-m", "mock://echo", "--resume"];
    let asked = kestrel(home.path(), ws.path(), &args).output().unwrap();
    assert!(!asked.status.success() && text(&asked).contains("Write the docs"));
    let args = ["-m", "mock://echo", "--resume", "2", "run", "go on"];
    assert!(kestrel(home.path(), ws.path(), &args)
        .status()
        .unwrap()
        .success());
    let session = Session::load(ws.path(), "z-old").unwrap();
    assert!(session.messages.len() > 1);
    assert!(Session::find(ws.path(), "9").is_err());
}

#[test]
fn a_session_goes_on_with_its_model_if_that_is_safe() {
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let model_after = |model: &str| {
        save(ws.path(), "one", model, "hi");
        // It stops at the first request, as nothing listens there.
        let out = kestrel(home.path(), ws.path(), &["-c", "run", "go on"])
            .env("KESTREL_MODEL", "mock://echo")
            .env("OPENAI_API_KEY", "sk-test-not-real")
            .env("OPENAI_BASE_URL", "http://127.0.0.1:9")
            .output()
            .unwrap();
        let model = Session::load(ws.path(), "one").unwrap().model_spec;
        (model, text(&out))
    };
    let mut config = kestrel::config::HarnessConfig {
        default_model: "mock://echo".into(),
        ..Default::default()
    };
    assert!(config.model_of_session("cmd://touch ran").is_none());
    assert!(config.model_of_session("mock://echo").is_none());
    config.profiles.insert(
        "mine".into(),
        toml::from_str("model = \"openai-compatible/x\"\nbase_url = \"http://127.0.0.1:9\"")
            .unwrap(),
    );
    let own = config.model_of_session("openai-compatible/x");
    assert_eq!(own.as_deref(), Some("mine"));

    let (model, _) = model_after("cmd://touch ran");
    assert!(model.starts_with("mock"), "{model}");
    assert!(!ws.path().join("ran").exists());
    // There is no key for this one.
    assert!(model_after("anthropic/claude-opus-5-6")
        .0
        .starts_with("mock"));
}

#[test]
fn an_unknown_provider_is_an_error() {
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let args = ["models", "--provider", "bogus"];
    let out = kestrel(home.path(), ws.path(), &args).output().unwrap();
    assert!(!out.status.success() && text(&out).contains("openai"));
    let args = ["models", "--provider", "openai"];
    assert!(kestrel(home.path(), ws.path(), &args)
        .status()
        .unwrap()
        .success());
}
