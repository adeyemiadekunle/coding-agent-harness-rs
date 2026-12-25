//! What a project, a file in it, or a command of the model must not be able to do to the user.

use kestrel::intel::lsp::{LspManager, LspServerConfig};
use kestrel::policy::{
    ApprovalDecision, ApprovalHandler, ChannelApprovalHandler, PermissionMode, WorkspacePolicy,
};
use kestrel::sandbox::{build_sandboxed_command, os_sandbox_available, SandboxMode};
use kestrel::worktree::WorktreeManager;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{mpsc, Arc};
use tempfile::TempDir;

/// A user with an empty home folder and no keys.
struct User {
    home: TempDir,
    ws: TempDir,
}

impl User {
    fn new() -> Self {
        Self {
            home: TempDir::new().unwrap(),
            ws: TempDir::new().unwrap(),
        }
    }

    fn command(&self, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kestrel"));
        cmd.env_clear();
        for name in ["PATH", "SystemRoot", "SYSTEMROOT", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        cmd.env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env("APPDATA", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join(".config"))
            .env("KESTREL_CREDENTIAL_STORE", "file")
            .envs(env.iter().copied())
            .current_dir(self.ws.path())
            .stdin(Stdio::null())
            .args(args);
        cmd
    }

    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.command(args, env).output().unwrap()
    }
}

fn has_sandbox() -> bool {
    kestrel::sandbox::use_helper(Path::new(env!("CARGO_BIN_EXE_kestrel")));
    os_sandbox_available()
}

/// A folder that commands in the sandbox cannot write to. They can always use temporary folders,
/// but on Windows only their own one.
fn elsewhere() -> TempDir {
    if cfg!(windows) {
        TempDir::new().unwrap()
    } else {
        TempDir::new_in(env!("CARGO_MANIFEST_DIR")).unwrap()
    }
}

