//! Work that must not get lost, and results that must not be wrong.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink as Quiet};
use kestrel::config::{HarnessConfig, ModelProfile};
use kestrel::llm::capabilities::{ModelCapabilities, ModelSpec};
use kestrel::llm::normalize::PreparedRequest;
use kestrel::llm::transport::LlmError;
use kestrel::llm::types::*;
use kestrel::llm::{LlmClient, LlmProvider};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::router::{ModelRole, ModelRouter};
use kestrel::tools::custom_tools::CustomToolConfig;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// Answers each request with what the function makes of it.
struct Answer<F>(F, Mutex<usize>);

impl<F: Fn(usize, &CompletionRequest) -> Result<Message, LlmError> + Send + Sync> LlmProvider
    for Answer<F>
{
    fn complete(
        &self,
        prep: &PreparedRequest,
        _caps: &ModelCapabilities,
        _on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let mut count = self.1.lock().unwrap();
        *count += 1;
        let message = (self.0)(*count, &prep.request)?;
        Ok(CompletionResponse {
            stop_reason: if message.has_tool_calls() {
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

fn client(
    window: usize,
    answer: impl Fn(usize, &CompletionRequest) -> Result<Message, LlmError> + Send + Sync + 'static,
) -> Arc<LlmClient> {
    let spec = ModelSpec::parse("anthropic/claude-opus-5-6");
    let mut caps = ModelCapabilities::infer(&spec);
    caps.context_window = window;
    let provider = Arc::new(Answer(answer, Mutex::new(0)));
    Arc::new(LlmClient::with_custom_provider(spec, caps, provider))
}

fn harness(dir: &Path, client: Arc<LlmClient>) -> AgentHarness {
    let policy = WorkspacePolicy::new(dir.into(), PermissionMode::WorkspaceWrite).unwrap();
    let config = AgentConfig {
        verify: false,
        ..Default::default()
    };
    AgentHarness::new(client, policy, config)
}

fn idle(dir: &Path) -> AgentHarness {
    harness(
        dir,
        client(200_000, |_, _| Ok(Message::assistant_text("ok"))),
    )
}

// ---- Settings keep their comments ----

const SETTINGS: &str = r#"# My settings
default_model = "openai/gpt-5" # the usual one

# Slow, but good
[profiles.big]
model = "anthropic/claude-opus-5-6"

[[custom_tools]] # mine
name = "lint"
description = "Lints"
command = "make lint"
"#;

#[test]
fn changing_settings_keeps_comments_and_order() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("kestrel.toml");
    std::fs::write(&path, SETTINGS).unwrap();
    let read = || std::fs::read_to_string(&path).unwrap();

    HarnessConfig::set_default_model(&path, "ollama/x").unwrap();
    let wanted = SETTINGS.replace("openai/gpt-5", "ollama/x");
    assert_eq!(read(), wanted);

    let profile: ModelProfile = toml::from_str("model = \"ollama/small\"").unwrap();
    HarnessConfig::add_custom_model(&path, "small", profile).unwrap();
    let tool: CustomToolConfig =
        toml::from_str("name = \"t\"\ndescription = \"d\"\ncommand = \"ls\"").unwrap();
    HarnessConfig::add_custom_tool(&path, tool.clone()).unwrap();
    HarnessConfig::add_custom_tool(&path, tool).unwrap();
    for part in [
        "# My settings",
        "# the usual one",
        "# Slow, but good",
        "# mine",
    ] {
        assert!(read().contains(part), "{part} is gone from\n{}", read());
    }
    let cfg = HarnessConfig::load(Some(&path), dir.path()).unwrap();
    assert_eq!(cfg.profiles["small"].model.as_deref(), Some("ollama/small"));
    assert_eq!(cfg.custom_tools.len(), 2);

    assert!(HarnessConfig::remove_custom_model(&path, "small").unwrap());
    assert!(HarnessConfig::remove_custom_tool(&path, "t").unwrap());
    assert!(!HarnessConfig::remove_custom_tool(&path, "t").unwrap());
    assert_eq!(read(), wanted);

    // A file that is not there yet.
    let new = dir.path().join("sub/kestrel.toml");
    let profile: ModelProfile = toml::from_str("model = \"ollama/small\"").unwrap();
    HarnessConfig::add_custom_model(&new, "small", profile).unwrap();
    HarnessConfig::set_default_model(&new, "ollama/x").unwrap();
    let cfg = HarnessConfig::load(Some(&new), dir.path()).unwrap();
    assert_eq!(cfg.default_model, "ollama/x");
}

#[test]
fn tools_in_a_list_on_one_line_can_be_changed() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("kestrel.toml");
    let line = "custom_tools = [{ name = \"a\", description = \"d\", command = \"ls\" }]\n";
    std::fs::write(&path, line).unwrap();
    let tool: CustomToolConfig =
        toml::from_str("name = \"b\"\ndescription = \"d\"\ncommand = \"ls\"").unwrap();
    HarnessConfig::add_custom_tool(&path, tool).unwrap();
    assert!(HarnessConfig::remove_custom_tool(&path, "a").unwrap());
    let cfg = HarnessConfig::load(Some(&path), dir.path()).unwrap();
    assert_eq!(cfg.custom_tools.len(), 1);
    assert_eq!(cfg.custom_tools[0].name, "b");
}

#[cfg(unix)]
#[test]
fn private_settings_stay_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("kestrel.toml");
    std::fs::write(&path, SETTINGS).unwrap();
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o600)).unwrap();
    HarnessConfig::set_default_model(&path, "ollama/x").unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

// ---- Sessions and keys ----

#[cfg(unix)]
fn kestrel(home: &Path, ws: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_kestrel"));
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("KESTREL_CREDENTIAL_STORE", "file")
        .current_dir(ws)
        .stdin(std::process::Stdio::null());
    cmd
}

#[cfg(unix)]
#[test]
fn a_failed_run_can_be_resumed() {
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let out = kestrel(home.path(), ws.path())
        .args(["-m", "cmd://exit 3", "run", "build the parser"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    let id = said.split("--resume ").nth(1).expect("a way to go on");
    let id = id.split(' ').next().unwrap();
    let saved = kestrel::session::Session::load(ws.path(), id).unwrap();
    let texts = saved.messages.iter().map(|m| m.text_content());
    assert!(texts.collect::<String>().contains("build the parser"));
}

#[cfg(unix)]
#[test]
fn keys_saved_at_the_same_time_are_all_kept() {
    use std::io::Write;
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let providers = [
        "openai",
        "anthropic",
        "gemini",
        "openrouter",
        "deepseek",
        "nvidia",
    ];
    let running: Vec<_> = providers
        .iter()
        .map(|provider| {
            let mut child = kestrel(home.path(), ws.path())
                .args(["auth", "login", provider, "--no-verify"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let key = format!("dummy-{provider}-123456");
            child
                .stdin
                .take()
                .unwrap()
                .write_all(key.as_bytes())
                .unwrap();
            child
        })
        .collect();
    for mut child in running {
        assert!(child.wait().unwrap().success());
    }
    let out = kestrel(home.path(), ws.path())
        .args(["auth", "list"])
        .output()
        .unwrap();
    let list = String::from_utf8_lossy(&out.stdout);
    let kept = list.lines().filter(|l| l.contains("credentials.json"));
    assert!(kept.count() >= providers.len(), "{list}");
}

// ---- Undo ----

#[test]
fn undo_takes_back_what_commands_changed() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let file = |name: &str| dir.path().join(name);
    let read = |name: &str| std::fs::read_to_string(file(name)).ok();
    for name in ["a.txt", "b.txt", "run.sh"] {
        std::fs::write(file(name), "one\n").unwrap();
    }
    #[cfg(unix)]
    std::fs::set_permissions(file("run.sh"), PermissionsExt::from_mode(0o755)).unwrap();
    let h = idle(dir.path());
    h.checkpoints.begin_turn();
    let edit = json!({ "path": "a.txt", "content": "good work\n" });
    assert!(
        !h.execute_tool("read_file", json!({ "path": "a.txt" }))
            .is_error
    );
    assert!(!h.execute_tool("write_file", edit).is_error);

    h.checkpoints.begin_turn();
    let command = "echo two > b.txt; rm run.sh; mkdir d; echo new > d/c.txt";
    assert!(
        !h.execute_tool("bash", json!({ "command": command }))
            .is_error
    );
    assert_eq!(h.checkpoints.undo_last_turn().unwrap().len(), 3);
    assert_eq!(read("b.txt").unwrap(), "one\n");
    assert_eq!(read("run.sh").unwrap(), "one\n");
    #[cfg(unix)]
    {
        let metadata = std::fs::metadata(file("run.sh")).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o755);
    }
    assert_eq!(read("d/c.txt"), None);
    // The turn before it is not touched until the user asks for that too.
    assert_eq!(read("a.txt").unwrap(), "good work\n");
    h.checkpoints.undo_last_turn().unwrap();
    assert_eq!(read("a.txt").unwrap(), "one\n");
}

#[cfg(unix)]
#[test]
fn undo_says_what_it_cannot_take_back() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
    std::fs::write(dir.path().join("big.bin"), vec![1u8; 2_000_000]).unwrap();
    let h = idle(dir.path());
    h.checkpoints.begin_turn();
    h.execute_tool("bash", json!({ "command": "echo two > a.txt" }));
    h.checkpoints.begin_turn();
    h.execute_tool("bash", json!({ "command": "echo x > big.bin" }));
    let err = h.checkpoints.undo_last_turn().unwrap_err().to_string();
    assert!(err.contains("big.bin"), "{err}");
    let now = || std::fs::read_to_string(dir.path().join("a.txt")).unwrap();
    assert_eq!(now(), "two\n", "an older turn was undone instead");
    h.checkpoints.undo_last_turn().unwrap();
    assert_eq!(now(), "one\n");
}

/// Runs a command that waits for the file `go`, does `meanwhile` as the user, and lets it end.
#[cfg(unix)]
fn while_a_command_runs(h: &AgentHarness, dir: &Path, code: Option<&str>, meanwhile: impl Fn()) {
    let command = "touch started; until [ -e go ]; do sleep 0.02; done; rm started go";
    std::thread::scope(|scope| {
        let running = scope.spawn(|| match code {
            Some(end) => {
                let code = format!("tools.bash({{ command: {command:?} }}); {end}");
                h.execute_tool("code_execute", json!({ "code": code }))
            }
            None => h.execute_tool("bash", json!({ "command": command })),
        });
        while !dir.join("started").exists() {
            assert!(!running.is_finished(), "it ended early");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        meanwhile();
        std::fs::write(dir.join("go"), "").unwrap();
        running.join().unwrap();
    });
}

#[cfg(unix)]
#[test]
fn undo_keeps_what_the_user_wrote_while_a_command_ran() {
    let dir = TempDir::new().unwrap();
    let at = |name: &str| dir.path().join(name);
    let read = |name: &str| std::fs::read_to_string(at(name)).ok();
    std::fs::write(at("a.txt"), "one\n").unwrap();
    std::fs::write(at("edited.txt"), "one\n").unwrap();
    let h = idle(dir.path());
    h.checkpoints.begin_turn();
    h.execute_tool("read_file", json!({ "path": "edited.txt" }));
    write_file(&h, "edited.txt", "by the model\n");
    while_a_command_runs(&h, dir.path(), None, || {
        std::fs::write(at("a.txt"), "mine\n").unwrap();
        std::fs::write(at("edited.txt"), "by the model, and me\n").unwrap();
        std::fs::create_dir(at("d")).unwrap();
        std::fs::write(at("d/notes.md"), "my notes\n").unwrap();
    });

    let undone = h.checkpoints.undo().unwrap();
    assert_eq!(read("a.txt").unwrap(), "one\n");
    assert_eq!(read("edited.txt").unwrap(), "one\n");
    assert_eq!(read("d/notes.md"), None);
    // They are named, and there are copies, also for after a restart.
    assert_eq!(undone.during_commands.len(), 3, "{undone:?}");
    let note = undone.note().unwrap();
    assert!(
        note.contains("notes.md") && note.contains("/redo"),
        "{note}"
    );
    let copies = undone.copies.unwrap();
    let copy = |name: &str| std::fs::read_to_string(copies.join(name)).unwrap();
    assert_eq!(copy("a.txt"), "mine\n");
    assert_eq!(copy("d/notes.md"), "my notes\n");

    // What changed since is left alone, and the rest comes back.
    std::fs::write(at("a.txt"), "newer\n").unwrap();
    let err = h.checkpoints.redo().unwrap_err().to_string();
    assert!(err.contains("a.txt") && !err.contains("notes.md"), "{err}");
    assert_eq!(read("a.txt").unwrap(), "newer\n");
    assert_eq!(read("edited.txt").unwrap(), "by the model, and me\n");
    assert_eq!(read("d/notes.md").unwrap(), "my notes\n");
    std::fs::write(at("a.txt"), "one\n").unwrap();
    assert_eq!(h.checkpoints.redo().unwrap().len(), 1);
    assert_eq!(read("a.txt").unwrap(), "mine\n");
    assert!(h.checkpoints.redo().unwrap().is_empty());

    // Undo works again after a redo.
    h.checkpoints.undo().unwrap();
    h.checkpoints.undo().unwrap();
    assert_eq!(read("a.txt").unwrap(), "one\n");
    assert_eq!(read("d/notes.md"), None);
}

#[cfg(unix)]
#[test]
fn a_script_that_fails_does_not_lose_what_the_user_wrote_meanwhile() {
    let dir = TempDir::new().unwrap();
    let h = idle(dir.path());
    h.checkpoints.begin_turn();
    while_a_command_runs(&h, dir.path(), Some("throw new Error('no');"), || {
        std::fs::write(dir.path().join("notes.md"), "my notes\n").unwrap();
    });
    assert!(
        !dir.path().join("notes.md").exists(),
        "it was not rolled back"
    );
    let undone = dir.path().join(".kestrel/undone");
    let mut copies = std::fs::read_dir(undone).unwrap().flatten();
    let copy = copies.find(|e| e.path().is_dir()).unwrap().path();
    let kept = std::fs::read_to_string(copy.join("notes.md")).unwrap();
    assert_eq!(kept, "my notes\n");
}

#[cfg(unix)]
#[test]
fn undo_and_redo_work_after_a_restart() {
    let (dir, private) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).ok();
    std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
    let start = || {
        let write = |name: &str, content: &str| {
            let args = json!({ "path": name, "content": content });
            call("write_file", args)
        };
        let client = client(200_000, move |n, _| {
            Ok(match n {
                1 => write("a.txt", "two\n"),
                3 => call(
                    "bash",
                    json!({ "command": "echo three > a.txt; echo x > new.txt" }),
                ),
                _ => Message::assistant_text("done"),
            })
        });
        let mut h = harness(dir.path(), client);
        h.undo_dir = Some(private.path().join("undo"));
        h
    };
    let mut h = start();
    h.run_prompt("first", Vec::new(), &Quiet::default())
        .unwrap();
    h.run_prompt("second", Vec::new(), &Quiet::default())
        .unwrap();
    h.session.save().unwrap();
    let id = h.session.id.clone();
    drop(h);
    let go_on = || {
        let mut h = start();
        h.resume(kestrel::session::Session::load(dir.path(), &id).unwrap());
        assert!(h.notes.is_empty(), "{:?}", h.notes);
        h
    };

    let mut h = go_on();
    let undone = h.undo().unwrap();
    assert_eq!(undone.restored.len(), 2);
    assert!(undone.note().is_some(), "a command changed them");
    assert_eq!(
        (read("a.txt"), read("new.txt")),
        (Some("two\n".into()), None)
    );
    drop(h);
    let mut h = go_on();
    assert_eq!(h.redo().unwrap().len(), 2);
    assert_eq!(read("a.txt").unwrap(), "three\n");
    drop(h);
    let mut h = go_on();
    h.undo().unwrap();
    // What the user does while Kestrel is closed is safe too.
    drop(h);
    std::fs::write(dir.path().join("a.txt"), "mine\n").unwrap();
    let mut h = go_on();
    let err = h.undo().unwrap_err().to_string();
    assert!(err.contains("changed after this turn"), "{err}");
    assert_eq!(read("a.txt").unwrap(), "mine\n");
    drop(h);
    let mut h = go_on();
    h.undo().unwrap();
    assert_eq!(read("a.txt").unwrap(), "one\n");
    drop(h);
    assert!(go_on().undo().unwrap().restored.is_empty());

    // Another session has changes of its own.
    let mut h = start();
    h.run_prompt("first", Vec::new(), &Quiet::default())
        .unwrap();
    h.change_session(&id).unwrap();
    assert!(h.undo().unwrap().restored.is_empty());
    assert_eq!(read("a.txt").unwrap(), "two\n");
}

/// A command can put a link where a copy was, to a file that commands cannot read.
#[cfg(unix)]
#[test]
fn redo_does_not_read_through_links() {
    let (dir, elsewhere) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let secret = elsewhere.path().join("key");
    std::fs::write(&secret, "secret").unwrap();
    std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
    let h = idle(dir.path());
    h.checkpoints.begin_turn();
    h.execute_tool("bash", json!({ "command": "echo two > a.txt" }));
    let copy = h.checkpoints.undo().unwrap().copies.unwrap().join("a.txt");
    std::fs::remove_file(&copy).unwrap();
    std::os::unix::fs::symlink(&secret, &copy).unwrap();
    let err = h.checkpoints.redo().unwrap_err().to_string();
    assert!(err.contains("link"), "{err}");
    let now = std::fs::read_to_string(dir.path().join("a.txt")).unwrap();
    assert_eq!(now, "one\n");
}

#[test]
fn undo_leaves_a_file_alone_if_it_cannot_keep_a_copy() {
    let dir = TempDir::new().unwrap();
    let elsewhere = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
    let h = idle(dir.path());
    h.checkpoints.begin_turn();
    h.execute_tool("bash", json!({ "command": "echo two > a.txt" }));
    std::fs::create_dir_all(dir.path().join(".kestrel")).unwrap();
    let place = dir.path().join(".kestrel/undone");
    std::os::unix::fs::symlink(elsewhere.path(), &place).unwrap();
    let err = h.checkpoints.undo().unwrap_err().to_string();
    assert!(err.contains("could not be kept"), "{err}");
    let read = || std::fs::read_to_string(dir.path().join("a.txt")).unwrap();
    assert_eq!(read(), "two\n");
    assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    std::fs::remove_file(&place).unwrap();
    h.checkpoints.undo().unwrap();
    assert_eq!(read(), "one\n");
}

#[test]
fn redo_brings_back_what_the_model_wrote() {
    let dir = TempDir::new().unwrap();
    let at = |name: &str| dir.path().join(name);
    std::fs::write(at("a.txt"), "one\n").unwrap();
    let h = idle(dir.path());
    h.checkpoints.begin_turn();
    write_file(&h, "a.txt", "two\n");
    write_file(&h, "b.txt", "new\n");
    let undone = h.checkpoints.undo().unwrap();
    assert!(
        undone.note().is_none(),
        "nobody else can have written these"
    );
    assert!(!at("b.txt").exists());
    assert_eq!(h.checkpoints.redo().unwrap().len(), 2);
    assert_eq!(std::fs::read_to_string(at("a.txt")).unwrap(), "two\n");
    assert_eq!(std::fs::read_to_string(at("b.txt")).unwrap(), "new\n");
    // New work ends the chance to redo.
    h.checkpoints.undo().unwrap();
    h.checkpoints.begin_turn();
    write_file(&h, "c.txt", "later\n");
    assert!(h.checkpoints.redo().unwrap().is_empty());
}

// ---- Output that is too long ----

#[cfg(unix)]
#[test]
fn long_output_stays_within_reach() {
    let dir = TempDir::new().unwrap();
    let h = idle(dir.path());
    let command = "i=0; while [ $i -lt 3000 ]; do i=$((i+1)); echo line $i of the log; done";
    let out = h.execute_tool("bash", json!({ "command": command }));
    assert!(!out.content.contains("line 1200 of"), "{}", out.content);
    assert!(
        out.content.contains("truncated 2600 lines"),
        "{}",
        out.content
    );
    let place = out.content.split("lines are in ").nth(1).unwrap();
    let place = place.split(". Search").next().unwrap();
    let args = json!({ "path": place, "start_line": 1200, "end_line": 1200 });
    let part = h.execute_tool("read_file", args);
    assert!(
        part.content.contains("line 1200 of the log"),
        "{}",
        part.content
    );
    let args = json!({ "path": place, "pattern": "line 1201 of" });
    let found = h.execute_tool("grep_search", args);
    assert!(
        found.content.contains("line 1201 of the log"),
        "{}",
        found.content
    );
    // Short output is not saved.
    h.execute_tool("bash", json!({ "command": "echo hi" }));
    let files = std::fs::read_dir(dir.path().join(".kestrel/output")).unwrap();
    assert_eq!(files.count(), 2, "the output and .gitignore");
}

#[cfg(unix)]
#[test]
fn saved_output_does_not_hold_the_keys_of_the_project() {
    let dir = TempDir::new().unwrap();
    let key = "sk-test-0123456789abcdefghij";
    std::fs::write(dir.path().join(".env"), format!("MY_API_KEY={key}\n")).unwrap();
    let h = idle(dir.path());
    let command = "i=0; while [ $i -lt 900 ]; do i=$((i+1)); cat .env; done";
    h.execute_tool("bash", json!({ "command": command }));
    let files = std::fs::read_dir(dir.path().join(".kestrel/output")).unwrap();
    let file = files.flatten().find(|e| e.file_name() != ".gitignore");
    let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
    assert!(text.lines().count() >= 900 && !text.contains(key));
}

#[test]
fn a_long_file_says_which_lines_are_missing() {
    let dir = TempDir::new().unwrap();
    let line = |n: usize| format!("{n} {}", "x".repeat(86));
    let text: Vec<_> = (1..=450).map(line).collect();
    std::fs::write(dir.path().join("a.txt"), text.join("\n")).unwrap();
    let h = idle(dir.path());
    let out = h
        .execute_tool("read_file", json!({ "path": "a.txt" }))
        .content;
    let gap = out.split("[... lines ").nth(1).unwrap();
    let mut words = gap.split(' ');
    let from: usize = words.next().unwrap().parse().unwrap();
    let to: usize = words.nth(1).unwrap().parse().unwrap();
    let shown = |n: usize| out.contains(&format!("| {}", line(n)));
    assert!(
        shown(from - 1) && !shown(from) && !shown(to) && shown(to + 1),
        "{gap}"
    );
    assert!((1..=450).all(|n| shown(n) != (from..=to).contains(&n)));
    let args = json!({ "path": "a.txt", "start_line": from, "end_line": to });
    let rest = h.execute_tool("read_file", args).content;
    assert!((from..=to).all(|n| rest.contains(&format!("| {}", line(n)))));
}

/// Longer than file systems are behind the clock.
#[cfg(unix)]
fn a_moment() {
    std::thread::sleep(std::time::Duration::from_millis(60));
}

#[cfg(unix)]
#[test]
fn undo_never_deletes_files_that_were_there_before() {
    let dir = TempDir::new().unwrap();
    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).ok();
    let set_up = || {
        std::fs::write(dir.path().join(".gitignore"), "notes.txt\n*.db\n").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "mine").unwrap();
        std::fs::write(dir.path().join("rows.db"), "rows").unwrap();
        a_moment();
    };
    set_up();
    let h = idle(dir.path());
    h.checkpoints.begin_turn();
    let command = "echo x > .gitignore; echo more >> notes.txt; mv rows.db rows.txt; echo > new";
    h.execute_tool("bash", json!({ "command": command }));
    let err = h.checkpoints.undo_last_turn().unwrap_err().to_string();
    assert!(
        err.contains("notes.txt") && err.contains("rows.txt"),
        "{err}"
    );
    assert_eq!(read("notes.txt").unwrap(), "minemore\n");
    assert_eq!(read("rows.txt").unwrap(), "rows");
    assert_eq!(read(".gitignore").unwrap(), "notes.txt\n*.db\n");
    assert_eq!(read("new"), None);

    // The same when a script fails, which undoes its changes without being asked.
    set_up();
    let code = r#"tools.bash({ command: "echo x > .gitignore" }); throw new Error("no");"#;
    assert!(h.execute_code(json!({ "code": code })).is_error);
    assert_eq!(read("notes.txt").unwrap(), "mine");
    assert_eq!(read(".gitignore").unwrap(), "notes.txt\n*.db\n");
}

