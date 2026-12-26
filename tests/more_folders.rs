//! Work in other folders besides the project.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink as Quiet};
use kestrel::config::HarnessConfig;
use kestrel::llm::capabilities::{ModelCapabilities, ModelSpec};
use kestrel::llm::normalize::PreparedRequest;
use kestrel::llm::transport::LlmError;
use kestrel::llm::types::*;
use kestrel::llm::{LlmClient, LlmProvider};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::trust::WorkspaceTrust;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// Calls these tools one after the other, and keeps what it was asked.
struct Model(Mutex<Vec<Message>>, Mutex<Vec<Vec<Message>>>);

impl LlmProvider for Model {
    fn complete(
        &self,
        prep: &PreparedRequest,
        _caps: &ModelCapabilities,
        _on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        self.1.lock().unwrap().push(prep.request.messages.clone());
        let mut calls = self.0.lock().unwrap();
        let message = match calls.is_empty() {
            true => Message::assistant_text("done"),
            false => calls.remove(0),
        };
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
        id: format!("c{name}"),
        name: name.into(),
        arguments,
        thought_signature: None,
    };
    Message {
        role: Role::Assistant,
        parts: vec![ContentPart::ToolCall(call)],
    }
}

/// A project, a folder that is added to it, and one that is not. Not in the folder for temporary
/// files, which commands can always write to.
struct Places {
    _all: TempDir,
    project: PathBuf,
    shared: PathBuf,
    other: PathBuf,
}

