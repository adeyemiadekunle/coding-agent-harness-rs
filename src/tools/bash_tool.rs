use crate::llm::types::ToolDefinition;
use crate::process::run_captured;
use crate::project_changes::Change;
use crate::sandbox::{is_enforced, SandboxMode};
use crate::tools::{truncate_keeping_all, Tool, ToolContext, ToolOutput};
use regex::Regex;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 600;

/// What the model should know about a failure that the sandbox may be the reason for. Without it, it
/// would look for the mistake in the project.
fn advice(command: &str, output: &str, network: bool, success: bool, ctx: &ToolContext) -> String {
    let policy = &ctx.policy;
    let mut advice = String::new();
    if policy.sandbox_mode != SandboxMode::None {
        let hidden =
            crate::sandbox::hidden_variables(command, output, &policy.sandbox_passthrough_env);
        if !hidden.is_empty() {
            let (names, quoted) = (hidden.join("`, `"), hidden.join("\", \""));
            advice.push_str(&format!(
                "\n[Set, but hidden from commands, as a password or key may be in it: `{names}`. If this command has \
                 to have it, tell the user, who can allow it with `sandbox_passthrough_env = [\"{quoted}\"]` in \
                 their own settings.]"
            ));
        }
    }
    if !is_enforced(policy.sandbox_mode) {
        return advice;
    }
    let no_port = !network && lacked_port(output);
    // Some programs do not say that it was the network.
    let has_error = || !success || output.to_ascii_lowercase().contains("error");
    let no_network = !network && (lacked_network(output) || wants_network(command) && has_error());
    if no_port || no_network {
        advice.push_str(
            "\n[this command had no network, which may be why it failed. If it needs one, call the tool again with \
             `network: true`; the user may be asked.",
        );
        if no_port && cfg!(target_os = "macos") {
            advice.push_str(
                " To open a port counts as well. The user can allow that for all commands, on this computer only, \
                 with `sandbox_localhost = true` in the settings.",
            );
        }
        advice.push(']');
    }
    if network && crate::sandbox::lacked_github_token(command, output) {
        advice.push_str(
            "\n[There is a token for GitHub, but only a command that runs `gh` and no other program of its own \
             gets it. Run `gh` by itself, without variables or `$(…)`. For a long text, use `--body-file - <<'EOF'`.]",
        );
    }
    let root = &policy.canonical_root;
    let refusals: &[&str] = if cfg!(windows) {
        &["Permission denied", "Access is denied", "EPERM", "EACCES"]
    } else {
        &["Operation not permitted", "Read-only file system"]
    };
    let is_refused = refusals.iter().any(|refusal| output.contains(refusal));
    if crate::sandbox::lacked_keys(output) {
        advice.push_str(
            "\n[Commands cannot read the keys in places such as ~/.ssh, ~/.aws or the macOS Keychain. If this one \
             has to, tell the user, who can allow a place with `sandbox_readable` in the settings, such as \
             ~/Library/Keychains.]",
        );
    } else if output.contains("sandbox_apply: Operation not permitted") {
        advice.push_str(
            "\n[This program starts a sandbox of its own, which cannot be done in the one that commands run in \
             already. Switch its own off: `swift build --disable-sandbox`, and for `xcodebuild` \
             `-IDEPackageSupportDisableManifestSandbox=1 -IDEPackageSupportDisablePluginExecutionSandbox=1`.]",
        );
    } else if is_refused && crate::git_dirs::is_part(root) {
        advice.push_str(&format!(
            "\n[Commands can only change files in {}, which is a part of its Git repository. So Git can \
             commit, but not change files elsewhere in the repository, as when switching branches.]",
            root.display()
        ));
    } else if is_refused && !no_port && !no_network {
        advice.push_str(
            "\n[Commands can only write in the project and in temporary folders. If this one has to write \
             elsewhere, tell the user, who can allow a folder with `sandbox_writable` in the settings.]",
        );
    }
    advice
}

pub struct BashTool;