#[cfg(unix)]
#[test]
fn undo_mentions_ignored_files_instead_of_undoing_an_older_turn() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join(".gitignore"), "*.db\n").unwrap();
    std::fs::write(dir.path().join("rows.db"), "rows").unwrap();
    let h = idle(dir.path());
    h.checkpoints.begin_turn();
    let edit = json!({ "path": "good.txt", "content": "good work" });
    assert!(!h.execute_tool("write_file", edit).is_error);
    h.checkpoints.begin_turn();
    h.execute_tool("bash", json!({ "command": "rm rows.db" }));
    let err = h.checkpoints.undo_last_turn().unwrap_err().to_string();
    assert!(err.contains("rows.db"), "{err}");
    assert!(dir.path().join("good.txt").exists());
    // Commands that change nothing are not in the way.
    h.checkpoints.begin_turn();
    h.execute_tool("bash", json!({ "command": "cat good.txt" }));
    assert_eq!(h.checkpoints.undo_last_turn().unwrap().len(), 1);
    assert!(!dir.path().join("good.txt").exists());
}

#[cfg(unix)]
#[test]
fn undo_does_not_follow_links_that_a_command_made() {
    let (dir, outside) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let at = |name: &str| dir.path().join(name);
    let theirs = outside.path().join("a.txt");
    let place = outside.path().display();
    let set_up = || {
        let _ = std::fs::remove_file(at("a.txt"));
        let _ = std::fs::remove_file(at("sub"));
        std::fs::create_dir_all(at("sub")).unwrap();
        for file in [at("a.txt"), at("sub/a.txt"), at("sub/b.txt")] {
            std::fs::write(file, "from the project").unwrap();
        }
        std::fs::write(&theirs, "outside").unwrap();
    };
    let still_safe = || {
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "outside");
        assert!(!outside.path().join("b.txt").exists());
    };

    // The file itself.
    let swap = format!("rm a.txt; ln -s '{place}/a.txt' a.txt");
    set_up();
    let h = idle(dir.path());
    h.checkpoints.begin_turn();
    h.execute_tool("bash", json!({ "command": swap }));
    h.checkpoints.undo_last_turn().unwrap();
    still_safe();
    assert!(!at("a.txt").is_symlink());
    assert_eq!(
        std::fs::read_to_string(at("a.txt")).unwrap(),
        "from the project"
    );

    // Its folder, which is left as it is.
    set_up();
    h.checkpoints.begin_turn();
    let folder = format!("rm -r sub; ln -s '{place}' sub");
    h.execute_tool("bash", json!({ "command": folder }));
    let err = h.checkpoints.undo_last_turn().unwrap_err().to_string();
    assert!(err.contains("link to another place"), "{err}");
    still_safe();

    // A file that a tool edited, in a script that fails.
    for (file, swap) in [("a.txt", &swap), ("sub/a.txt", &folder)] {
        set_up();
        h.execute_tool("read_file", json!({ "path": file }));
        let code = format!(
            "tools.write_file({{ path: {file:?}, content: 'x' }}); tools.bash({{ command: {swap:?} }}); throw new Error('no');"
        );
        assert!(h.execute_code(json!({ "code": code })).is_error);
        still_safe();
    }
}

