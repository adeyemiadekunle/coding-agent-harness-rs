//! What commands in the sandbox can reach, hooks that do not work, and sessions that are opened
//! twice or go on later.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink, HarnessEvent};
use kestrel::config::HarnessConfig;
use kestrel::hooks::{HookConfig, HookEvent};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::session::Session;
use kestrel::trust::WorkspaceTrust;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

fn agent(dir: &Path) -> AgentHarness {
    let client = LlmClient::from_spec("mock/echo", ClientOptions::default());
    let policy =
        WorkspacePolicy::new(dir.canonicalize().unwrap(), PermissionMode::WorkspaceWrite).unwrap();
    AgentHarness::new(Arc::new(client), policy, AgentConfig::default())
}

fn kestrel(home: &Path, project: &Path, args: &[&str]) -> (bool, String) {
    let path = std::env::var_os("PATH").unwrap();
    let path = [home.join("bin")]
        .into_iter()
        .chain(std::env::split_paths(&path));
    let path = std::env::join_paths(path).unwrap();
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_kestrel"))
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("APPDATA", home)
        .env("LOCALAPPDATA", home)
        .env(
            "SystemRoot",
            std::env::var_os("SystemRoot").unwrap_or_default(),
        )
        .env("PATH", path)
        .env("GITHUB_TOKEN", "github-token-0123456789")
        .env("KESTREL_CREDENTIAL_STORE", "file")
        .env("DB_PASS", "from-outside")
        .env("CACHE", "redis://me:from-outside@host")
        .env("DATABASE_URL", "postgres://localhost/tests")
        .current_dir(project)
        .stdin(std::process::Stdio::null())
        .args(args)
        .output()
        .unwrap();
    let text = [run.stdout, run.stderr].concat();
    (run.status.success(), String::from_utf8_lossy(&text).into())
}

/// Whether this program is here. Python on a Mac may be a stand-in that only offers to install it.
#[cfg(unix)]
fn runs(program: &str, args: &[&str]) -> bool {
    let run = std::process::Command::new(program).args(args).output();
    run.is_ok_and(|out| out.status.success())
}

