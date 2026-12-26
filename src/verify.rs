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

/// Tests and examples have to compile too.
pub(crate) const CARGO_CHECK: &str = "cargo check --offline --message-format=short --all-targets";
const TSC: &str = "npx --no-install tsc --noEmit --pretty false";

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

/// The checks for files in the project and in the other folders that are worked in.
pub(crate) fn checks_in(policy: &WorkspacePolicy, files: &[PathBuf]) -> Vec<Check> {
    let root = |file: &PathBuf| policy.root_of(file).unwrap_or(&policy.canonical_root);
    let own = |top: &Path| -> Vec<PathBuf> {
        let own = files.iter().filter(|file| root(file) == top);
        own.cloned().collect()
    };
    policy
        .roots()
        .flat_map(|top| checks_for(top, &own(top)))
        .collect()
}

/// Picks compile checks for `files`, using the project that each one belongs to.
pub fn checks_for(root: &Path, files: &[PathBuf]) -> Vec<Check> {
    let mut projects: BTreeMap<PathBuf, &str> = BTreeMap::new();
    let mut python = Vec::new();
    for file in files {
        let (manifest, command) = match file.extension().and_then(|e| e.to_str()) {
            Some("rs") => ("Cargo.toml", CARGO_CHECK),
            Some("ts" | "tsx" | "mts" | "cts") => ("tsconfig.json", TSC),
            Some("go") => ("go.mod", "go vet ./..."),
            Some("py") if file.is_file() => {
                python.push(file);
                continue;
            }
            _ => match file.file_name().and_then(|n| n.to_str()) {
                Some("Cargo.toml") => ("Cargo.toml", CARGO_CHECK),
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
        .flat_map(|(manifest, command)| {
            let dir = manifest.parent().unwrap_or(root).to_path_buf();
            let commands = match command {
                TSC => match part_configs(&manifest) {
                    parts if parts.is_empty() => vec![TSC.to_string()],
                    parts => parts
                        .iter()
                        .map(|part| format!("{TSC} -p {}", shell_single_quote(part)))
                        .collect(),
                },
                _ => vec![command.to_string()],
            };
            commands.into_iter().map(move |command| Check {
                dir: dir.clone(),
                command,
            })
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

/// The configs that a `tsconfig.json` without files of its own refers to. Checking such a config, as
/// Vite projects have, checks nothing and succeeds.
fn part_configs(tsconfig: &Path) -> Vec<String> {
    static PATTERNS: OnceLock<[Regex; 3]> = OnceLock::new();
    let [comments, no_files, path] = PATTERNS.get_or_init(|| {
        [
            r"(?m)/\*[\s\S]*?\*/|^\s*//.*$",
            r#""files"\s*:\s*\[\s*\]"#,
            r#""path"\s*:\s*"([^"]+)""#,
        ]
        .map(|re| Regex::new(re).unwrap())
    });
    let text = std::fs::read_to_string(tsconfig).unwrap_or_default();
    let text = comments.replace_all(&text, "");
    let Some((_, references)) = text.split_once("\"references\"") else {
        return Vec::new();
    };
    if !no_files.is_match(&text) {
        return Vec::new();
    }
    path.captures_iter(references)
        .take(8)
        .map(|found| found[1].to_string())
        .collect()
}

/// Whether a check that passed has also looked at `file`. When in doubt it has not: Kestrel then
/// runs its own check, which is quick after a build.
pub fn covers(command: &str, dir: &Path, file: &Path) -> bool {
    static RE: OnceLock<[Regex; 4]> = OnceLock::new();
    if let Some((cd, rest)) = command.split_once("&&") {
        let to = cd.trim().strip_prefix("cd ").map(str::trim);
        return to.is_some_and(|to| covers(rest, &dir.join(to), file));
    }
    if !is_check_command(command) {
        return false;
    }
    let [cargo_all, cargo_part, go, tsc] = RE.get_or_init(|| {
        [
            r"\bcargo\s+(\+\S+\s+)?(test|nextest)\b|\bcargo\b.*\s--(all-targets|tests)\b",
            r"\s(-p|--package|--lib|--bins?|--test|--doc|--examples?|--benches|--bench|--exclude|--manifest-path)\b",
            r"\bgo\s+(test|vet)\b.*\s\./\.\.\.(\s|$)",
            r"\btsc\b|\btype-?check\b",
        ]
        .map(|re| Regex::new(re).unwrap())
    });
    let extension = file.extension().and_then(|e| e.to_str());
    let manifest = match extension {
        Some("rs") => "Cargo.toml",
        Some("toml") if file.ends_with("Cargo.toml") => "Cargo.toml",
        Some("go") => "go.mod",
        Some("ts" | "tsx" | "mts" | "cts") => "tsconfig.json",
        _ => return false,
    };
    let project = file
        .ancestors()
        .skip(1)
        .find(|d| d.join(manifest).is_file());
    let same_project = project.and_then(|p| p.canonicalize().ok()) == dir.canonicalize().ok();
    match manifest {
        "Cargo.toml" => {
            let whole =
                command.contains("--workspace") && project.is_some_and(|p| p.starts_with(dir));
            cargo_all.is_match(command) && !cargo_part.is_match(command) && (same_project || whole)
        }
        "go.mod" => go.is_match(command) && same_project,
        _ => {
            tsc.is_match(command)
                && same_project
                && project.is_some_and(|p| part_configs(&p.join(manifest)).is_empty())
        }
    }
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