#[cfg(unix)]
#[test]
fn a_failed_script_takes_back_what_its_commands_changed() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
    let h = idle(dir.path());
    let code = r#"tools.bash({ command: "echo two > a.txt" }); throw new Error("no");"#;
    assert!(h.execute_code(json!({ "code": code })).is_error);
    let now = std::fs::read_to_string(dir.path().join("a.txt")).unwrap();
    assert_eq!(now, "one\n");
}

// ---- Search ----

#[test]
fn search_finds_common_patterns_and_mentions_dotfiles() {
    let dir = TempDir::new().unwrap();
    let write = |name: &str| {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "needle\n").unwrap();
    };
    for name in [
        "top.ts",
        "src/a.ts",
        "src/deep/b.tsx",
        "src/c.rs",
        "app/[id]/page.tsx",
        ".github/workflows/ci.yml",
    ] {
        write(name);
    }
    let h = idle(dir.path());
    let run = |tool: &str, args: Value| h.execute_tool(tool, args).content;
    let glob = |pattern: &str| run("glob_files", json!({ "pattern": pattern }));
    let grep = |include: &str| {
        run(
            "grep_search",
            json!({ "pattern": "needle", "include": include }),
        )
    };

    assert_eq!(glob("**/*.{ts,tsx}").lines().count(), 4);
    assert_eq!(glob("src/**/*.{ts,rs}"), "src/a.ts\nsrc/c.rs");
    assert_eq!(glob("app/[id]/page.tsx"), "app/[id]/page.tsx");
    assert_eq!(glob(".github/workflows/*.yml"), ".github/workflows/ci.yml");
    assert!(glob("**/*.yml").contains("include_hidden"));
    let all = json!({ "pattern": "**/*.yml", "include_hidden": true });
    assert_eq!(run("glob_files", all), ".github/workflows/ci.yml");
    assert!(!glob("**/*.nothing").contains("include_hidden"));

    assert_eq!(grep("*.{ts,tsx}").lines().count(), 4);
    assert_eq!(grep("src/**/*.rs"), "src/c.rs:1: needle");
    assert!(grep("*.yml").contains("include_hidden"));
    let below = json!({ "pattern": "needle", "path": "src", "include": "deep/*" });
    assert_eq!(run("grep_search", below), "src/deep/b.tsx:1: needle");
    let named = json!({ "pattern": "needle", "path": ".github" });
    assert!(run("grep_search", named).contains("ci.yml:1"));
}