#[cfg(unix)]
#[test]
fn the_model_is_told_what_the_sandbox_kept_from_a_command() {
    if !kestrel::sandbox::os_sandbox_available() {
        assert!(std::env::var_os("KESTREL_TEST_EXPECT_SANDBOX").is_none());
        return;
    }
    let dir = TempDir::new().unwrap();
    let (home, project) = (dir.path().join("home"), dir.path().join("project"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let settings = dir.path().join("settings.toml");
    let run = |config: &str, command: &str| {
        std::fs::write(&settings, config).unwrap();
        let args = json!({ "command": command });
        let script = format!("const r = tools.bash({args}); r.content");
        let config = settings.to_str().unwrap();
        kestrel(&home, &project, &["--config", config, "exec-code", &script]).1
    };

    let needs_it = "test -n \"$DATABASE_URL\" || { echo 'DATABASE_URL is not set'; exit 1; }";
    let hidden = run("", needs_it);
    assert!(hidden.contains("hidden from commands"), "{hidden}");
    assert!(hidden.contains("sandbox_passthrough_env"), "{hidden}");
    assert!(!hidden.contains("postgres://"), "{hidden}");
    let shown = run("sandbox_passthrough_env = [\"DATABASE_URL\"]", needs_it);
    assert!(shown.contains("exit_code: 0"), "{shown}");
    // Nothing is said about it to a command that works, or fails for another reason.
    for command in ["true", "echo 'no such test'; exit 1"] {
        let other = run("", command);
        assert!(!other.contains("DATABASE_URL"), "{other}");
    }

    // There is nothing to try again without a network.
    let settings = run("", "echo \"retries: $npm_config_fetch_retries\"");
    assert!(settings.contains("retries: 0"), "{settings}");

    if runs("npm", &["--version"]) {
        let install = "echo '{}' > package.json; npm install left-pad 2>&1 | tail -4";
        let refused = run("", install);
        assert!(!refused.contains("timed out"), "{refused}");
        assert!(refused.contains("`network: true`"), "{refused}");
    }

    if !runs("python3", &["-c", "pass"]) {
        return;
    }
    let workers = "python3 -c \"import multiprocessing as m; \
                   print('sum', sum(m.get_context('fork').Pool(2).map(abs, [-1, -2])))\"";
    let workers = run("", workers);
    assert!(workers.contains("sum 3"), "{workers}");
    let shared = "python3 -c \"from multiprocessing import shared_memory as s; \
                  m = s.SharedMemory(create=True, size=9); s.SharedMemory(name=m.name).close(); \
                  m.close(); m.unlink(); print('shared', 1 + 1)\"";
    let shared = run("", shared);
    assert!(shared.contains("shared 2"), "{shared}");

    if cfg!(target_os = "macos") {
        let server = "python3 -c \"import socket; socket.create_server(('127.0.0.1', 0))\" 2>&1";
        for command in [server.to_string(), format!("{server} | tail -3")] {
            let refused = run("", &command);
            assert!(refused.contains("`network: true`"), "{refused}");
            assert!(refused.contains("sandbox_localhost"), "{refused}");
            assert!(!refused.contains("sandbox_writable"), "{refused}");
        }
        let nested = run(
            "",
            "sandbox-exec -p '(version 1)(allow default)' true 2>&1 | tail -3",
        );
        assert!(nested.contains("--disable-sandbox"), "{nested}");
    }
}

#[cfg(unix)]
#[test]
fn only_an_allowed_command_for_github_gets_the_token() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let (home, project) = (dir.path().join("home"), dir.path().join("project"));
    std::fs::create_dir_all(home.join("bin")).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let gh = home.join("bin/gh");
    let script =
        "#!/bin/sh\n[ -n \"$GITHUB_TOKEN\" ] && echo \"signed in with $GITHUB_TOKEN\" && exit\n\
                  echo 'please run:  gh auth login'; exit 4\n";
    std::fs::write(&gh, script).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let settings = dir.path().join("settings.toml");
    let run = |config: &str, command: &str, network: bool| {
        std::fs::write(&settings, config).unwrap();
        let args = json!({ "command": command, "network": network });
        let script = format!("const r = tools.bash({args}); r");
        let config = settings.to_str().unwrap();
        kestrel(&home, &project, &["--config", config, "exec-code", &script]).1
    };
    let rules = |mode: &str| {
        let rule =
            |command: &str| format!("[[command_rules]]\ncommand = \"{command}\"\nnetwork = true\n");
        let rules = [rule("gh *"), rule("true && gh pr list")].concat();
        format!("sandbox_mode = \"{mode}\"\n{rules}")
    };
    // Without a sandbox nobody is asked about the network, so nobody allowed this.
    let unconfined = run(&rules("env-scrub"), "gh pr list", true);
    assert!(unconfined.contains("gh auth login"), "{unconfined}");

    if !kestrel::sandbox::os_sandbox_available() {
        assert!(std::env::var_os("KESTREL_TEST_EXPECT_SANDBOX").is_none());
        return;
    }
    let allowed = run(&rules("auto"), "gh pr list", true);
    assert!(allowed.contains("signed in"), "{allowed}");
    assert!(!allowed.contains("0123456789"), "{allowed}");
    let offline = run(&rules("auto"), "gh pr list", false);
    assert!(!offline.contains("signed in"), "{offline}");
    assert!(offline.contains("`network: true`"), "{offline}");
    // Another program runs too, so the model is told how to do it.
    let joined = run(&rules("auto"), "true && gh pr list", true);
    assert!(!joined.contains("signed in"), "{joined}");
    assert!(joined.contains("Run `gh` by itself"), "{joined}");
    let refused = run("", "gh pr list", true);
    assert!(refused.contains("needs the user's approval"), "{refused}");
}

#[cfg(unix)]
#[test]
fn commands_reach_only_what_the_user_allows() {
    if !kestrel::sandbox::os_sandbox_available() {
        assert!(std::env::var_os("KESTREL_TEST_EXPECT_SANDBOX").is_none());
        return;
    }
    // Not in the folder for temporary files, where everything may be written.
    let dir = TempDir::new_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let (home, project) = (dir.path().join("home"), dir.path().join("project"));
    for folder in [&home.join(".ssh"), &home.join("cache"), &project] {
        std::fs::create_dir_all(folder).unwrap();
    }
    std::fs::write(home.join(".ssh/id"), "private-part\n").unwrap();
    std::fs::write(home.join(".ssh/id.pub"), "public-part\n").unwrap();
    // Without a repository of its own it would be a part of this one.
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&project)
        .status();
    assert!(git.unwrap().success());
    let settings = dir.path().join("settings.toml");
    let run = |config: &str, command: &str| {
        std::fs::write(&settings, config).unwrap();
        let args = json!({ "command": command });
        let script = format!("const r = tools.bash({args}); r");
        let config = settings.to_str().unwrap();
        kestrel(&home, &project, &["--config", config, "exec-code", &script]).1
    };

    let read = "cat ~/.ssh/id.pub ~/.ssh/id";
    let refused = run("", read);
    assert!(refused.contains("public-part"), "{refused}");
    assert!(!refused.contains("private-part"), "{refused}");
    assert!(refused.contains("sandbox_readable"), "{refused}");
    let allowed = run("sandbox_readable = [\"~/.ssh\"]", read);
    assert!(allowed.contains("private-part"), "{allowed}");

    let write = "echo x > ~/cache/new && echo written";
    let refused = run("", write);
    assert!(refused.contains("sandbox_writable"), "{refused}");
    assert!(!home.join("cache/new").exists());
    let allowed = run("sandbox_writable = [\"~/cache\"]", write);
    assert!(allowed.contains("written"), "{allowed}");
    // Not all of the home folder.
    run("sandbox_writable = [\"~\", \"/\"]", "echo x > ~/other");
    assert!(!home.join("other").exists());

    let seen = run("", "echo \"[$DB_PASS$CACHE]\"");
    assert!(seen.contains("[]"), "{seen}");

    #[cfg(target_os = "linux")]
    {
        let place = home.join(".docker/desktop");
        std::fs::create_dir_all(&place).unwrap();
        let _open = std::os::unix::net::UnixListener::bind(place.join("docker.sock")).unwrap();
        let look = "ls ~/.docker/desktop; test -S ~/.docker/desktop/docker.sock && echo reached";
        let seen = run("", look);
        assert!(seen.contains("docker.sock"), "{seen}");
        assert!(!seen.contains("reached"), "{seen}");
    }

    #[cfg(target_os = "macos")]
    {
        // A keychain of its own, not one of the user's.
        std::fs::create_dir_all(home.join("Library/Keychains")).unwrap();
        let place = project.join("test.keychain-db");
        let security = |args: &[&str]| {
            let mut security = std::process::Command::new("security");
            security.env("HOME", &home).args(args).arg(&place);
            assert!(security.output().unwrap().status.success(), "{args:?}");
        };
        security(&["create-keychain", "-p", "test"]);
        let item = ["-a", "me", "-s", "kestrel-test", "-w", "kept-inside"];
        security(&[&["add-generic-password"], &item[..]].concat());
        let read = "security find-generic-password -s kestrel-test -w \"$PWD/test.keychain-db\"";
        let refused = run("", read);
        let allowed = run("sandbox_readable = [\"~/Library/Keychains\"]", read);
        security(&["delete-keychain"]);
        assert!(!refused.contains("kept-inside"), "{refused}");
        assert!(refused.contains("sandbox_readable"), "{refused}");
        assert!(allowed.contains("kept-inside"), "{allowed}");
    }

    if cfg!(target_os = "macos") {
        let socket = |what: &str| {
            format!("perl -MIO::Socket::INET -e 'IO::Socket::INET->new({what}) or die $!; print \"open\"'")
        };
        let listen = socket("Listen => 1, LocalAddr => \"127.0.0.1\"");
        let away = socket("PeerAddr => \"192.0.2.1:80\", Timeout => 2");
        let on = "sandbox_localhost = true";
        assert!(run("", &listen).contains("not permitted"));
        let allowed = run(on, &listen);
        assert!(allowed.contains("open"), "{allowed}");
        assert!(run(on, &away).contains("not permitted"));
    }

    std::fs::write(&settings, "default_mode = \"read-only\"").unwrap();
    let script = "tools.write_file({ path: 'a.txt', content: 'x' })";
    let config = settings.to_str().unwrap();
    kestrel(&home, &project, &["--config", config, "exec-code", script]);
    assert!(!project.join("a.txt").exists());
}

