//! What is special about the sandbox on Windows. Most of what it promises is tested in `safety.rs`,
//! as on the other systems.
#![cfg(windows)]

use kestrel::agent::{AgentConfig, AgentHarness};
use kestrel::llm::LlmClient;
use kestrel::policy::{AutoApprovalHandler, PermissionMode, WorkspacePolicy};
use kestrel::sandbox::{build_sandboxed_command, os_sandbox_available, use_helper, SandboxMode};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn has_sandbox() -> bool {
    use_helper(Path::new(env!("CARGO_BIN_EXE_kestrel")));
    let is_there = os_sandbox_available();
    let problem = kestrel::sandbox::problem();
    if std::env::var_os("KESTREL_TEST_EXPECT_SANDBOX").is_some() {
        assert!(is_there, "{problem:?}");
    }
    is_there
}

struct Place {
    dir: TempDir,
}

impl Place {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        for name in ["project/sub", "outside"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        std::fs::write(dir.path().join("outside/there.txt"), "text\n").unwrap();
        Self { dir }
    }

    fn command(&self, script: &str) -> Command {
        let project = self.dir.path().join("project");
        build_sandboxed_command(script, &project, &project, SandboxMode::Auto, &[]).unwrap()
    }

    fn run(&self, script: &str) -> Output {
        self.command(script).stdin(Stdio::null()).output().unwrap()
    }

    fn works(&self, script: &str) -> String {
        let out = self.run(script);
        assert!(out.status.success(), "{script}: {}", text(&out));
        text(&out).trim().replace("\r\n", "\n")
    }

    /// As the model runs a command, with a user who allows everything.
    fn asks(&self, command: &str, network: bool) -> String {
        let project = self.dir.path().join("project");
        let client = Arc::new(LlmClient::from_spec("mock://echo", Default::default()));
        let mut policy = WorkspacePolicy::new(project, PermissionMode::WorkspaceWrite).unwrap();
        policy.approval = Arc::new(AutoApprovalHandler { allow: true });
        let harness = AgentHarness::new(client, policy, AgentConfig::default());
        let args = serde_json::json!({ "command": command, "network": network });
        harness.execute_tool("bash", args).content
    }

