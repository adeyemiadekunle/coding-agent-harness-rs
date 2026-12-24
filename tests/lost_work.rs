//! Work that must not get lost, and results that must not be wrong.

use kestrel::agent::{AgentConfig, AgentHarness};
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

#[cfg(unix)]
#[test]
fn undo_takes_back_what_commands_changed() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let file = |name: &str| dir.path().join(name);
    let read = |name: &str| std::fs::read_to_string(file(name)).ok();
    for name in ["a.txt", "b.txt", "run.sh"] {
        std::fs::write(file(name), "one\n").unwrap();
    }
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
    let mode = std::fs::metadata(file("run.sh"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755);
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