#[test]
fn a_project_cannot_open_the_sandbox() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("kestrel.toml"),
        "sandbox_writable = [\"~/x\"]\nsandbox_readable = [\"~/.ssh\"]\nsandbox_localhost = true\n\
         plugin_catalogs = [\"https://example.com/c.json\"]\nweb_hosts = [\"*\"]\nmax_steps = 7\n",
    )
    .unwrap();
    let store = dir.path().join("trusted.json");
    let store = kestrel::plugins::TrustedPluginsStore::new(store);
    let trust = WorkspaceTrust::Store(store);
    let config = HarnessConfig::load_with_trust(None, dir.path(), &trust).unwrap();
    assert!(config.sandbox_writable.is_empty() && config.sandbox_readable.is_empty());
    assert!(!config.sandbox_localhost && config.plugin_catalogs.is_empty());
    assert!(config.web_hosts.is_empty());
    assert_eq!(config.max_steps, 7);
    let ignored = config.ignored_workspace_settings.join("\n");
    for name in [
        "sandbox_writable",
        "sandbox_readable",
        "sandbox_localhost",
        "plugin_catalogs",
        "web_hosts",
    ] {
        assert!(ignored.contains(name), "{ignored}");
    }
    let trusted =
        HarnessConfig::load_with_trust(None, dir.path(), &WorkspaceTrust::Always).unwrap();
    assert!(trusted.sandbox_localhost && trusted.sandbox_writable == ["~/x"]);
}