    fn fails(&self, script: &str) -> String {
        let out = self.run(script);
        assert!(!out.status.success(), "{script}: {}", text(&out));
        text(&out)
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn ordinary_work_goes_on() {
    if !has_sandbox() {
        return;
    }
    let place = Place::new();
    assert_eq!(place.works("echo hello | tr a-z A-Z"), "HELLO");
    assert_eq!(place.works("echo x > a && mv a b && cat b && rm b"), "x");
    assert_eq!(
        place.works("f=$(mktemp) && echo y > $f && cat $f && rm $f"),
        "y"
    );
    assert_eq!(place.works("cat ../outside/there.txt"), "text");
    // Text gets there as it is.
    let odd = r#"a "b" \ c\" 'd' %PATH% ä 日"#;
    let quoted = odd.replace('\'', r"'\''");
    assert_eq!(place.works(&format!("printf %s '{quoted}'")), odd);
    assert_eq!(place.run("exit 7").status.code(), Some(7));
    let mut cat = place.command("cat");
    cat.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut cat = cat.spawn().unwrap();
    cat.stdin
        .take()
        .unwrap()
        .write_all(b"from outside")
        .unwrap();
    assert_eq!(cat.wait_with_output().unwrap().stdout, b"from outside");
    // Native programs, and Git with a hook.
    place.works("cmd //c 'echo x> native.txt' && cat native.txt");
    place.works("powershell -NoProfile -Command '1 + 1'");
    let git = "git -c user.name=a -c user.email=a@b.invalid";
    place.works("git init -q own && echo x > own/f");
    place.works(&format!(
        "cd own && git add f && {git} commit -qm first && git checkout -qb other && git gc -q"
    ));
}

#[test]
fn commands_cannot_change_anything_else() {
    if !has_sandbox() {
        return;
    }
    let place = Place::new();
    for script in [
        "echo x > ../outside/new.txt",
        "echo x >> ../outside/there.txt",
        "rm -f ../outside/there.txt",
        "mv ../outside ../moved",
        "cmd //c 'echo x> ..\\outside\\new.txt'",
        "echo x > \"$USERPROFILE/kestrel-test.txt\"",
        "echo x > \"$APPDATA/Microsoft/Windows/Start Menu/Programs/Startup/kestrel-test.cmd\"",
        "MSYS2_ARG_CONV_EXCL='*' reg add 'HKCU\\Software\\KestrelTest' /f",
        "setx KESTREL_TEST 1",
        "MSYS2_ARG_CONV_EXCL='*' icacls '..\\outside' /setintegritylevel '(OI)(CI)L'",
        "MSYS2_ARG_CONV_EXCL='*' schtasks /create /f /tn KestrelTest /sc once /st 23:59 /tr cmd",
    ] {
        place.fails(script);
    }
    // These may say that they worked.
    for script in [
        "cmd //c 'mklink /J link ..\\outside'; echo x > link/new.txt",
        "powershell -NoProfile -Command \"Invoke-CimMethod -ClassName Win32_Process -MethodName Create \
         -Arguments @{CommandLine='cmd /c echo x> $(cygpath -w ../outside)\\new.txt'}\"",
        "powershell -NoProfile -Command \"(New-Object -ComObject Shell.Application).ShellExecute('cmd', \
         '/c echo x> $(cygpath -w ../outside)\\new.txt')\"",
    ] {
        place.run(script);
        std::thread::sleep(Duration::from_secs(1));
        assert!(!place.dir.path().join("outside/new.txt").exists(), "{script}");
    }
    let there = std::fs::read_to_string(place.dir.path().join("outside/there.txt"));
    assert_eq!(there.unwrap(), "text\n");
}

/// A link that a command made must not open what it leads to when the project is marked again. This
/// process marks it only once, so another one does it.
#[test]
fn a_link_in_the_project_opens_nothing() {
    if !has_sandbox() {
        return;
    }
    let place = Place::new();
    let link = Command::new("cmd")
        .args(["/c", "mklink", "/J", "link", "..\\outside"])
        .current_dir(place.dir.path().join("project"))
        .output()
        .unwrap();
    assert!(link.status.success(), "{}", text(&link));
    place.works("cat link/there.txt");
    place.fails("echo x >> link/there.txt");
    place.fails("echo x > link/new.txt");
}

#[test]
fn what_is_moved_into_the_project_can_be_changed() {
    if !has_sandbox() {
        return;
    }
    let place = Place::new();
    let from = place.dir.path().join("outside");
    std::fs::rename(from, place.dir.path().join("project/sub/moved")).unwrap();
    place.works("echo more >> sub/moved/there.txt && echo x > sub/moved/new.txt");
    // What the user makes there later gets it from its folder.
    std::fs::write(place.dir.path().join("project/sub/by-user.txt"), "x").unwrap();
    place.works("echo more >> sub/by-user.txt");
}

/// The settings are only held on to while a command runs.
#[test]
fn the_user_can_change_git_settings_between_commands() {
    if !has_sandbox() {
        return;
    }
    let place = Place::new();
    let project = place.dir.path().join("project");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&project)
            .output();
        assert!(out.as_ref().unwrap().status.success(), "{args:?}: {out:?}");
    };
    git(&["init", "-q"]);
    place.works("git status");
    for value in ["one", "two"] {
        git(&["config", "kestrel.test", value]);
        assert_eq!(place.works("git config kestrel.test"), value);
        place.fails("git config kestrel.test three");
        place.fails("echo x >> .git/config");
        place.fails("rm -f .git/config");
        place.fails("cmd //c 'icacls .git\\config /setintegritylevel L'");
        place.fails("cmd //c 'icacls .git /grant *S-1-1-0:F' && rm -f .git/config");
        place.fails("echo x > .git/new && mv -f .git/new .git/config");
        place.fails("mv .git old");
    }
    std::fs::remove_dir_all(project.join(".git")).unwrap();
}

/// Its programs share memory with each other, which must not be with those of the sandbox.
#[test]
fn the_shell_works_next_to_the_users_own() {
    if !has_sandbox() {
        return;
    }
    let place = Place::new();
    let sh = kestrel::process::shell().unwrap();
    let mut own = Command::new(sh.get_program())
        .args(["-c", "sleep 20; true"])
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(place.works("ls ../outside | wc -l"), "1");
    // Git starts the shell too, for a hook.
    place.works("git init -q own && mkdir -p own/.git/hooks && printf '#!/bin/sh\\necho ran > hook.txt\\n' > own/.git/hooks/pre-commit");
    place.works("cd own && git -c user.name=a -c user.email=a@b.invalid commit -q --allow-empty -m x && cat hook.txt");
    own.kill().unwrap();
    own.wait().unwrap();
}