/// Whether a command looks meant to edit files, or says that it did.
fn claims_edits(command: &str, output: &str) -> bool {
    static RE: OnceLock<[Regex; 4]> = OnceLock::new();
    let [harmless, edits, program, says_so] = RE.get_or_init(|| {
        [
            r"\d?>&\d|[&\d]?>>?\s*/dev/\w+|[-=]>",
            r#"(?x) \bsed\s+(-\w+\s+)*-\w*i | \bperl\s+-\w*i | \btee\b | \bpatch\b | \bgit\s+apply\b
             | \.write(_text|_bytes|lines)?\( | writeFile | \bopen\([^)]*,\s*(mode=)?['"][wa+]
             | (^|[^>])>>?\s*["']?[\w$~-]*[./]"#,
            r"\b(python3?|node|ruby|perl|php|sh|bash|deno|bun|npx)\b",
            r"(?i)\b(updated|modified|replaced|rewrote|rewritten|migrated|wrote)\b",
        ]
        .map(|re| Regex::new(re).expect("valid"))
    });
    edits.is_match(&harmless.replace_all(command, ""))
        || program.is_match(command) && says_so.is_match(output)
}

/// Whether the exit code can hide that a command failed, as in `npm test 2>&1 | tail`. Not for
/// commands that only show or search text, which may contain the words of an error.
fn hides_failure(command: &str) -> bool {
    static RE: OnceLock<[Regex; 2]> = OnceLock::new();
    let [hides, shows] = RE.get_or_init(|| {
        [
            r"\|\s*(tail|head|cat|tee|grep|sed|awk|sort|uniq|cut|tr|wc)\b|\|\|\s*(true|:|echo)|;\s*(echo|true)\b",
            r"^\s*(cat|grep|rg|sed|awk|head|tail|ls|find|echo|printf|git\s+(log|show|diff|grep|blame))\b",
        ]
        .map(|re| Regex::new(re).expect("valid"))
    });
    hides.find(command).is_some_and(|hiding| {
        let before = &command[..hiding.start()];
        let start = ["&&", ";", "\n"]
            .iter()
            .filter_map(|end| before.rfind(end).map(|at| at + end.len()))
            .max();
        !shows.is_match(&before[start.unwrap_or(0)..])
    })
}

/// Whether a command seems to have failed because it had no network.
fn lacked_network(output: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)could not resolve|couldn't resolve|name resolution|ENOTFOUND|EAI_AGAIN|getaddrinfo|nodename nor servname|network is unreachable|failed to lookup address|no such host|(connect|listen|bind|socket)\S* E(PERM|ACCES)|(connect|bind|listen|socket)[^\n]*operation not permitted|error sending request|failed to establish a new connection|error connecting to|gh auth login|127\.0\.0\.1(:| port )9\b|proxy 127\.0\.0\.1|cannot connect to proxy",
        )
        .expect("valid")
    })
    .is_match(output)
}

/// Whether a command seems to have failed because it could not open a port, for which it needs the
/// network too.
fn lacked_port(output: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(listen|bind)\S* E(PERM|ACCES)|(listen|bind)[^\n]*operation not permitted|operation not permitted[^\n]*\b(bind|listen)|(\.bind\(|\.listen\(|create_server)(?s:.{0,600}?)operation not permitted",
        )
        .expect("valid")
    })
    .is_match(output)
}

/// Whether a command is one that fetches something. Some of these, such as npm, wait for a network
/// without a word.
fn wants_network(command: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?x) \b(npm|pnpm|yarn|bun|pip3?|uv|poetry|gem|bundle|composer|cargo|go|brew|apt|apt-get)
                 \s+([^;&|\n]*\s)?(i|ci|install|add|update|upgrade|get|fetch|download|sync|audit|publish)\b
             | \byarn\s*($|[;&|])
             | \b(npx|bunx|uvx|curl|wget|ssh|scp|rsync)\s
             | \bgit\s+([^;&|\n]*\s)?(clone|fetch|pull|push|ls-remote)\b
             | \bgh\s+(api|issue|pr|release|repo|run|search|workflow)\b",
        )
        .expect("valid")
    })
    .is_match(command)
}

fn describe_changes(changes: &[(PathBuf, Change)], root: &Path) -> String {
    const SHOWN: usize = 12;
    let mut names: Vec<String> = changes
        .iter()
        .take(SHOWN)
        .map(|(path, change)| {
            let name = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
            match change {
                Change::Created => format!("{name} (new)"),
                Change::Edited => name.into_owned(),
                Change::Deleted => format!("{name} (deleted)"),
            }
        })
        .collect();
    if changes.len() > SHOWN {
        names.push(format!("and {} more", changes.len() - SHOWN));
    }
    format!(
        "[{} project file(s) changed while this ran: {}]",
        changes.len(),
        names.join(", ")
    )
}