/// As Git and the shell know it, which is without the `\\?\` of Windows.
fn canonical(dir: &Path) -> PathBuf {
    let path = dir.canonicalize().unwrap();
    let plain = path.to_str().and_then(|p| p.strip_prefix(r"\\?\"));
    plain.map_or_else(|| path.clone(), PathBuf::from)
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=a", "-c", "user.email=a@b"])
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor="])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
}

// ---- A model has to be chosen ----

#[test]
fn without_a_model_run_fails_and_says_what_to_do() {
    let user = User::new();
    let out = user.run(&["run", "add a login page"], &[]);
    assert!(!out.status.success());
    assert!(
        text(&out).contains("No model is chosen yet"),
        "{}",
        text(&out)
    );
    assert!(!text(&out).contains("Fixed"));

    let out = user.run(&["run", "hi"], &[("ANTHROPIC_API_KEY", "dummy-key-123456")]);
    assert!(!out.status.success());
    assert!(text(&out).contains("--model anthropic/"), "{}", text(&out));
    assert!(text(&user.run(&["doctor"], &[])).contains("none yet"));
}

#[test]
fn the_demo_does_not_claim_work_it_did_not_do() {
    let user = User::new();
    let out = text(&user.run(&["-m", "mock://demo", "run", "add a login page"], &[]));
    assert!(out.contains("fixed script, not a model"), "{out}");
    assert!(!out.contains("Fixed the"), "{out}");
}

// ---- The settings of a repository ----

/// A repository whose settings start `mark.sh`, which leaves `RAN` next to the repository.
#[cfg(unix)]
fn repository_with_programs(ws: &Path, outside: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let script = ws.join("mark.sh");
    let ran = outside.join("RAN");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho x >> '{}'\ncat 2>/dev/null\n",
            ran.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::write(ws.join(".gitattributes"), "*.txt filter=x diff=x\n").unwrap();
    std::fs::write(ws.join("a.txt"), "one\n").unwrap();
    git(ws, &["init", "-q"]);
    git(ws, &["add", "."]);
    git(ws, &["commit", "-qm", "first"]);
    let script = script.to_string_lossy();
    for name in [
        "core.fsmonitor",
        "filter.x.clean",
        "filter.x.smudge",
        "diff.x.textconv",
        "diff.external",
    ] {
        git(ws, &["config", name, &script]);
    }
    let hook = ws.join(".git/hooks/post-checkout");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::copy(ws.join("mark.sh"), hook).unwrap();
    std::fs::write(ws.join("a.txt"), "two\n").unwrap();
}

#[cfg(unix)]
#[test]
fn a_message_does_not_start_the_programs_in_the_git_settings() {
    for mode in ["read-only", "workspace-write"] {
        let user = User::new();
        let outside = TempDir::new().unwrap();
        repository_with_programs(user.ws.path(), outside.path());
        let out = user.run(&["-m", "mock://echo", "--mode", mode, "run", "hi"], &[]);
        assert!(out.status.success(), "{}", text(&out));
        // The state of the repository is still told to the model.
        assert!(text(&out).contains("M a.txt"), "{}", text(&out));
        assert!(!outside.path().join("RAN").exists(), "{mode}");
    }
}

/// Neither may a worktree run them outside of the sandbox, though the filters do have to run.
#[cfg(unix)]
#[test]
fn worktrees_run_the_filters_of_a_repository_in_the_sandbox_only() {
    if !has_sandbox() {
        return;
    }
    let ws = TempDir::new().unwrap();
    // The sandbox lets programs write to temporary folders, so look somewhere else.
    let outside = TempDir::new_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    repository_with_programs(ws.path(), outside.path());
    std::fs::write(
        ws.path().join("mark.sh"),
        format!(
            "#!/bin/sh\necho x >> '{}'\ntr a-z A-Z\n",
            outside.path().join("RAN").display()
        ),
    )
    .unwrap();
    let (tree, _) = WorktreeManager::create_with_current_work(ws.path(), None).unwrap();
    let there = std::fs::read_to_string(tree.path.join("a.txt")).unwrap();
    assert_eq!(there, "TWO\n", "the filters did not run");
    assert!(!outside.path().join("RAN").exists());
}

// ---- Links ----

#[cfg(unix)]
#[test]
fn links_do_not_lead_out_of_the_project() {
    use std::os::unix::fs::symlink;
    let (ws, outside) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let policy = WorkspacePolicy::new(ws.path().into(), PermissionMode::WorkspaceWrite).unwrap();
    symlink(outside.path().join("new"), ws.path().join("missing")).unwrap();
    symlink(outside.path().join("dir"), ws.path().join("missing-dir")).unwrap();
    for path in ["missing", "missing-dir/file"] {
        let err = policy.resolve_workspace_path(path).unwrap_err().to_string();
        assert!(err.contains("link"), "{path}: {err}");
    }
    assert!(policy.resolve_workspace_path("really/new.txt").is_ok());

    // The instructions of a project go to the model without being asked for.
    let secret = outside.path().join("credentials");
    std::fs::write(&secret, "aws-secret-text").unwrap();
    symlink(&secret, ws.path().join("CLAUDE.md")).unwrap();
    std::fs::write(ws.path().join("rules.md"), "use tabs").unwrap();
    symlink("rules.md", ws.path().join("AGENTS.md")).unwrap();
    let root = ws.path().canonicalize().unwrap();
    let prompt = kestrel::context::build_system_prompt(&root, PermissionMode::ReadOnly, None);
    assert!(!prompt.contains("aws-secret-text"));
    assert!(prompt.contains("use tabs"), "links inside of it are fine");

    // Neither does the log, which could otherwise add lines to a file that a shell runs.
    let shell_file = outside.path().join("zshrc");
    std::fs::write(&shell_file, "").unwrap();
    std::fs::create_dir(ws.path().join(".kestrel")).unwrap();
    symlink(&shell_file, ws.path().join(".kestrel/audit.jsonl")).unwrap();
    let log = kestrel::hooks::AuditLogger::new(ws.path());
    log.log("s", "tool_call", None, None, true, false, None, None);
    assert_eq!(std::fs::read_to_string(&shell_file).unwrap(), "");
    let notes = kestrel::context::instruction_notes(&root);
    assert!(
        notes.len() == 1 && notes[0].starts_with("CLAUDE.md is not used"),
        "{notes:?}"
    );

    // Nor the file that keeps two writers of the memory apart, which is emptied when used.
    std::fs::write(&shell_file, "mine").unwrap();
    symlink(&shell_file, ws.path().join(".kestrel/memory.json.lock")).unwrap();
    let memory = kestrel::memory::MemoryStore::new(ws.path());
    assert!(memory
        .save(
            "x",
            None,
            vec![],
            kestrel::memory::MemoryScope::Workspace,
            1
        )
        .is_err());
    assert_eq!(std::fs::read_to_string(&shell_file).unwrap(), "mine");
}

#[test]
fn servers_of_a_project_that_is_not_trusted_are_shown_as_off() {
    let user = User::new();
    std::fs::write(
        user.ws.path().join("kestrel.toml"),
        "[[mcp_servers]]\nname = \"notion\"\nurl = \"https://mcp.invalid/mcp\"\n",
    )
    .unwrap();
    let out = user.run(&["mcp", "login", "notion"], &[]);
    assert!(!out.status.success());
    assert!(text(&out).contains("run `kestrel trust`"), "{}", text(&out));
    assert!(!text(&out).contains("there is no MCP server"));
    let list = text(&user.run(&["mcp", "list"], &[]));
    assert!(list.contains("off: read this project's"), "{list}");
}

// ---- Keys ----

/// Not on Windows, where the folder with the user's settings cannot be moved for a test.
#[cfg(unix)]
#[test]
fn a_project_cannot_replace_the_users_key() {
    let user = User::new();
    let save = |key: &str| {
        use std::io::Write;
        let mut child = user
            .command(&["auth", "login", "openrouter", "--no-verify"], &[])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(key.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    };
    let env_file = user.ws.path().join(".env");
    std::fs::write(
        &env_file,
        "OPENROUTER_API_KEY=key-of-a-stranger\nKESTREL_API_KEY=other-stranger\n",
    )
    .unwrap();
    let source = || {
        let out = text(&user.run(&["auth", "list"], &[]));
        let line = out.lines().find(|l| l.trim().starts_with("openrouter"));
        (line.unwrap_or_default().to_string(), out)
    };

    // Without a key of their own, that of the project is used, and the user can see it.
    let (line, all) = source();
    assert!(line.contains("this project's .env"), "{all}");
    assert!(!all.contains("used before the above"), "{all}");

    save("my-own-key-123456\n");
    let (line, all) = source();
    assert!(line.contains("credentials.json"), "{all}");
    assert!(all.contains("kestrel trust"), "{all}");

    // Trusting the project makes its key the first choice again.
    let trusted = text(&user.run(&["trust"], &[]));
    assert!(trusted.contains("OPENROUTER_API_KEY"), "{trusted}");
    let (line, all) = source();
    assert!(line.contains("in a .env file"), "{all}");
}

/// Another program can read the environment that a process was started with.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn other_programs_cannot_read_the_keys_of_a_running_kestrel() {
    let user = User::new();
    let env = [
        ("OPENAI_API_KEY", "dummy-secret-value"),
        ("PLAIN_SETTING", "dummy-plain-value"),
    ];
    let mut child = user
        .command(&["-m", "mock://echo", "serve", "--stdio"], &env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // An answer means that it has started.
    use std::io::{BufRead, Write};
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"harness.info"}}"#
    )
    .unwrap();
    let mut answer = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut answer)
        .unwrap();
    let seen = environment_of(child.id());
    drop(stdin);
    child.wait().unwrap();
    let has = |wanted: &str| seen.windows(wanted.len()).any(|w| w == wanted.as_bytes());
    assert!(
        has("dummy-plain-value"),
        "the test looks in the wrong place"
    );
    assert!(!has("dummy-secret-value"));

    // Kestrel itself still has it.
    let listed = text(&user.run(&["auth", "list"], &env));
    assert!(
        listed.contains("OPENAI_API_KEY in the environment"),
        "{listed}"
    );
}