fn canonical(dir: &Path) -> PathBuf {
    let path = dir.canonicalize().unwrap();
    let plain = path.to_str().and_then(|p| p.strip_prefix(r"\\?\"));
    plain.map_or_else(|| path.clone(), PathBuf::from)
}

fn places() -> Places {
    let all = if cfg!(windows) {
        TempDir::new().unwrap()
    } else {
        TempDir::new_in(env!("CARGO_MANIFEST_DIR")).unwrap()
    };
    let make = |name: &str| {
        let dir = canonical(all.path()).join(name);
        std::fs::create_dir(&dir).unwrap();
        // Else the rules of the repository of Kestrel count.
        git(&dir, &["init", "-q", "-b", "main"]);
        dir
    };
    Places {
        project: make("project"),
        shared: make("shared"),
        other: make("other"),
        _all: all,
    }
}

fn git(dir: &Path, args: &[&str]) {
    let mut git = Command::new("git");
    git.args(["-c", "user.name=a", "-c", "user.email=a@b"]);
    assert!(git.args(args).current_dir(dir).status().unwrap().success());
}

fn agent(project: &Path, folders: &[&Path], calls: Vec<Message>) -> (AgentHarness, Arc<Model>) {
    kestrel::sandbox::use_helper(Path::new(env!("CARGO_BIN_EXE_kestrel")));
    let spec = ModelSpec::parse("anthropic/claude-opus-5-6");
    let caps = ModelCapabilities::infer(&spec);
    let model = Arc::new(Model(Mutex::new(calls), Mutex::default()));
    let client = LlmClient::with_custom_provider(spec, caps, model.clone());
    let mut policy = WorkspacePolicy::new(project.into(), PermissionMode::WorkspaceWrite).unwrap();
    for folder in folders {
        policy.add_folder(folder).unwrap();
    }
    let config = AgentConfig {
        verify: false,
        ..Default::default()
    };
    (AgentHarness::new(Arc::new(client), policy, config), model)
}

/// What the tools gave the model, and everything else that it was told.
fn told(messages: &[Message]) -> Vec<String> {
    let parts = messages.iter().flat_map(|m| &m.parts);
    let texts = parts.filter_map(|part| match part {
        ContentPart::Text { text } => Some(text.clone()),
        ContentPart::ToolResult(result) => Some(result.content.clone()),
        _ => None,
    });
    texts.collect()
}

fn results(harness: &AgentHarness) -> Vec<(String, bool)> {
    let parts = harness.session.messages.iter().flat_map(|m| &m.parts);
    let results = parts.filter_map(|part| match part {
        ContentPart::ToolResult(result) => Some((result.content.clone(), result.is_error)),
        _ => None,
    });
    results.collect()
}

#[test]
fn files_of_an_added_folder_are_read_changed_and_brought_back() {
    let at = places();
    let file = at.shared.join("lib.txt");
    std::fs::write(&file, "one\n").unwrap();
    std::fs::write(at.shared.join("AGENTS.md"), "Speak of birds.").unwrap();
    std::fs::write(at.shared.join(".env"), "TOKEN=made-up-0123456789\n").unwrap();
    std::fs::write(at.project.join("AGENTS.md"), "Speak of fish.").unwrap();
    std::fs::write(at.project.join("main.txt"), "one\n").unwrap();
    let path = |file: &Path| file.to_str().unwrap().to_string();
    let run = |command: &str| json!({ "command": command, "working_dir": path(&at.shared) });
    let calls = vec![
        call("read_file", json!({ "path": path(&file) })),
        call("grep_search", json!({ "pattern": "one" })),
        call("glob_files", json!({ "pattern": "*.txt" })),
        call(
            "edit_file",
            json!({ "path": path(&file), "old_string": "one", "new_string": "two" }),
        ),
        call("bash", run("echo new > made.txt && cat .env")),
    ];
    let (mut harness, model) = agent(&at.project, &[&at.shared], calls);
    harness
        .run_prompt("go", Vec::new(), &Quiet::default())
        .unwrap();

    let done = results(&harness);
    assert!(done.iter().all(|(_, failed)| !failed), "{done:#?}");
    let first = told(&model.1.lock().unwrap()[0]).join("\n");
    assert!(first.contains(&path(&at.shared)), "{first}");
    assert!(first.contains("Git branch"), "{first}");
    // Its rules come with its first file.
    assert!(done[0].0.contains("Speak of birds."), "{}", done[0].0);
    let found = format!("{}:1: one", file.to_string_lossy().replace('\\', "/"));
    assert!(done[1].0.contains(&found), "{}", done[1].0);
    assert!(done[1].0.contains("main.txt:1: one"), "{}", done[1].0);
    assert!(done[2].0.lines().any(|line| line == "main.txt"));
    assert!(done[2].0.contains("shared/lib.txt"), "{}", done[2].0);
    let output = &done[4].0;
    assert!(!output.contains("made-up"), "{output}");
    assert!(output.contains("made.txt"), "{output}");
    assert_eq!(std::fs::read_to_string(&file).unwrap().trim(), "two");

    harness.undo().unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\n");
    assert!(!at.shared.join("made.txt").exists());
}

#[test]
fn nothing_else_is_opened_with_it() {
    let at = places();
    let secret = at.other.join("secret.txt");
    std::fs::write(&secret, "x").unwrap();
    let path = |file: PathBuf| file.to_str().unwrap().to_string();
    let write = |file: PathBuf| {
        let args = json!({ "path": path(file), "content": "y" });
        call("write_file", args)
    };
    let sneaky = at.shared.join("..").join("other").join("secret.txt");
    let mut calls = vec![
        write(secret.clone()),
        write(sneaky),
        write(at.shared.join(".git").join("config")),
        call("read_file", json!({ "path": path(secret.clone()) })),
    ];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&at.other, at.shared.join("link")).unwrap();
        calls.push(write(at.shared.join("link").join("new.txt")));
    }
    let (mut harness, _) = agent(&at.project, &[&at.shared], calls);
    harness
        .run_prompt("go", Vec::new(), &Quiet::default())
        .unwrap();
    let done = results(&harness);
    assert!(done.iter().all(|(_, failed)| *failed), "{done:#?}");
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "x");
    assert!(!at.other.join("new.txt").exists());

    // Neither for commands, whose settings of Git stay as they are too.
    if !kestrel::sandbox::os_sandbox_available() {
        return;
    }
    let run = |script: String| {
        let calls = vec![call("bash", json!({ "command": script }))];
        let (mut harness, _) = agent(&at.project, &[&at.shared], calls);
        harness
            .run_prompt("go", Vec::new(), &Quiet::default())
            .unwrap();
        results(&harness).remove(0)
    };
    let shell = |file: PathBuf| file.to_string_lossy().replace('\\', "/");
    let (said, failed) = run(format!("echo hi > '{}'", shell(at.shared.join("fine"))));
    assert!(!failed, "{said}");
    for file in [
        at.other.join("new.txt"),
        at.shared.join(".git").join("config"),
        at.shared.join(".git").join("hooks").join("pre-commit"),
    ] {
        let (said, failed) = run(format!("echo x >> '{}'", shell(file)));
        assert!(failed, "{said}");
    }
    let commit = "git add fine && git -c user.name=a -c user.email=a@b commit -qm fine";
    let (said, failed) = run(format!("cd '{}' && {commit}", shell(at.shared.clone())));
    assert!(!failed, "{said}");
}