#[test]
fn a_hook_that_fails_is_reported_and_can_block() {
    let dir = TempDir::new().unwrap();
    let mut agent = agent(dir.path());
    let broken = HookConfig::new(HookEvent::PrePrompt, "exit 7");
    agent.set_hooks(vec![broken.clone()]);
    let sink = CollectingEventSink::default();
    for _ in 0..2 {
        agent.run_prompt("Hi", Vec::new(), &sink).unwrap();
    }
    let events = sink.events.into_inner().unwrap();
    let notices = events.iter().filter_map(|event| match event {
        HarnessEvent::Notice { text, .. } => Some(text.as_str()),
        _ => None,
    });
    let notices: Vec<&str> = notices.collect();
    assert_eq!(notices.len(), 1, "said once: {notices:?}");
    assert!(notices[0].contains("`exit 7` failed with exit code 7"));

    let required = HookConfig {
        required: true,
        timeout_secs: Some(1),
        ..HookConfig::new(HookEvent::PreToolUse, "exec sleep 5")
    };
    agent.set_hooks(vec![required]);
    let args = json!({ "path": "a.txt", "content": "x" });
    let refused = agent.execute_tool("write_file", args);
    assert!(refused.is_error && !dir.path().join("a.txt").exists());
    assert!(
        refused.content.contains("took longer than 1 seconds"),
        "{}",
        refused.content
    );
}