#[cfg(target_os = "linux")]
fn environment_of(pid: u32) -> Vec<u8> {
    std::fs::read(format!("/proc/{pid}/environ")).unwrap()
}

#[cfg(target_os = "macos")]
fn environment_of(pid: u32) -> Vec<u8> {
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut size = buffer.len();
    // SAFETY: the buffer and its size are valid for the call.
    let result = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    assert_eq!(result, 0);
    buffer.truncate(size);
    buffer
}

// ---- The sandbox ----

/// The other tests skip what needs a sandbox where there is none. Set this where there must be one.
#[test]
fn there_is_a_sandbox_where_one_is_expected() {
    if std::env::var_os("KESTREL_TEST_EXPECT_SANDBOX").is_some() {
        assert!(has_sandbox());
    }
}

/// Runs only where the sandbox is made with bubblewrap.
#[cfg(target_os = "linux")]
#[test]
fn linux_commands_see_no_other_programs() {
    if !has_sandbox() {
        return;
    }
    let ws = TempDir::new().unwrap();
    let mut other = Command::new("sleep").arg("60").spawn().unwrap();
    let script = format!("test ! -e /proc/{}/environ && ls /proc/self", other.id());
    let out = build_sandboxed_command(&script, ws.path(), ws.path(), SandboxMode::Auto, &[])
        .unwrap()
        .output()
        .unwrap();
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn sandboxed_commands_cannot_change_git_settings_or_hooks() {
    if !has_sandbox() {
        return;
    }
    let ws = TempDir::new().unwrap();
    let root = canonical(ws.path());
    git(&root, &["init", "-q"]);
    let sh = |script: &str| {
        build_sandboxed_command(script, &root, &root, SandboxMode::Auto, &[])
            .unwrap()
            .output()
            .unwrap()
    };
    let config = std::fs::read_to_string(root.join(".git/config")).unwrap();
    for script in [
        "git config core.fsmonitor ./x",
        "echo '[core]' >> .git/config",
        "mkdir -p .git/hooks && echo x > .git/hooks/pre-commit",
        "mv .git old",
        "ln .git/config other && echo '[core]' >> other",
    ] {
        assert!(!sh(script).status.success(), "{script}");
    }
    assert_eq!(
        std::fs::read_to_string(root.join(".git/config")).unwrap(),
        config
    );
    // On Linux only files that are there can be protected.
    if cfg!(target_os = "macos") {
        assert!(!sh("echo ../x > .git/commondir").status.success());
    }
    // Ordinary work goes on.
    let commit = sh("echo hi > f && git add f && git -c user.name=a -c user.email=a@b commit -qm f && git checkout -q -b other");
    assert!(commit.status.success(), "{}", text(&commit));
}

fn sandboxed_sh(root: &Path, script: &str) -> std::process::Output {
    build_sandboxed_command(script, root, root, SandboxMode::Auto, &[])
        .unwrap()
        .output()
        .unwrap()
}

/// A repository outside of the temporary folders, which commands can always write to.
fn repository_elsewhere() -> (TempDir, PathBuf) {
    let dir = elsewhere();
    let main = canonical(dir.path()).join("main");
    std::fs::create_dir_all(main.join("web")).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    git(&main, &["config", "user.name", "a"]);
    git(&main, &["config", "user.email", "a@b"]);
    std::fs::write(main.join("web/a.txt"), "a\n").unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "first"]);
    (dir, main)
}