// ---- Results that the model has not seen yet ----

fn many_results(size: usize, window: usize) -> (Vec<String>, usize) {
    let dir = TempDir::new().unwrap();
    for i in 0..10 {
        let line = format!("file {i} {}\n", "x".repeat(60));
        let text = line.repeat(size / line.len()) + &format!("THE END OF {i}");
        std::fs::write(dir.path().join(format!("{i}.txt")), text).unwrap();
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let model = client(window, move |_, request| {
        let messages = &request.messages;
        if messages[0]
            .text_content()
            .contains("Summarize the following")
        {
            return Ok(Message::assistant_text("SUMMARY"));
        }
        let results: Vec<String> = messages
            .iter()
            .flat_map(|m| &m.parts)
            .filter_map(|part| match part {
                ContentPart::ToolResult(res) => Some(res.content.clone()),
                _ => None,
            })
            .collect();
        if !results.is_empty() {
            *log.lock().unwrap() = results;
            return Ok(Message::assistant_text("done"));
        }
        let mut reply = Message::assistant_text("");
        reply.parts = (0..10)
            .map(|i| {
                ContentPart::ToolCall(ToolCall {
                    id: format!("call_{i}"),
                    name: "read_file".into(),
                    arguments: json!({ "path": format!("{i}.txt") }),
                    thought_signature: None,
                })
            })
            .collect();
        Ok(reply)
    });
    let mut h = harness(dir.path(), model);
    h.config.compact_at_tokens = Some(window / 2);
    for _ in 0..8 {
        h.session
            .messages
            .push(Message::user("before ".repeat(200)));
        h.session.messages.push(Message::assistant_text("fine"));
    }
    let sink = kestrel::agent::CollectingEventSink::default();
    h.run_prompt("read them all", Vec::new(), &sink).unwrap();
    let results = seen.lock().unwrap().clone();
    (results, h.context_tokens())
}

#[test]
fn compaction_keeps_results_that_the_model_has_not_seen() {
    let (results, _) = many_results(8_000, 40_000);
    assert_eq!(results.len(), 10);
    for (i, result) in results.iter().enumerate() {
        assert!(result.contains(&format!("THE END OF {i}")));
        assert!(!result.contains("shortened"), "{i} was shortened");
    }
}

#[test]
fn results_that_cannot_fit_are_shortened_evenly() {
    let (results, tokens) = many_results(20_000, 32_000);
    assert_eq!(results.len(), 10);
    assert!(tokens < 32_000, "{tokens}");
    for result in results {
        assert!(result.contains("shortened to fit"));
        assert!(result.len() > 2_000);
    }
}

// ---- Errors of the provider ----

#[test]
fn the_error_of_the_users_own_model_is_shown() {
    let limited = client(200_000, |_, _| {
        Err(LlmError::RateLimited {
            message: "slow down".into(),
            retry_after_ms: Some(30_000),
        })
    });
    let bad_key = client(200_000, |_, _| {
        Err(LlmError::HttpStatus {
            status: 401,
            body: "bad key".into(),
        })
    });
    let small = client(100, |_, _| panic!("this cannot fit"));
    let router = ModelRouter::new(limited).with_fallbacks(vec![small, bad_key]);
    let request = CompletionRequest::new("m", vec![Message::user("word ".repeat(1_000))]);
    let err = router
        .complete_for_role(ModelRole::Executor, &request, false, None)
        .unwrap_err();
    let LlmError::RateLimited {
        message,
        retry_after_ms: Some(30_000),
    } = err
    else {
        panic!("{err}");
    };
    assert!(message.starts_with("slow down"));
    assert!(
        message.contains("too long") && message.contains("bad key"),
        "{message}"
    );
}

#[test]
fn subagents_use_the_fallback_models_too() {
    let dir = TempDir::new().unwrap();
    let main = client(200_000, |_, _| {
        Err(LlmError::HttpStatus {
            status: 500,
            body: "down".into(),
        })
    });
    let other = client(200_000, |_, _| {
        Ok(Message::assistant_text("FROM THE FALLBACK"))
    });
    let policy = WorkspacePolicy::new(dir.path().into(), PermissionMode::WorkspaceWrite).unwrap();
    let router = ModelRouter::new(main).with_fallbacks(vec![other]);
    let h = AgentHarness::with_router(router, policy, AgentConfig::default());
    let out = h.execute_tool("subagent", json!({ "prompt": "look around" }));
    assert!(out.content.contains("FROM THE FALLBACK"), "{}", out.content);
}

// ---- Checks ----

#[cfg(unix)]
#[test]
fn errors_in_tests_are_found() {
    let dir = TempDir::new().unwrap();
    let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::create_dir(dir.path().join("tests")).unwrap();
    write(
        "Cargo.toml",
        "[package]\nname = \"t\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write("src/lib.rs", "pub fn one() -> i32 { 1 }\n");
    write(
        "tests/it.rs",
        "#[test]\nfn t() { let _: String = t::one(); }\n",
    );
    let policy = WorkspacePolicy::new(dir.path().into(), PermissionMode::WorkspaceWrite).unwrap();
    let root = policy.canonical_root.clone();
    let checks = kestrel::verify::checks_for(&root, &[root.join("tests/it.rs")]);
    let (ran, problem) = kestrel::verify::first_failure(&policy, &checks);
    assert_eq!(ran, 1);
    assert!(problem.unwrap().contains("mismatched types"));
}

#[cfg(unix)]
#[test]
fn errors_in_color_are_found_too() {
    let dir = TempDir::new().unwrap();
    let policy = WorkspacePolicy::new(dir.path().into(), PermissionMode::WorkspaceWrite).unwrap();
    let check = kestrel::verify::Check {
        command: "printf '\\033[1msrc/a.rs:2:3\\033[0m: \\033[1m\\033[91merror[E0308]\\033[0m: mismatched types\\n'; exit 1"
.into(),
        dir: policy.canonical_root.clone(),
    };
    let (_, problem) = kestrel::verify::first_failure(&policy, &[check]);
    let problem = problem.expect("the error is found");
    assert!(
        problem.contains("error[E0308]: mismatched types"),
        "{problem}"
    );
    assert!(!problem
        .split('\n')
        .skip(1)
        .any(|line| line.contains('\x1b')));
}

#[test]
fn a_config_that_only_refers_to_others_is_not_taken_for_a_check() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("node_modules/typescript")).unwrap();
    std::fs::write(
        root.join("tsconfig.json"),
        "{\n  // the parts\n  \"files\": [],\n  \"references\": [{ \"path\": \"./tsconfig.app.json\" }, { \"path\": \"./tsconfig.node.json\" }]\n}",
    )
    .unwrap();
    let checks = kestrel::verify::checks_for(root, &[root.join("src/a.ts")]);
    assert_eq!(checks.len(), 2);
    assert!(checks[0].command.ends_with("-p './tsconfig.app.json'"));
    assert!(!kestrel::verify::covers(
        "npx tsc --noEmit",
        root,
        &root.join("src/a.ts")
    ));
}