#[test]
fn a_session_open_elsewhere_goes_on_as_a_copy() {
    let dir = TempDir::new().unwrap();
    let mut first = agent(dir.path());
    first.save_each_step = true;
    let sink = CollectingEventSink::default();
    first
        .run_prompt("Remember blue", Vec::new(), &sink)
        .unwrap();
    first.session.save().unwrap();
    let id = first.session.id.clone();
    let lock = dir.path().join(format!(".kestrel/open/{id}.lock"));
    assert!(lock.exists());
    drop(first);
    assert!(!lock.exists());

    // As another program has it.
    let other = std::fs::File::create(&lock).unwrap();
    other.lock().unwrap();
    let saved = || Session::load(dir.path(), &id).unwrap();
    let mut second = agent(dir.path());
    second.resume(saved());
    assert_ne!(second.session.id, id);
    assert!(second.session.has_messages());
    assert!(second.notes[0].contains("open in another Kestrel"));
    drop(other);
    // A program that another test starts right now has the file open too, for a moment.
    let free = || std::fs::File::open(&lock).is_ok_and(|file| file.try_lock().is_ok());
    for _ in 0..200 {
        if free() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let mut third = agent(dir.path());
    third.resume(saved());
    assert_eq!(third.session.id, id);
    assert!(third.notes.is_empty());
}

#[test]
fn going_on_later_keeps_a_stricter_mode_and_stays_out_of_git() {
    let dir = TempDir::new().unwrap();
    let (home, project) = (dir.path().join("home"), dir.path().join("project"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let run = |args: &[&str]| {
        let args = [&["--model", "mock/echo"], args].concat();
        let (ok, said) = kestrel(&home, &project, &args);
        assert!(ok, "{said}");
        said
    };
    run(&["--mode", "read-only", "run", "Hi"]);
    let said = run(&["--continue", "run", "Go on"]);
    assert!(said.contains("Using read-only mode, as before"), "{said}");
    let said = run(&["--continue", "--mode", "workspace-write", "run", "Go on"]);
    assert!(!said.contains("Using read-only"), "{said}");
    let said = run(&["--continue", "run", "Go on"]);
    assert!(!said.contains("mode, as before"), "{said}");

    let git = |args: &[&str]| {
        let done = std::process::Command::new("git")
            .args(args)
            .current_dir(&project)
            .output();
        String::from_utf8(done.unwrap().stdout).unwrap()
    };
    git(&["init", "-q"]);
    assert_eq!(git(&["status", "--porcelain"]), "");
    std::fs::create_dir_all(project.join(".kestrel/skills/x")).unwrap();
    std::fs::write(project.join(".kestrel/skills/x/SKILL.md"), "x").unwrap();
    assert!(git(&["status", "--porcelain"]).contains(".kestrel/"));
}

#[cfg(unix)]
#[test]
fn a_progress_bar_shows_where_it_is() {
    let dir = TempDir::new().unwrap();
    let agent = agent(dir.path());
    let command = "printf 'start\\r\\n10%%\\r20%%\\r'; sleep 1; printf '30%%\\rdone\\n\\nend'";
    let task = agent
        .tasks
        .start(&agent.policy, command, None, None)
        .unwrap();
    let output = || agent.tasks.output(&task.id, 50).unwrap().1;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !output().contains("20%") && !output().contains("done") {
        assert!(std::time::Instant::now() < deadline, "{}", output());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(!output().contains("10%"), "{}", output());
    while !output().contains("end") {
        assert!(std::time::Instant::now() < deadline, "{}", output());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(output().trim(), "start\ndone\n\nend");
}

#[test]
fn an_unknown_model_is_refused_with_a_suggestion() {
    let mut config = HarnessConfig::default();
    config.profiles.insert("fast".into(), Default::default());
    for known in [
        "fast",
        "claude-sonnet-5-6",
        "openai/x",
        "compatible/x",
        "qwen3:8b",
        "mock/echo",
    ] {
        config.check_model(known).unwrap();
    }
    for (name, meant) in [
        ("sonnet", "claude-sonnet"),
        ("anthropc/claude-sonnet-5-6", "anthropic/claude-sonnet-5-6"),
        ("fst", "fast"),
    ] {
        let said = config.check_model(name).unwrap_err().to_string();
        assert!(
            said.contains("Did you mean") && said.contains(meant),
            "{said}"
        );
    }
    let dir = TempDir::new().unwrap();
    let (ok, said) = kestrel(
        dir.path(),
        dir.path(),
        &["--model", "nonsense", "run", "Hi"],
    );
    assert!(!ok && said.contains("no model called `nonsense`"), "{said}");
}