impl Tool for BashTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bash".into(),
            description: "Run a shell command in the workspace: tests, builds, git and other programs. To read, search or change files, use the tools for that. For a server or watcher, use task_start.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to run via sh -c" },
                    "timeout_secs": { "type": "integer", "description": "Time limit in seconds (default 120, at most 600). Set it for long builds and tests." },
                    "working_dir": { "type": "string", "description": "Folder to run it in, relative to the workspace, or the full path of another folder of the user" },
                    "network": { "type": "boolean", "description": "Set to true for a command that needs the network, such as installing packages, `git push` or `gh`, or that opens a port. The user may be asked. Without it there is no network." }
                },
                "required": ["command"]
            }),
        }
    }

    fn runs_alongside(&self, args: &Value, ctx: &ToolContext) -> bool {
        // Questions for approval have to come one at a time.
        let command = args["command"].as_str().unwrap_or_default();
        !ctx.policy.may_ask_about(command, args["network"] == true)
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(cmd) = args.get("command").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: command");
        };
        let network = args["network"] == true;
        if let Err(e) = ctx.policy.check_command(cmd, network) {
            return ToolOutput::err(e.to_string());
        }

        let cwd = match args.get("working_dir").and_then(|v| v.as_str()) {
            Some(dir) => match ctx.policy.resolve_workspace_path(dir) {
                Ok(p) => p,
                Err(e) => return ToolOutput::err(e.to_string()),
            },
            None => ctx.policy.canonical_root.clone(),
        };
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);

        let command = match ctx.policy.shell(cmd, &cwd, network) {
            Ok(c) => c,
            Err(e) => return ToolOutput::err(e.to_string()),
        };
        let root = &ctx.policy.canonical_root;
        let before = ctx.checkpoints.project_state(&ctx.policy);
        let run = match run_captured(command, None, Duration::from_secs(timeout_secs)) {
            Ok(r) => r,
            Err(e) => return ToolOutput::err(format!("failed spawning command: {e}")),
        };

        let mut combined = String::new();
        let redirects = ctx.policy.roots().map(crate::git_dirs::remove_redirects);
        if redirects.fold(false, |any, removed| any | removed) {
            combined.push_str("[.git/commondir was removed: it belongs to Git itself]\n");
        }
        if run.timed_out {
            combined.push_str(&format!("[timed out after {timeout_secs}s]\n"));
        }
        if run.stopped {
            combined.push_str("[ended early: the user stopped the turn]\n");
        }
        if run.killed_leftovers {
            combined.push_str(
                "[background processes left by this command were stopped; use task_start for long-running processes]\n",
            );
        }
        if !run.stdout.trim().is_empty() {
            combined.push_str(&run.stdout);
        }
        if !run.stderr.trim().is_empty() {
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str("[stderr]\n");
            combined.push_str(&run.stderr);
        }
        if combined.trim().is_empty() {
            combined = "(no output)".into();
        }

        let mut content = format!(
            "exit_code: {}\n{}",
            run.code(),
            truncate_keeping_all(&combined, 24_000, 400, root)
        );
        let changes = before.and_then(|b| ctx.checkpoints.mark_changed_since(&b, &ctx.policy));
        if changes.is_none() {
            ctx.checkpoints.mark_unwatched_command();
            if let Some(remark) = ctx.checkpoints.remark_on_size() {
                content.push_str(&format!("\n{remark}"));
            }
        }
        if run.timed_out {
            let more = if timeout_secs < MAX_TIMEOUT_SECS {
                format!("set `timeout_secs` higher (at most {MAX_TIMEOUT_SECS}), or ")
            } else {
                String::new()
            };
            content.push_str(&format!(
                "\n[It was stopped at its time limit, and may have been working. If it needs longer, {more}run it \
                 with the task_start tool, which has no limit.]"
            ));
        }
        let failed = !run.success() || hides_failure(cmd);
        if failed {
            content.push_str(&advice(cmd, &combined, network, run.success(), ctx));
        }
        match changes {
            Some(changes) if !changes.is_empty() => {
                content.push_str(&format!("\n{}", describe_changes(&changes, root)));
            }
            Some(_) if run.success() && claims_edits(cmd, &combined) => content.push_str(
                "\n[no project file changed, whatever the output says. Files that Git ignores are \
                 not checked. If this was meant to edit code, what it looks for does not match the \
                 files: read one of them, and use edit_file with the exact text.]",
            ),
            _ => {}
        }

        ToolOutput {
            content,
            is_error: !run.success(),
            extra_parts: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{claims_edits, hides_failure, lacked_network, lacked_port, wants_network};

    #[test]
    fn a_missing_network_is_recognised() {
        for output in [
            "curl: (6) Could not resolve host: example.com",
            "npm error code ENOTFOUND",
            "Error: listen EPERM: operation not permitted 127.0.0.1:3000",
            "[Errno 1] bind: Operation not permitted",
            "error connecting to api.github.com",
            // It could not read the Keychain either.
            "To get started with GitHub CLI, please run:  gh auth login",
        ] {
            assert!(lacked_network(output), "{output}");
        }
        assert!(!lacked_network("error[E0425]: cannot find value `connect`"));
    }

    #[test]
    fn a_port_that_could_not_be_opened_is_recognised() {
        for output in [
            "Error: listen EPERM: operation not permitted 0.0.0.0",
            "listen tcp 127.0.0.1:0: bind: operation not permitted",
            "PermissionError: [Errno 1] Operation not permitted (while attempting to bind on address ('127.0.0.1', 0))",
            "    self.socket.bind(self.server_address)\n    ~~~~^^^^\nPermissionError: [Errno 1] Operation not permitted",
            "Operation not permitted - bind(2) for \"127.0.0.1\" port 3000 (Errno::EPERM)",
        ] {
            assert!(lacked_port(output), "{output}");
        }
        for output in [
            "touch: /etc/x: Operation not permitted",
            "Error: listen EADDRINUSE: address already in use :::3000",
        ] {
            assert!(!lacked_port(output), "{output}");
        }
    }

    #[test]
    fn failures_hidden_by_the_exit_code_are_recognised() {
        for command in [
            "npm test 2>&1 | tail -20",
            "cd api && python3 -m pytest | grep -v PASSED",
            "make || true",
            "cargo test; echo done",
            "echo '{}' > package.json; npm install 2>&1 | tail -4",
            "printf x > a.js && node a.js | head",
        ] {
            assert!(hides_failure(command), "{command}");
        }
        for command in [
            "npm test",
            "grep -rn 'Operation not permitted' . | head",
            "git log | head -3",
            "cat log.txt | tail -50",
            "cd api && grep -rn EPERM . | sort | head",
        ] {
            assert!(!hides_failure(command), "{command}");
        }
    }

    #[test]
    fn commands_that_fetch_something_are_recognised() {
        for command in [
            "npm install",
            "cd web && npm ci",
            "yarn",
            "pip install -r requirements.txt",
            "git -C sub fetch origin",
            "npx create-app",
            "cargo add serde",
            "gh pr create --fill",
        ] {
            assert!(wants_network(command), "{command}");
        }
        for command in [
            "cargo build",
            "npm test",
            "make && yarn test",
            "git status",
            "go test ./...",
        ] {
            assert!(!wants_network(command), "{command}");
        }
    }

    #[test]
    fn commands_meant_to_edit_are_recognised() {
        for command in [
            "sed -i '' 's/a/b/' x.py",
            "sed -E -i.bak s/a/b/ x.py",
            "perl -pi -e 's/a/b/' x",
            "echo hi > notes.md",
            "cat >> src/a.rs <<'E'\nfn a() {}\nE",
            "python3 -c \"open('a.py', 'w')\"",
            "node -e \"fs.writeFileSync('a', '')\"",
        ] {
            assert!(claims_edits(command, ""), "{command}");
        }
        for command in [
            "cargo test 2>&1 | tail -5",
            "grep -rn 'x' src > /dev/null 2>&1",
            "awk '$1 > 5' data.csv",
            "grep 'fn a() -> ./b' src",
            "python3 -c \"open('a.py').read()\"",
        ] {
            assert!(!claims_edits(command, "ok"), "{command}");
        }
        assert!(claims_edits("python3 fix.py", "Updated a.py"));
        assert!(!claims_edits("cat CHANGELOG.md", "Updated a.py"));
    }
}