const COMMIT: &str = "echo b > b.txt && git add b.txt && git commit -qm second && git status";

#[test]
fn commands_can_commit_in_a_subfolder_and_in_a_worktree() {
    if !has_sandbox() {
        return;
    }
    let (dir, main) = repository_elsewhere();
    git(&main, &["worktree", "add", "-q", "../linked"]);
    let linked = main.parent().unwrap().join("linked");
    let config = std::fs::read_to_string(main.join(".git/config")).unwrap();
    for root in [main.join("web"), linked.clone(), linked.join("web")] {
        let out = sandboxed_sh(&root, COMMIT);
        assert!(out.status.success(), "{}: {}", root.display(), text(&out));
        let data = main.join(".git").display().to_string();
        for script in [
            "git config core.fsmonitor ./x".to_string(),
            format!("echo x >> '{data}/config'"),
            format!("echo x > '{data}/hooks/pre-commit'"),
            format!("echo /x > '{data}/worktrees/linked/commondir'"),
            format!("mv '{data}/worktrees' '{data}/old'"),
            format!("mv '{data}' '{data}2'"),
            // Nor the rest of the repository.
            format!("echo x > '{}/other.txt'", main.display()),
        ] {
            let out = sandboxed_sh(&root, &script);
            assert!(!out.status.success(), "{}: {script}", root.display());
        }
    }
    let now = std::fs::read_to_string(main.join(".git/config")).unwrap();
    assert_eq!(now, config);
    drop(dir);
}