#[test]
fn a_command_only_counts_for_the_code_it_looked_at() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("sub/src")).unwrap();
    for name in ["Cargo.toml", "sub/Cargo.toml", "tsconfig.json", "go.mod"] {
        std::fs::write(root.join(name), "").unwrap();
    }
    let covers =
        |command: &str, file: &str| kestrel::verify::covers(command, root, &root.join(file));
    for (command, file) in [
        ("cargo test", "src/a.rs"),
        ("cargo test parser", "src/a.rs"),
        ("cargo clippy --all-targets", "src/a.rs"),
        ("cargo test --workspace", "sub/src/a.rs"),
        ("cd sub && cargo test", "sub/src/a.rs"),
        ("go test ./...", "a.go"),
        ("npx tsc --noEmit", "a.ts"),
        ("npm run typecheck", "a.ts"),
    ] {
        assert!(covers(command, file), "{command} {file}");
    }
    for (command, file) in [
        ("cargo check", "src/a.rs"),
        ("cargo test --lib", "src/a.rs"),
        ("cargo test -p sub", "src/a.rs"),
        ("cargo test", "sub/src/a.rs"),
        ("cargo test || true", "src/a.rs"),
        ("cargo test", "a.ts"),
        ("go build ./...", "a.go"),
        ("npm test", "a.ts"),
        ("pytest", "a.ts"),
        ("make clean", "src/a.rs"),
    ] {
        assert!(!covers(command, file), "{command} {file}");
    }
}