/// With them would go the hold on the files that they must not replace.
#[test]
fn what_a_command_leaves_behind_is_ended() {
    if !has_sandbox() {
        return;
    }
    let place = Place::new();
    let start = Instant::now();
    place.works("(sleep 4; echo x > late.txt) > /dev/null 2>&1 < /dev/null & echo started");
    assert!(start.elapsed() < Duration::from_secs(4));
    std::thread::sleep(Duration::from_secs(5));
    assert!(!place.dir.path().join("project/late.txt").exists());
}

#[test]
fn programs_that_heed_the_usual_settings_have_no_network() {
    if !has_sandbox() {
        return;
    }
    let place = Place::new();
    let out = place.fails("curl -sS -m 10 https://example.com");
    assert!(out.contains("127.0.0.1"), "{out}");
    place.fails("git ls-remote https://github.com/git/git HEAD");
}

fn is_test_machine() -> bool {
    std::env::var_os("GITHUB_ACTIONS").is_some()
}

/// Only on a machine that is thrown away afterwards.
#[test]
fn only_an_allowed_command_can_read_keys() {
    let keys = dirs::home_dir().unwrap().join(".aws");
    if !is_test_machine() || !has_sandbox() {
        return;
    }
    assert!(!keys.exists());
    std::fs::create_dir(&keys).unwrap();
    std::fs::write(keys.join("credentials"), "made-up").unwrap();
    let place = Place::new();
    let read = "cat ~/.aws/credentials";
    let refused = place.asks(read, false);
    assert!(!refused.contains("made-up"), "{refused}");
    assert!(refused.contains("sandbox_readable"), "{refused}");
    // Also not with a network, unless it runs a program that these keys are for.
    let refused = place.asks(read, true);
    assert!(!refused.contains("made-up"), "{refused}");
    let allowed = place.asks(&format!("{read} # aws"), true);
    assert!(allowed.contains("made-up"), "{allowed}");
    // But not change them, or put anything there, as other programs could then run it.
    std::fs::create_dir(keys.join("later")).unwrap();
    for change in [
        "echo x >> ~/.aws/credentials",
        "rm -f ~/.aws/credentials",
        "mv ~/.aws/credentials ~/.aws/other",
        "echo x > ~/.aws/config",
        "echo x > ~/.aws/later/new",
        "mkdir ~/.aws/new",
        "mv ~/.aws ~/other",
    ] {
        let out = place.asks(&format!("{change} # aws"), true);
        assert!(!out.contains("exit_code: 0"), "{change}: {out}");
    }
    place.fails("echo x >> ~/.aws/credentials");
    // The user's own programs still can.
    let own = std::fs::read_to_string(keys.join("credentials")).unwrap();
    assert_eq!(own, "made-up");
    std::fs::remove_dir_all(keys).unwrap();
}

#[test]
fn an_allowed_command_can_download_packages() {
    if !is_test_machine() || !has_sandbox() {
        return;
    }
    let place = Place::new();
    // These machines keep the downloads elsewhere than others.
    let install = "echo '{}' > package.json; \
                   npm_config_cache=\"$LOCALAPPDATA/npm-cache\" npm install is-odd 2>&1 | tail -4";
    let refused = place.asks(install, false);
    assert!(refused.contains("`network: true`"), "{refused}");
    let allowed = place.asks(install, true);
    assert!(allowed.contains("added"), "{allowed}");
    place.works("node -e \"require('is-odd')(1)\"");
    // Only such commands may change what other projects also use.
    let cache = "\"$LOCALAPPDATA/npm-cache/kestrel-test\"";
    place.fails(&format!("echo x > {cache}"));
    // What it brought belongs to the project.
    place.works("rm -r node_modules");
}

#[test]
fn the_model_is_told_where_commands_can_write() {
    if !has_sandbox() {
        return;
    }
    let refused = Place::new().asks("echo x > ../outside/new.txt", false);
    assert!(refused.contains("sandbox_writable"), "{refused}");
}

#[test]
fn a_home_folder_is_not_opened() {
    if !has_sandbox() {
        return;
    }
    let home = dirs::home_dir().unwrap();
    let refused = build_sandboxed_command("echo x", &home, &home, SandboxMode::Auto, &[]);
    let problem = refused.unwrap_err().to_string();
    assert!(problem.contains("folder of a project"), "{problem}");
}
