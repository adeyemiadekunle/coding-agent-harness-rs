//! How Kestrel runs Git for itself.
//!
//! A project's own Git settings can name programs that Git starts, even for `git status`: file
//! monitors, hooks, filters, merge drivers and more. A project may come from a stranger, and a
//! sandboxed command may have changed the settings, so such programs must not run freely here.

use crate::paths::PathExt;
use crate::sandbox::{self, Access};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Settings that start a program while Kestrel works with a repository.
const PROGRAMS: &str = r"^(filter\..*\.(clean|smudge|process)|merge\..*\.driver|gpg\.(.*\.)?program|core\.(sshcommand|gitproxy|askpass|alternaterefscommand)|remote\..*\.(uploadpack|receivepack|vcs)|credential\.(.*\.)?helper|protocol\..*)$";

/// Applied to every command. Empty turns a file monitor off in all versions of Git. The user's
/// hooks and signing key are for their own commits.
const NEVER: [&str; 10] = [
    "-c",
    "core.fsmonitor=",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "commit.gpgSign=false",
    "-c",
    "merge.verifySignatures=false",
    "-c",
    "log.showSignature=false",
];

fn base(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(NEVER).current_dir(dir);
    quiet_env(&mut cmd);
    cmd
}

fn quiet_env(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(sandbox::is_secret_env_var) {
            cmd.env_remove(&key);
        }
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
}

/// The settings above that this repository makes itself, not the user for all of theirs.
fn project_programs(dir: &Path) -> Result<Vec<String>> {
    let ask = |scope: bool| {
        let mut cmd = base(dir);
        cmd.args(["config", "-z"]);
        if scope {
            cmd.arg("--show-scope");
        }
        cmd.args(["--get-regexp", PROGRAMS]).output()
    };
    let mut scoped = true;
    let mut out = ask(true).context("could not run git")?;
    // Git before 2.26 does not know scopes. Then the user's own settings count too.
    if !matches!(out.status.code(), Some(0 | 1)) {
        scoped = false;
        out = ask(false)?;
    }
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let mut fields = text.split('\0').filter(|f| !f.is_empty());
    let mut names = Vec::new();
    while let Some(first) = fields.next() {
        let (scope, entry) = if scoped {
            (first, fields.next().unwrap_or_default())
        } else {
            ("local", first)
        };
        if matches!(scope, "local" | "worktree") {
            names.push(entry.split('\n').next().unwrap_or(entry).to_string());
        }
    }
    Ok(names)
}

/// Only looks at the repository: starts none of its programs, fetches nothing and changes nothing.
/// Files that need a filter of this repository may show as changed.
pub(crate) fn look(dir: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = base(dir);
    for name in project_programs(dir)? {
        let Some(driver) = name
            .strip_prefix("filter.")
            .and_then(|rest| rest.rsplit_once('.'))
            .map(|(driver, _)| driver)
        else {
            continue;
        };
        // `-c` ends the name at the first `=`, so this one could not be turned off.
        anyhow::ensure!(
            !driver.contains('='),
            "this repository has a Git filter with an unusual name"
        );
        for (setting, value) in [
            ("clean", ""),
            ("smudge", ""),
            ("process", ""),
            ("required", "false"),
        ] {
            cmd.arg("-c")
                .arg(format!("filter.{driver}.{setting}={value}"));
        }
    }
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        // No protocol has this name, so nothing is fetched by older versions either.
        .env("GIT_ALLOW_PROTOCOL", "none");
    let (first, rest) = args.split_first().context("no git command")?;
    cmd.arg(first);
    match *first {
        "status" => {
            cmd.arg("--ignore-submodules=dirty");
        }
        "diff" => {
            cmd.args([
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=dirty",
            ]);
        }
        _ => {}
    }
    cmd.args(rest).output().context("could not run git")
}

/// Works with the repository, as for a worktree or a merge. Programs that the repository names,
/// such as those of git-crypt, are needed for a correct result, so they run in the sandbox. Where
/// there is no sandbox, neither have the commands of the model.
pub(crate) fn work(dir: &Path, args: &[&str], env: &[(&str, &Path)]) -> Result<Output> {
    let mut cmd = if !project_programs(dir)?.is_empty() && sandbox::os_sandbox_available() {
        let dir = dir.canonical().unwrap_or_else(|_| dir.to_path_buf());
        let mut all: Vec<&str> = NEVER.to_vec();
        all.extend(args);
        let access = Access {
            writable: true,
            folders: Vec::new(),
            also_writable: repository_dirs(&dir),
            caches: Vec::new(),
            protect_git: false,
            network: false,
            localhost: false,
            // Git itself may need a key, as to sign a commit.
            private: sandbox::Private {
                is_used: true,
                ..Default::default()
            },
        };
        let mut cmd = sandbox::confined("git", &all, &dir, &access)?;
        cmd.current_dir(&dir);
        quiet_env(&mut cmd);
        cmd
    } else {
        let mut cmd = base(dir);
        cmd.args(args);
        cmd
    };
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.output()
        .with_context(|| format!("failed spawning git {args:?}"))
}

/// Where a repository keeps its files and its history, which can be outside of `dir`.
fn repository_dirs(dir: &Path) -> Vec<PathBuf> {
    ["--show-toplevel", "--git-common-dir", "--git-dir"]
        .iter()
        .filter_map(|what| base(dir).args(["rev-parse", what]).output().ok())
        .filter(|out| out.status.success())
        .filter_map(|out| {
            dir.join(String::from_utf8_lossy(&out.stdout).trim())
                .canonical()
                .ok()
        })
        .collect()
}