#[test]
fn some_folders_cannot_be_added() {
    let home = TempDir::new().unwrap();
    let at = places();
    let keys = home.path().join(".ssh");
    std::fs::create_dir(&keys).unwrap();
    std::fs::write(at.other.join("file"), "").unwrap();
    let start = |folder: &str| {
        let mut kestrel = Command::new(env!("CARGO_BIN_EXE_kestrel"));
        for name in ["HOME", "USERPROFILE"] {
            kestrel.env(name, home.path());
        }
        let out = kestrel
            .env("KESTREL_CREDENTIAL_STORE", "file")
            .env_remove("XDG_CONFIG_HOME")
            .current_dir(&at.project)
            .args(["--add-dir", folder, "exec-code", "--dry-run", "1"])
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.success(), said)
    };
    let (ok, said) = start("../shared");
    assert!(ok, "{said}");
    let file = at.other.join("file");
    let mut wrong = vec![
        ("nowhere", "there is no folder"),
        (file.to_str().unwrap(), "is not a folder"),
    ];
    // Windows takes the home folder from the system.
    if cfg!(unix) {
        wrong.push(("~", "holds all of your files"));
        wrong.push(("/", "holds all of your files"));
        wrong.push(("~/.ssh", "is for keys"));
    }
    for (folder, why) in wrong {
        let (ok, said) = start(folder);
        assert!(!ok && said.contains(why), "{folder}: {said}");
    }
}

#[test]
fn a_project_cannot_add_folders_by_itself() {
    let at = places();
    std::fs::write(at.project.join("kestrel.toml"), "folders = [\"../shared\"]").unwrap();
    let store = kestrel::plugins::TrustedPluginsStore::new(at.other.join("trust.json"));
    let trust = WorkspaceTrust::Store(store);
    let config = HarnessConfig::load_with_trust(None, &at.project, &trust).unwrap();
    assert!(config.folders.is_empty());
    let ignored = &config.ignored_workspace_settings;
    assert!(ignored.iter().any(|one| one.contains("folders: ../shared")));

    // One that the user trusts can, and one that is not there stops nothing.
    let mut config =
        HarnessConfig::load_with_trust(None, &at.project, &WorkspaceTrust::Always).unwrap();
    config.folders.push("../gone".into());
    let mut policy =
        WorkspacePolicy::new(at.project.clone(), PermissionMode::WorkspaceWrite).unwrap();
    policy.use_config(&config);
    assert_eq!(policy.folders, std::slice::from_ref(&at.shared));
    let client = agent(&at.project, &[], Vec::new()).0.client.clone();
    let harness = AgentHarness::new(client, policy, AgentConfig::default());
    assert!(harness.notes.iter().any(|note| note.contains("../gone")));
}

#[test]
fn a_saved_session_opens_no_folder_by_itself() {
    let at = places();
    let undo = at.other.join("undo");
    let file = at.shared.join("a.txt");
    let write = json!({ "path": file, "content": "a" });
    let (mut harness, _) = agent(
        &at.project,
        &[&at.shared],
        vec![call("write_file", write.clone())],
    );
    harness.undo_dir = Some(undo.clone());
    harness.save_each_step = true;
    harness
        .run_prompt("go", Vec::new(), &Quiet::default())
        .unwrap();
    let saved = harness.session.clone();
    drop(harness);

    let (mut harness, _) = agent(&at.project, &[], vec![call("write_file", write)]);
    harness.resume(saved.clone());
    let notes = harness.notes.join("\n");
    assert!(notes.contains("also worked in"), "{notes}");
    harness
        .run_prompt("go", Vec::new(), &Quiet::default())
        .unwrap();
    assert!(results(&harness).last().unwrap().1);
    drop(harness);

    // With the folder, the changes there can still be taken back.
    let (mut harness, _) = agent(&at.project, &[&at.shared], Vec::new());
    harness.undo_dir = Some(undo);
    harness.resume(saved);
    assert!(harness.notes.is_empty(), "{:?}", harness.notes);
    harness.undo().unwrap();
    assert!(!file.exists());
}