#[cfg(unix)]
#[test]
fn the_users_own_check_does_not_run_twice() {
    let dir = TempDir::new().unwrap();
    let check = "echo ran >> .git/ran";
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    let model = client(200_000, move |count, _| {
        let call = |name: &str, arguments: Value| {
            let mut reply = Message::assistant_text("");
            reply.parts = vec![ContentPart::ToolCall(ToolCall {
                id: format!("call_{count}"),
                name: name.into(),
                arguments,
                thought_signature: None,
            })];
            reply
        };
        Ok(match count {
            1 => call("write_file", json!({ "path": "a.js", "content": "1" })),
            2 => call("bash", json!({ "command": check })),
            _ => Message::assistant_text("done"),
        })
    });
    let mut h = harness(dir.path(), model);
    h.config.verify = true;
    h.config.verify_command = Some(check.into());
    let sink = kestrel::agent::CollectingEventSink::default();
    h.run_prompt("write it", Vec::new(), &sink).unwrap();
    let ran = std::fs::read_to_string(dir.path().join(".git/ran")).unwrap();
    assert_eq!(ran.lines().count(), 1);
}

// ---- Undo, when something is in the way ----

fn write_file(h: &AgentHarness, path: &str, content: &str) {
    let out = h.execute_tool("write_file", json!({ "path": path, "content": content }));
    assert!(!out.is_error, "{}", out.content);
}

