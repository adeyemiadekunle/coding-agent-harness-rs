//! Checks that code still compiles after the agent edited it.

use crate::intel::diagnostics::{run_check, DiagnosticsReport};
use crate::policy::WorkspacePolicy;
use crate::tools::custom_tools::shell_single_quote;
use regex::Regex;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// A command to run in `dir` that reports problems without changing the project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub dir: PathBuf,
    pub command: String,
}

/// Prints syntax errors as `file:line:col: error: message`, without writing `__pycache__`.
const PYTHON_SYNTAX_CHECK: &str = "import sys
bad = 0
for f in sys.argv[1:]:
    try:
        compile(open(f, \"rb\").read(), f, \"exec\")
    except SyntaxError as e:
        bad = 1
        print(\"%s:%d:%d: error: %s\" % (f, e.lineno or 1, e.offset or 1, e.msg))
sys.exit(bad)";

/// Picks compile checks for `files`, using the project that each one belongs to.
pub fn checks_for(root: &Path, files: &[PathBuf]) -> Vec<Check> {
    let mut projects: BTreeMap<PathBuf, &str> = BTreeMap::new();
    let mut python = Vec::new();
    for file in files {
        let (manifest, command) = match file.extension().and_then(|e| e.to_str()) {
            Some("rs") => ("Cargo.toml", "cargo check --offline --message-format=short"),
            Some("ts" | "tsx" | "mts" | "cts") => (
                "tsconfig.json",
                "npx --no-install tsc --noEmit --pretty false",
            ),
            Some("go") => ("go.mod", "go vet ./..."),
            Some("py") if file.is_file() => {
                python.push(file);
                continue;
            }
            _ => match file.file_name().and_then(|n| n.to_str()) {
                Some("Cargo.toml") => {
                    ("Cargo.toml", "cargo check --offline --message-format=short")
                }
                Some("go.mod") => ("go.mod", "go vet ./..."),
                _ => continue,
            },
        };
        let project = file
            .ancestors()
            .skip(1)
            .take_while(|dir| dir.starts_with(root))
            .find(|dir| dir.join(manifest).is_file());
        if let Some(dir) = project {
            // `npx` would otherwise offer to download a compiler.
            let has_tsc = |dir: &Path| dir.join("node_modules/typescript").is_dir();
            if manifest != "tsconfig.json" || dir.ancestors().any(has_tsc) {
                projects.insert(dir.join(manifest), command);
            }
        }
    }
    let mut checks: Vec<Check> = projects
        .into_iter()
        .map(|(manifest, command)| Check {
            dir: manifest.parent().unwrap_or(root).to_path_buf(),
            command: command.to_string(),
        })
        .collect();
    if !python.is_empty() {
        let files: Vec<String> = python
            .iter()
            .take(200)
            .map(|f| shell_single_quote(&f.strip_prefix(root).unwrap_or(f).to_string_lossy()))
            .collect();
        let python = if cfg!(windows) { "python" } else { "python3" };
        checks.push(Check {
            dir: root.to_path_buf(),
            command: format!(
                "{python} -c {} {}",
                shell_single_quote(PYTHON_SYNTAX_CHECK),
                files.join(" ")
            ),
        });
    }
    checks
}

/// Whether a shell command is a test, build or lint run whose exit code can be trusted.
pub fn is_check_command(command: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?x)^\s*(cd\s+\S+\s*&&\s*)?([A-Z_][A-Z0-9_]*=\S*\s+)*(
              cargo\s+(\+\S+\s+)?(test|check|build|clippy|nextest)
            | go\s+(test|vet|build)
            | (npm|pnpm|yarn|bun)\s+(run\s+)?(test|build|lint|check|typecheck)
            | (npx\s+(--no-install\s+)?)?(tsc|jest|vitest|eslint)
            | node\s+(\S+\s+)*--test
            | deno\s+(test|check)
            | (python3?\s+-m\s+)?(pytest|unittest|mypy|pyright|ruff\s+check)
            | make | just | mvn | (\./)?gradlew? | (dotnet|swift|zig)\s+(build|test)
            | (bundle\s+exec\s+)?rspec | mix\s+test | ctest
            )\b",
        )
        .unwrap()
    });
    // With these, the exit code can belong to something other than the check.
    re.is_match(command) && !command.contains(['|', ';', '&', '\n'].as_slice())
        || command
            .split_once("&&")
            .is_some_and(|(cd, rest)| cd.trim_start().starts_with("cd ") && is_check_command(rest))
}

/// Runs `checks` and describes the first that failed. A check that could not run, or that failed
/// without naming a place in the code, says nothing about the edits and is skipped.
pub fn first_failure(policy: &WorkspacePolicy, checks: &[Check]) -> (usize, Option<String>) {
    let mut ran = 0;
    for check in checks {
        let Ok(report) = run_check(policy, &check.command, &check.dir) else {
            continue;
        };
        if report.clean {
            ran += 1;
        } else if !report.diagnostics.is_empty() {
            return (ran + 1, Some(describe(&check.command, &report)));
        }
    }
    (ran, None)
}

/// Runs the command the user configured. Any failure counts.
pub fn configured_failure(policy: &WorkspacePolicy, command: &str) -> Option<Option<String>> {
    match run_check(policy, command, &policy.canonical_root) {
        Ok(report) if report.clean => Some(None),
        Ok(report) => Some(Some(describe(command, &report))),
        Err(_) => None,
    }
}

fn describe(command: &str, report: &DiagnosticsReport) -> String {
    let name = if command.contains(PYTHON_SYNTAX_CHECK) {
        "Python syntax check"
    } else {
        command
    };
    format!("{name}\n{}", report.raw_excerpt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_trustworthy_check_commands_count() {
        for good in [
            "cargo test --workspace",
            "cargo +nightly clippy",
            "RUST_LOG=debug cargo test",
            "cd app && npm test",
            "npm run build",
            "python3 -m pytest -q",
            "pytest tests",
            "node --test",
            "go test ./...",
            "make",
        ] {
            assert!(is_check_command(good), "{good}");
        }
        for bad in [
            "cargo test | tail -5",
            "cargo test || true",
            "cargo test; echo done",
            "test -f Cargo.toml",
            "echo cargo test",
            "ls",
            "cargo fmt",
            "rm x && ls",
        ] {
            assert!(!is_check_command(bad), "{bad}");
        }
    }

    #[test]
    fn checks_follow_the_project_of_each_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a/src")).unwrap();
        std::fs::write(root.join("a/Cargo.toml"), "").unwrap();
        std::fs::write(root.join("it's.py"), "x = 1\n").unwrap();
        std::fs::write(root.join("x.ts"), "").unwrap();
        std::fs::write(root.join("tsconfig.json"), "{}").unwrap();
        let checks = checks_for(
            root,
            &[
                root.join("a/src/lib.rs"),
                root.join("a/src/b.rs"),
                root.join("loose.rs"),
                root.join("x.ts"),
                root.join("notes.md"),
                root.join("it's.py"),
            ],
        );
        assert_eq!(checks.len(), 2, "{checks:?}");
        assert_eq!(checks[0].dir, root.join("a"));
        assert!(checks[1].command.ends_with(r#"'it'"'"'s.py'"#));
    }
}
