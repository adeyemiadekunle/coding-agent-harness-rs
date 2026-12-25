//! The polyglot eval tasks: hidden tests must fail on the starting code and pass on the solution.

use kestrel::eval::{builtin_polyglot_eval_tasks, EvalTask};
use std::path::Path;
use std::process::Command;

fn sh(command: &str, dir: &Path) -> (bool, String) {
    let out = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(dir)
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    (
        out.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn check(task: &EvalTask) {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = here.join("evals/polyglot").join(&task.id);
    let probe = task.requires.as_deref().unwrap();
    if !sh(probe, here).0 {
        let required = std::env::var_os("REQUIRE_ALL_EVAL_TOOLS").is_some();
        assert!(!required, "{}: `{probe}` failed", task.id);
        eprintln!("skipped {}: `{probe}` failed", task.id);
        return;
    }
    for solved in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in &task.files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        if solved {
            copy_tree(&source.join("solution"), dir.path());
        }
        for (path, text) in &task.hidden_files {
            std::fs::write(dir.path().join(path), text).unwrap();
        }
        let (passed, output) = sh(&task.verify_cmd, dir.path());
        assert_eq!(passed, solved, "{} solved={solved}:\n{output}", task.id);
    }
}

#[test]
fn hidden_tests_accept_only_the_solutions() {
    let tasks = builtin_polyglot_eval_tasks();
    assert_eq!(tasks.len(), 4);
    tasks.iter().for_each(check);
}