#[test]
fn undo_does_not_overwrite_what_the_user_wrote_later() {
    let dir = TempDir::new().unwrap();
    let at = |name: &str| dir.path().join(name);
    let read = |name: &str| std::fs::read_to_string(at(name)).ok();
    for name in ["a.txt", "b.txt", "gone.txt"] {
        std::fs::write(at(name), "one\n").unwrap();
    }
    let h = idle(dir.path());
    h.checkpoints.begin_turn();
    write_file(&h, "b.txt", "earlier turn\n");
    h.checkpoints.begin_turn();
    for name in ["a.txt", "b.txt", "gone.txt", "new.txt"] {
        write_file(&h, name, "two\n");
    }
    std::fs::write(at("a.txt"), "mine\n").unwrap();
    std::fs::write(at("new.txt"), "mine too\n").unwrap();
    std::fs::remove_file(at("gone.txt")).unwrap();
    let err = h.checkpoints.undo_last_turn().unwrap_err().to_string();
    assert!(err.contains("a.txt") && err.contains("new.txt"), "{err}");
    assert!(!err.contains("b.txt"), "{err}");
    assert_eq!(read("a.txt").unwrap(), "mine\n");
    assert_eq!(read("new.txt").unwrap(), "mine too\n");
    assert_eq!(read("gone.txt").unwrap(), "one\n");
    assert_eq!(read("b.txt").unwrap(), "earlier turn\n");

    // What changed again since the question is not overwritten either.
    std::fs::write(at("a.txt"), "mine, more\n").unwrap();
    let err = h.checkpoints.undo_last_turn().unwrap_err().to_string();
    assert!(err.contains("a.txt") && !err.contains("new.txt"), "{err}");
    assert_eq!(read("a.txt").unwrap(), "mine, more\n");
    assert_eq!(read("new.txt"), None);
    assert_eq!(h.checkpoints.undo_last_turn().unwrap().len(), 1);
    assert_eq!(read("a.txt").unwrap(), "one\n");
    // And then the turn before.
    assert_eq!(h.checkpoints.undo_last_turn().unwrap().len(), 1);
    assert_eq!(read("b.txt").unwrap(), "one\n");
}

#[test]
fn a_failed_undo_can_be_tried_again() {
    let dir = TempDir::new().unwrap();
    let at = |name: &str| dir.path().join(name);
    std::fs::write(at("a.txt"), "precious\n").unwrap();
    std::fs::write(at("b.txt"), "one\n").unwrap();
    let h = idle(dir.path());
    h.checkpoints.begin_turn();
    write_file(&h, "a.txt", "two\n");
    write_file(&h, "b.txt", "two\n");
    std::fs::remove_file(at("a.txt")).unwrap();
    std::fs::create_dir(at("a.txt")).unwrap();
    assert!(h.checkpoints.undo_last_turn().is_err());
    assert_eq!(std::fs::read_to_string(at("b.txt")).unwrap(), "one\n");
    std::fs::remove_dir(at("a.txt")).unwrap();
    assert_eq!(h.checkpoints.undo_last_turn().unwrap().len(), 1);
    assert_eq!(std::fs::read_to_string(at("a.txt")).unwrap(), "precious\n");
}

#[cfg(unix)]
#[test]
fn what_hooks_and_commands_do_to_files_is_not_taken_for_the_users_work() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
    let step = json!({ "path": "a.txt", "content": "two\n" });
    let model = client(200_000, move |n, _| {
        Ok(match n {
            1 => call("write_file", step.clone()),
            2 => call("bash", json!({ "command": "echo command >> a.txt" })),
            _ => Message::assistant_text("done"),
        })
    });
    let mut h = harness(dir.path(), model);
    let hook = |event: &str| {
        let text = format!("event = \"{event}\"\ncommand = \"echo {event} >> a.txt\"");
        toml::from_str(&text).unwrap()
    };
    let hooks = vec![hook("PostToolUse"), hook("TurnFinished")];
    h.hooks = Arc::new(kestrel::hooks::HookRunner::new(hooks, Vec::new()));
    h.run_prompt("go", Vec::new(), &Quiet::default()).unwrap();
    let read = || std::fs::read_to_string(dir.path().join("a.txt")).unwrap();
    assert_eq!(
        read(),
        "two\nPostToolUse\ncommand\nPostToolUse\nTurnFinished\n"
    );
    assert_eq!(h.checkpoints.undo_last_turn().unwrap().len(), 1);
    assert_eq!(read(), "one\n");
}

// ---- Conversations ----

fn call(name: &str, arguments: Value) -> Message {
    Message {
        role: Role::Assistant,
        parts: vec![ContentPart::ToolCall(ToolCall {
            id: format!("call-{name}"),
            name: name.into(),
            arguments,
            thought_signature: None,
        })],
    }
}

