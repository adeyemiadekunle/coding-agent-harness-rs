//! Tab after `kestrel` in the shells that this computer has.

use std::path::Path;
use std::process::{Command, Stdio};
use tempfile::TempDir;

const KESTREL: &str = env!("CARGO_BIN_EXE_kestrel");

/// The only file where the shells run.
const FILE: &str = "schema.json";

/// Where Kestrel has nothing to offer, the shell offers files.
fn check(line: &str, found: &[&str], wanted: &[&str]) {
    match wanted {
        [] => assert!(
            matches!(found, [file] if file.ends_with(FILE)),
            "{line}: {found:?}"
        ),
        _ => assert_eq!(found, wanted, "{line}"),
    }
}

/// What the script prints, in a shell that finds Kestrel. `None` if there is no such shell.
fn run(program: &str, args: &[&str], script: &str) -> Option<Vec<String>> {
    // Apart from each other, as some shells put files of their own into the home folder.
    let (home, project) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    std::fs::write(project.path().join(FILE), "{}").unwrap();
    let dirs = std::env::var_os("PATH").unwrap_or_default();
    let own = Path::new(KESTREL).parent().unwrap().to_path_buf();
    let path = std::env::join_paths(std::iter::once(own).chain(std::env::split_paths(&dirs)));
    let run = Command::new(program)
        .args(args)
        .arg(script)
        .env("PATH", path.unwrap())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env_remove("ZDOTDIR")
        .current_dir(project.path())
        .stdin(Stdio::null())
        .output();
    let out = match run {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        other => other.unwrap(),
    };
    let problems = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{program}: {problems}");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let lines = text.lines().map(|line| line.trim().to_string());
    Some(lines.filter(|line| !line.is_empty()).collect())
}

/// What has been typed, and what each shell then puts in its place.
const CASES: [(&str, &[&str]); 5] = [
    ("mc", &["mcp"]),
    ("--mode read", &["read-only"]),
    ("--mode read-only mcp log", &["login", "logout"]),
    ("run --sch", &["--schema"]),
    ("run x --schema ", &[]),
];

#[cfg(unix)]
#[test]
fn bash_completes() {
    let with = |line: &str| {
        let script = format!(
            r#"eval "$(kestrel completions bash)"
            COMP_LINE='kestrel {line}'; COMP_POINT=${{#COMP_LINE}}
            _kestrel; printf '%s\n' "${{COMPREPLY[@]}}""#
        );
        run("bash", &["--norc", "-c"], &script)
    };
    for (line, wanted) in CASES {
        let Some(found) = with(line) else { return };
        assert_eq!(found, wanted, "{line}");
    }
    // It wants the part after the last of these signs only.
    assert_eq!(with("--mode=read").unwrap(), ["read-only"]);
    let models = with("--model anthropic/claude-").unwrap();
    assert!(!models.is_empty());
}

#[test]
fn zsh_completes() {
    for (line, wanted) in CASES {
        let script = format!(
            r#"compdef() {{ :; }}; eval "$(kestrel completions zsh)"
            _describe() {{ print -rl -- "${{(@P)2}}"; }}; _files() {{ print -l *; }}
            words=("${{(@s: :)${{:-kestrel {line}}}}}"); CURRENT=$#words; _kestrel"#
        );
        let Some(found) = run("zsh", &["-f", "-c"], &script) else {
            return;
        };
        let names: Vec<&str> = found.iter().filter_map(|l| l.split(':').next()).collect();
        check(line, &names, wanted);
    }
}

#[test]
fn fish_completes() {
    for (line, wanted) in CASES {
        let script = format!("kestrel completions fish | source; complete -C 'kestrel {line}'");
        let Some(found) = run("fish", &["--no-config", "-c"], &script) else {
            return;
        };
        let names: Vec<&str> = found.iter().filter_map(|l| l.split('\t').next()).collect();
        check(line, &names, wanted);
    }
}

#[test]
fn powershell_completes() {
    for (line, wanted) in CASES {
        let script = format!(
            "kestrel completions powershell | Out-String | Invoke-Expression; \
             $line = 'kestrel {line}'; \
             (TabExpansion2 $line $line.Length).CompletionMatches | \
             ForEach-Object {{ $_.CompletionText }}"
        );
        let args = ["-NoProfile", "-NonInteractive", "-Command"];
        let Some(found) = run("pwsh", &args, &script) else {
            return;
        };
        let names: Vec<&str> = found.iter().map(String::as_str).collect();
        check(line, &names, wanted);
    }
}
