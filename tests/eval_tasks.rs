//! The harder eval tasks: hidden tests must fail on the starting code and pass on the solution. And
//! what the runner does with them.

use kestrel::config::HarnessConfig;
use kestrel::eval::{
    builtin_long_eval_tasks, builtin_polyglot_eval_tasks, run_eval_suite_jobs, EvalRuns, EvalTask,
};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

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

#[test]
fn long_tasks_give_nothing_for_no_work_and_all_for_the_solution() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR")).join("evals/long");
    let tasks = builtin_long_eval_tasks();
    assert_eq!(tasks.len(), 7);
    let try_one = |task: &EvalTask, solved: bool| {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        for (path, text) in &task.files {
            write(path, text);
        }
        let must = |command: &str| {
            let (is_ok, output) = sh(command, dir.path());
            assert!(is_ok, "{}: `{command}`: {output}", task.id);
        };
        if let Some(setup) = &task.setup_cmd {
            must(setup);
        }
        must("rm -rf .eval && git init -q && git add . && git -c user.name=a -c user.email=a@b.c commit -qm start");
        for turn in 0..=task.then.len() {
            write(&format!(".eval/reply-{}.txt", turn + 1), "Done.");
        }
        if solved {
            let solution = here.join(&task.id).join("solution.py");
            must(&format!("python3 '{}'", solution.display()));
        }
        for (path, text) in &task.hidden_files {
            write(path, text);
        }
        let (passed, output) = sh(&task.verify_cmd, dir.path());
        assert_eq!(passed, solved, "{} solved={solved}:\n{output}", task.id);
        let is_none = output.contains("score: 0/");
        assert_eq!(is_none, !solved, "{} solved={solved}:\n{output}", task.id);
    };
    if !sh(tasks[0].requires.as_deref().unwrap(), &here).0 {
        assert!(std::env::var_os("REQUIRE_ALL_EVAL_TOOLS").is_none());
        eprintln!("skipped: there is no Python here");
        return;
    }
    std::thread::scope(|scope| {
        for task in &tasks {
            scope.spawn(|| [false, true].map(|solved| try_one(task, solved)));
        }
    });
}

// ---- The runner ----

/// Reads one request, and gives the message of the function as the answer of a model.
fn serve(mut stream: TcpStream, answer: &dyn Fn(&Value) -> Value) -> Option<()> {
    let mut data = Vec::new();
    let mut part = [0; 65536];
    let body = loop {
        let count = stream.read(&mut part).ok().filter(|n| *n > 0)?;
        data.extend_from_slice(&part[..count]);
        let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
        let length = head.lines().find_map(|l| l.strip_prefix("content-length:"));
        let length: usize = length.and_then(|l| l.trim().parse().ok()).unwrap_or(0);
        if data.len() >= end + 4 + length {
            break data[end + 4..end + 4 + length].to_vec();
        }
    };
    let message = answer(&serde_json::from_slice(&body).unwrap_or_default());
    let usage = json!({ "prompt_tokens": 100, "completion_tokens": 10,
                        "prompt_tokens_details": { "cached_tokens": 40 } });
    let text = json!({ "choices": [{ "message": message }], "usage": usage }).to_string();
    let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close";
    let answer = format!("{head}\r\ncontent-length: {}\r\n\r\n{text}", text.len());
    stream.write_all(answer.as_bytes()).ok()
}

/// A model on this computer. Returns the settings to use it, as `compatible/test`.
fn model(answer: impl Fn(&Value) -> Value + Send + Sync + 'static) -> HarnessConfig {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let answer = answer.clone();
            std::thread::spawn(move || serve(stream, &*answer));
        }
    });
    let mut config = HarnessConfig::default();
    config.resolve_main_model("compatible/test", Some(url), Some("k".into()), None);
    config
}

fn task(value: Value) -> EvalTask {
    serde_json::from_value(value).unwrap()
}

/// What the user wrote last.
fn asked(body: &Value) -> String {
    let messages = body["messages"].as_array().unwrap();
    let theirs = messages.iter().rev().find(|m| m["role"] == "user");
    theirs.unwrap()["content"].to_string()
}