/// A program that is killed in the middle of a turn, as when its terminal is closed.
#[cfg(unix)]
#[test]
fn a_turn_that_is_cut_short_is_not_lost() {
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    for signal in ["HUP", "TERM", "KILL"] {
        let mut child = kestrel(home.path(), ws.path())
            .args([
                "-m",
                "cmd://touch asked; sleep 30",
                "run",
                &format!("task {signal}"),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let asked = ws.path().join("asked");
        let start = std::time::Instant::now();
        while !asked.exists() {
            assert!(start.elapsed().as_secs() < 30, "the model was not asked");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::fs::remove_file(&asked).unwrap();
        let kill = std::process::Command::new("kill")
            .args([format!("-{signal}"), child.id().to_string()])
            .status();
        assert!(kill.unwrap().success());
        child.wait().unwrap();
        let saved = kestrel::session::Session::latest(ws.path())
            .unwrap()
            .unwrap();
        let text: String = saved.messages.iter().map(|m| m.text_content()).collect();
        assert!(text.contains(&format!("task {signal}")), "{signal}: {text}");
    }
}

#[test]
fn each_step_is_saved_and_can_be_gone_on_from() {
    let dir = TempDir::new().unwrap();
    let place = dir.path().to_path_buf();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let notes = seen.clone();
    let model = client(200_000, move |n, _| {
        let saved = kestrel::session::Session::latest(&place).unwrap();
        notes
            .lock()
            .unwrap()
            .push(saved.map_or(0, |s| s.messages.len()));
        Ok(match n {
            1 | 2 => call("list_dir", json!({ "path": "." })),
            _ => Message::assistant_text("done"),
        })
    });
    let mut h = harness(dir.path(), model.clone());
    h.run_prompt("go", Vec::new(), &Quiet::default()).unwrap();
    assert_eq!(*seen.lock().unwrap(), [0, 0, 0], "only if it is wanted");
    seen.lock().unwrap().clear();
    let model = {
        let (place, notes) = (dir.path().to_path_buf(), seen.clone());
        client(200_000, move |n, _| {
            let saved = kestrel::session::Session::latest(&place).unwrap().unwrap();
            notes.lock().unwrap().push(saved.messages.len());
            Ok(match n {
                1 | 2 => call("list_dir", json!({ "path": "." })),
                _ => Message::assistant_text("done"),
            })
        })
    };
    let mut h = harness(dir.path(), model);
    h.save_each_step = true;
    h.run_prompt("go", Vec::new(), &Quiet::default()).unwrap();
    // The instructions and the prompt, and then a call and its result more each time.
    assert_eq!(*seen.lock().unwrap(), [2, 4, 6]);
}

#[test]
fn a_session_that_ended_during_a_call_is_mended() {
    let dir = TempDir::new().unwrap();
    let mut two = call("bash", json!({ "command": "make" }));
    two.parts.extend(call("list_dir", json!({})).parts);
    let mut earlier = idle(dir.path()).session;
    earlier.messages = vec![
        Message::system("s"),
        Message::user("go"),
        two,
        Message::tool_result("call-bash", "bash", "ok", false),
        Message {
            role: Role::User,
            parts: vec![ContentPart::Image {
                media_type: "image/png".into(),
                data_base64: "aGVsbG8=".into(),
            }],
        },
        call("bash", json!({ "command": "make install" })),
    ];
    let model = client(200_000, |_, request| {
        let mut open = Vec::new();
        for message in &request.messages {
            if message.role != Role::Tool {
                assert!(open.is_empty(), "no result for {open:?}");
            }
            for part in &message.parts {
                match part {
                    ContentPart::ToolCall(call) => open.push(call.id.clone()),
                    ContentPart::ToolResult(result) => open.retain(|id| *id != result.tool_call_id),
                    ContentPart::Image { .. } => panic!("the damaged image is still there"),
                    _ => {}
                }
            }
        }
        Ok(Message::assistant_text("done"))
    });
    let mut h = harness(dir.path(), model);
    h.resume(earlier);
    h.run_prompt("go on", Vec::new(), &Quiet::default())
        .unwrap();
    let results = h.session.messages.iter().flat_map(|m| &m.parts);
    let texts: Vec<_> = results
        .filter_map(|p| match p {
            ContentPart::ToolResult(result) => Some(result.content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts.len(), 3);
    assert_eq!(texts[0], "ok");
    assert!(texts[2].contains("was closed before"), "{texts:?}");
}

#[test]
fn a_damaged_image_does_not_get_into_the_conversation() {
    let dir = TempDir::new().unwrap();
    let at = |name: &str| dir.path().join(name);
    std::fs::write(at("cut.png"), b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0").unwrap();
    std::fs::write(
        at("lfs.png"),
        "version https://git-lfs.github.com/spec/v1\n",
    )
    .unwrap();
    let h = idle(dir.path());
    let out = h.execute_tool("read_file", json!({ "path": "cut.png" }));
    assert!(
        out.is_error && out.extra_parts.is_empty(),
        "{}",
        out.content
    );
    assert!(out.content.contains("damaged"), "{}", out.content);
    let out = h.execute_tool("read_file", json!({ "path": "lfs.png" }));
    assert!(!out.is_error && out.extra_parts.is_empty());
    assert!(out.content.contains("git-lfs"), "{}", out.content);
}

/// Enough to be worth a summary.
fn fill(h: &mut AgentHarness, messages: usize, chars: usize) {
    h.session.messages.push(Message::system("s"));
    for n in 0..messages {
        let text = format!("message {n} {}", "word ".repeat(chars / 5));
        h.session.messages.push(match n % 2 {
            0 => Message::user(text),
            _ => Message::assistant_text(text),
        });
    }
}

fn overloaded() -> LlmError {
    LlmError::HttpStatus {
        status: 503,
        body: "overloaded".into(),
    }
}

fn is_summary_request(request: &CompletionRequest) -> bool {
    request.messages[0]
        .text_content()
        .starts_with("Summarize the following")
}

#[test]
fn a_conversation_is_only_replaced_by_a_real_summary() {
    let dir = TempDir::new().unwrap();
    let make = |retries: usize, answer: fn(usize) -> Result<Message, LlmError>| {
        let mut h = harness(dir.path(), client(200_000, move |n, _| answer(n)));
        h.config.max_retries = retries;
        fill(&mut h, 20, 2_000);
        h
    };
    let bad: [fn(usize) -> Result<Message, LlmError>; 2] =
        [|_| Err(overloaded()), |_| Ok(Message::assistant_text(" "))];
    for answer in bad {
        let mut h = make(0, answer);
        let before = h.session.messages.clone();
        let err = format!("{:#}", h.compact_now(0).unwrap_err());
        assert!(err.contains("could not be summarized"), "{err}");
        assert_eq!(h.session.messages, before);
    }
    // One bad moment of the provider is waited out.
    let mut h = make(1, |n| match n {
        1 => Err(LlmError::HttpStatus {
            status: 500,
            body: "oops".into(),
        }),
        _ => Ok(Message::assistant_text("a real summary")),
    });
    let (before, after) = h.compact_now(0).unwrap();
    assert!(after < before);
    assert!(h.session.messages[1]
        .text_content()
        .contains("a real summary"));

    // The main model steps in for the small one.
    let mut h = make(0, |_| Ok(Message::assistant_text("from the main model")));
    let spec = ModelSpec::parse("anthropic/claude-haiku-5-5");
    let caps = ModelCapabilities::infer(&spec);
    let broken = Arc::new(Answer(
        |_: usize, _: &CompletionRequest| Err(overloaded()),
        Mutex::new(0),
    ));
    h.router.fast = Some(Arc::new(LlmClient::with_custom_provider(
        spec, caps, broken,
    )));
    h.compact_now(0).unwrap();
    assert!(h.session.messages[1]
        .text_content()
        .contains("from the main model"));
}

#[test]
fn stopping_a_summary_leaves_the_conversation_as_it_was() {
    let dir = TempDir::new().unwrap();
    let control = Arc::new(Mutex::new(kestrel::turn::TurnControl::default()));
    let stop = control.clone();
    let model = client(40_000, move |_, request| {
        assert!(is_summary_request(request));
        stop.lock().unwrap().stop();
        Ok(Message::assistant_text("half a summ"))
    });
    let mut h = harness(dir.path(), model);
    *control.lock().unwrap() = h.control.clone();
    fill(&mut h, 40, 4_000);
    let before = h.session.messages[1..].to_vec();
    h.run_prompt("go on", Vec::new(), &Quiet::default())
        .unwrap();
    assert!(h.was_stopped);
    assert_eq!(h.session.messages[1..=before.len()], before);
}

#[test]
fn a_turn_goes_on_when_no_summary_can_be_made() {
    let dir = TempDir::new().unwrap();
    let tries = Arc::new(Mutex::new(0));
    let count = tries.clone();
    let model = client(40_000, move |n, request| {
        if is_summary_request(request) {
            *count.lock().unwrap() += 1;
            return Err(overloaded());
        }
        Ok(match n {
            0..=6 => call(
                "list_dir",
                json!({ "path": format!("./{}", ".".repeat(n % 2)) }),
            ),
            _ => Message::assistant_text("done"),
        })
    });
    // There is still room: it is put off, and not tried again at each step.
    let mut h = harness(dir.path(), model.clone());
    h.config.max_retries = 0;
    h.config.compact_at_tokens = Some(10_000);
    fill(&mut h, 20, 3_000);
    let before = h.session.messages[1..].to_vec();
    assert_eq!(
        h.run_prompt("go", Vec::new(), &Quiet::default()).unwrap(),
        "done"
    );
    assert_eq!(h.session.messages[1..=before.len()], before);
    assert_eq!(*tries.lock().unwrap(), 1);
    // There is none: a crude summary is better than a request that cannot be sent.
    let mut h = harness(dir.path(), model);
    h.config.max_retries = 0;
    fill(&mut h, 60, 4_000);
    h.run_prompt("go", Vec::new(), &Quiet::default()).unwrap();
    assert!(h.session.messages.len() < 60);
}