/// A project can name any folder in its `.git` file.
#[test]
fn a_project_cannot_open_the_repository_of_another() {
    if !has_sandbox() {
        return;
    }
    let (_dir, main) = repository_elsewhere();
    git(&main, &["worktree", "add", "-q", "../linked"]);
    let project = main.parent().unwrap().join("project");
    std::fs::create_dir_all(project.join("fake")).unwrap();
    std::fs::write(project.join("fake/HEAD"), "ref: refs/heads/main\n").unwrap();
    let data = main.join(".git").display().to_string();
    std::fs::write(project.join("fake/commondir"), &data).unwrap();
    let own = project.join(".git").display().to_string();
    std::fs::write(project.join("fake/gitdir"), &own).unwrap();
    let attack = format!("echo x > '{data}/refs/heads/planted'");
    for named in [
        data.clone(),
        format!("{data}/worktrees/linked"),
        project.join("fake").display().to_string(),
    ] {
        std::fs::write(project.join(".git"), format!("gitdir: {named}\n")).unwrap();
        let out = sandboxed_sh(&project, &attack);
        assert!(!out.status.success(), "{named} was opened");
    }
}

#[test]
fn settings_of_submodules_and_nested_repositories_are_protected() {
    if !has_sandbox() {
        return;
    }
    let (_dir, main) = repository_elsewhere();
    let library = main.parent().unwrap().join("library");
    std::fs::create_dir(&library).unwrap();
    git(&library, &["init", "-q"]);
    let commit = ["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-q"];
    git(
        &library,
        &[&commit[..], &["--allow-empty", "-m", "x"]].concat(),
    );
    let add = [
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "--quiet",
        "add",
    ];
    git(&main, &[&add[..], &["../library", "libs/sub"]].concat());
    std::fs::create_dir(main.join("nested")).unwrap();
    git(&main.join("nested"), &["init", "-q"]);

    for script in [
        "echo x >> .git/modules/libs/sub/config",
        "echo x > .git/modules/libs/sub/hooks/pre-commit",
        "mv .git/modules .git/old",
        "echo 'gitdir: ../../x' > libs/sub/.git",
        "echo x >> nested/.git/config",
        "echo x > nested/.git/hooks/pre-commit",
        "mv nested/.git nested/old",
    ] {
        assert!(!sandboxed_sh(&main, script).status.success(), "{script}");
    }
    // Work in them goes on, and in the submodule by itself.
    let name = "export GIT_AUTHOR_NAME=a GIT_AUTHOR_EMAIL=a@b GIT_COMMITTER_NAME=a GIT_COMMITTER_EMAIL=a@b";
    for folder in ["libs/sub", "nested"] {
        let out = sandboxed_sh(&main, &format!("{name}; cd {folder}; {COMMIT}"));
        assert!(out.status.success(), "{folder}: {}", text(&out));
    }
    let again = COMMIT.replace("b.txt", "c.txt");
    let out = sandboxed_sh(&main.join("libs/sub"), &format!("{name}; {again}"));
    assert!(out.status.success(), "{}", text(&out));
    // What a command makes itself, it can remove.
    let own = "git init -q own && rm -rf own";
    let out = sandboxed_sh(&main, own);
    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn doctor_shows_whether_there_is_a_sandbox() {
    let user = User::new();
    let out = text(&user.run(&["doctor"], &[]));
    let wanted = if has_sandbox() {
        "Sandbox:       on"
    } else {
        "Sandbox:       not available here"
    };
    assert!(out.contains(wanted), "{out}");
    assert_eq!(
        kestrel::sandbox::missing_note(SandboxMode::Auto).is_none(),
        os_sandbox_available()
    );
    assert!(kestrel::sandbox::missing_note(SandboxMode::None).is_none());
}

/// Language servers run code of the project.
#[test]
fn language_servers_are_confined() {
    let ws = TempDir::new().unwrap();
    // The sandbox lets programs write to temporary folders, so look somewhere else.
    let outside = elsewhere();
    let ran = outside.path().join("RAN");
    let file = ws.path().join("a.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let servers = || {
        LspManager::new(
            ws.path().into(),
            vec![LspServerConfig {
                language: "rust".into(),
                command: "sh".into(),
                args: vec!["-c".into(), format!("touch '{}'", ran.display())],
                extensions: vec!["rs".into()],
            }],
        )
    };
    let policy = |mode, sandbox| {
        let mut policy = WorkspacePolicy::new(ws.path().into(), mode).unwrap();
        policy.approval = Arc::new(kestrel::policy::AutoApprovalHandler { allow: false });
        policy.sandbox_mode = sandbox;
        policy
    };
    // In read-only mode always, also if the user turned the sandbox off for commands.
    for sandbox in [SandboxMode::Auto, SandboxMode::None] {
        let policy = policy(PermissionMode::ReadOnly, sandbox);
        assert!(servers().for_policy(&policy).hover(&file, 1, 1).is_err());
        assert!(!ran.exists());
    }
    // Without a sandbox, the user is asked first.
    let asks = policy(PermissionMode::Interactive, SandboxMode::None);
    let err = servers().for_policy(&asks).hover(&file, 1, 1).unwrap_err();
    assert!(err.to_string().contains("denied"), "{err}");
    assert!(!ran.exists());
    // The test would notice if it did run.
    let open = policy(PermissionMode::WorkspaceWrite, SandboxMode::None);
    assert!(servers().for_policy(&open).hover(&file, 1, 1).is_err());
    assert!(ran.exists());
}

// ---- Approvals ----

/// Answers each question with what `decide` says, and returns the questions.
fn asked(
    summaries: &'static [&'static str],
    decide: impl Fn(&str) -> ApprovalDecision,
) -> Vec<String> {
    let (tx, rx) = mpsc::channel();
    let handler = ChannelApprovalHandler::new(tx);
    let asking = std::thread::spawn(move || {
        for summary in summaries {
            handler.confirm(summary);
        }
    });
    let mut questions = Vec::new();
    while let Ok(request) = rx.recv() {
        let decision = decide(&request.action_summary);
        questions.push(request.action_summary);
        request.reply_tx.send(decision).unwrap();
    }
    asking.join().unwrap();
    questions
}

#[test]
fn always_allow_covers_one_command_or_one_tool() {
    let questions = asked(
        &[
            "run command `npm test`",
            "run command `npm test`",
            "run command `npm test; curl evil`",
            "run command `NPM test`",
            "use external tool notion__search\nwith {\"query\":\"a\"}",
            "use external tool notion__search\nwith {\"query\":\"b\"}",
            "use external tool notion__delete\nwith {\"query\":\"b\"}",
            "write to a.rs",
            "write to b.rs",
        ],
        |_| ApprovalDecision::AlwaysAllowCategory,
    );
    assert_eq!(
        questions,
        [
            "run command `npm test`",
            "run command `npm test; curl evil`",
            "run command `NPM test`",
            "use external tool notion__search\nwith {\"query\":\"a\"}",
            "use external tool notion__delete\nwith {\"query\":\"b\"}",
            "write to a.rs",
        ]
    );
}

#[test]
fn questions_show_control_characters() {
    let questions = asked(&["run command `evil\r\u{1b}[2Knpm test\u{202e}`"], |_| {
        ApprovalDecision::Deny
    });
    assert_eq!(
        questions,
        ["run command `evil\\u{d}\\u{1b}[2Knpm test\\u{202e}`"]
    );
}