#[test]
fn a_task_can_go_on_after_a_restart_and_in_a_new_session() {
    let config = model(|body| {
        let text = body["messages"].to_string();
        if text.contains("tool_calls") && !text.contains("GO ON") {
            return json!({ "content": "Noted." });
        }
        if asked(body).contains("FIRST") {
            let args = json!({ "content": "Use tabs", "scope": "global" }).to_string();
            let call = json!({ "id": "c", "type": "function",
                               "function": { "name": "memory_save", "arguments": args } });
            return json!({ "content": null, "tool_calls": [call] });
        }
        let knows = |what: &str| text.contains(what);
        json!({ "content": format!("first={} tabs={}", knows("FIRST"), knows("Use tabs")) })
    });
    let task = task(json!({
        "id": "talk", "title": "t", "prompt": "FIRST", "init_git": true,
        "files": { ".eval/make.sh": "echo made > made.txt" },
        "setup_cmd": "sh .eval/make.sh",
        "then": [{ "prompt": "GO ON", "session": "resumed" }, { "prompt": "NEW", "session": "new" }],
        "verify_cmd": "cat made.txt .eval/reply-*.txt; test ! -e .eval/make.sh && \
                       grep -q Noted .eval/reply-1.txt && \
                       grep -q 'first=true tabs=true' .eval/reply-2.txt && \
                       grep -q 'first=false tabs=true' .eval/reply-3.txt && test -f made.txt",
    }));
    let models = ["compatible/test".to_string()];
    let runs = EvalRuns::Always(3);
    let report = run_eval_suite_jobs(&models, &[task], &config, runs, 3, &|_| ());
    let tries = &report.rows[0].task_outcomes[0].tries;
    assert_eq!(tries.len(), 3);
    for one in tries {
        // Each run has its own memories, or a later one would know them from the start.
        assert!(one.passed, "{one:?}");
        assert_eq!((one.steps, one.tool_calls, one.failed_calls), (4, 1, 0));
        // All sessions count, and the resumed one only once.
        assert_eq!((one.input_tokens, one.output_tokens), (400, 40));
        assert_eq!(one.cached_tokens, 160);
        assert_eq!(one.score, Some(1.0));
    }
}

#[test]
fn work_that_is_almost_right_has_a_score_and_a_broken_run_has_none() {
    let seen = Arc::new(Mutex::new(0));
    let config = model(move |_| {
        *seen.lock().unwrap() += 1;
        json!({ "content": "Done." })
    });
    let one = |id: &str, verify: &str, setup: &str| {
        task(json!({ "id": id, "title": id, "prompt": "p", "files": {},
                     "verify_cmd": verify, "setup_cmd": setup }))
    };
    let tasks = [
        one("part", "echo score: 3/4; exit 1", "true"),
        one("all_but_failed", "echo score: 4/4; exit 1", "true"),
        one("silent", "exit 1", "true"),
        one("broken", "exit 0", "echo oh no; exit 1"),
    ];
    let models = ["compatible/test".to_string()];
    let runs = EvalRuns::Always(1);
    let report = run_eval_suite_jobs(&models, &tasks, &config, runs, 2, &|_| ());
    let row = &report.rows[0];
    let ids: Vec<&str> = row.task_outcomes.iter().map(|t| &*t.id).collect();
    assert_eq!(ids, ["part", "all_but_failed", "silent", "broken"]);
    let scores = row.task_outcomes.iter().map(|t| t.tries[0].score.unwrap());
    assert_eq!(scores.collect::<Vec<_>>(), [0.75, 0.99, 0.0, 0.0]);
    assert!(row.task_outcomes.iter().all(|t| !t.passed));
    let printed = |task: usize| row.task_outcomes[task].tries[0].check_output.as_deref();
    assert_eq!(printed(0), Some("score: 3/4"));
    assert_eq!(printed(3), None);
    let error = row.task_outcomes[3].error.as_deref().unwrap();
    assert!(error.contains("could not be set up") && error.contains("oh no"));
    let shown = kestrel::eval::format_eval_report(&report);
    assert!(shown.contains("passed 0/1, score  75%, 1 steps"), "{shown}");
}

#[test]
fn line_numbers_are_shown_as_the_settings_say() {
    let seen = Arc::new(Mutex::new(String::new()));
    let sent = seen.clone();
    let mut config = model(move |body| {
        let messages = body["messages"].as_array().unwrap();
        let Some(read) = messages.iter().find(|m| m["role"] == "tool") else {
            let args = json!({ "path": "a.txt" }).to_string();
            let call = json!({ "id": "c", "type": "function",
                               "function": { "name": "read_file", "arguments": args } });
            return json!({ "content": null, "tool_calls": [call] });
        };
        *sent.lock().unwrap() = read["content"].as_str().unwrap().to_string();
        json!({ "content": "Done." })
    });
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("settings.toml");
    std::fs::write(&settings, "line_numbers = \"short\"\n").unwrap();
    let loaded = HarnessConfig::load(Some(&settings), dir.path()).unwrap();
    let files = json!({ "a.txt": "one\n  two\n" });
    let task = task(
        json!({ "id": "read", "title": "t", "prompt": "p", "files": files,
                            "verify_cmd": "true" }),
    );
    let models = ["compatible/test".to_string()];
    for (style, expected) in [
        (config.line_numbers, "   1 | one\n   2 |   two\n"),
        (loaded.line_numbers, "1\tone\n2\t  two\n"),
    ] {
        config.line_numbers = style;
        let tasks = std::slice::from_ref(&task);
        run_eval_suite_jobs(&models, tasks, &config, EvalRuns::Always(1), 1, &|_| ());
        assert_eq!(*seen.lock().unwrap(), expected);
    }
}
