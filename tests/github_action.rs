//! The script behind `action.yml`, with a model that this test plays.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// Gives these replies one after the other. Returns its address and what it was sent.
fn model(replies: Vec<Value>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let sent = Arc::new(Mutex::new(Vec::new()));
    let log = sent.clone();
    std::thread::spawn(move || {
        let mut replies = replies.into_iter();
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let (mut length, mut line) = (0, String::new());
            while reader.read_line(&mut line).unwrap_or(0) > 2 {
                let (name, value) = line.split_once(':').unwrap_or_default();
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            log.lock().unwrap().push(String::from_utf8(body).unwrap());
            let (status, reply) = match replies.next() {
                Some(delta) => {
                    let reason = match delta["tool_calls"].is_array() {
                        true => "tool_calls",
                        false => "stop",
                    };
                    let choice = json!({ "index": 0, "delta": delta, "finish_reason": reason });
                    let usage = json!({ "prompt_tokens": 1000, "completion_tokens": 100 });
                    let chunk = json!({ "choices": [choice], "usage": usage });
                    ("200 OK", format!("data: {chunk}\n\ndata: [DONE]\n\n"))
                }
                None => ("400 Bad Request", "{}".to_string()),
            };
            let head = "Content-Type: text/event-stream\r\nConnection: close";
            let length = reply.len();
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 {status}\r\n{head}\r\nContent-Length: {length}\r\n\r\n{reply}"
            );
        }
    });
    (url, sent)
}

fn call(tool: &str, args: Value) -> Value {
    let function = json!({ "name": tool, "arguments": args.to_string() });
    json!({
        "content": "I look at it first.",
        "tool_calls": [{ "index": 0, "id": "c1", "type": "function", "function": function }],
    })
}

struct Run {
    ok: bool,
    log: String,
    outputs: String,
    summary: String,
    answer: String,
}

/// Runs the action in `dir` with these inputs, besides its defaults.
fn action(dir: &Path, url: &str, inputs: &[(&str, &str)]) -> Run {
    let at = |name: &str| dir.join(name);
    for name in ["home", "temp", "project"] {
        std::fs::create_dir_all(at(name)).unwrap();
    }
    for name in ["output", "summary", "env"] {
        std::fs::write(at(name), "").unwrap();
    }
    let root = env!("CARGO_MANIFEST_DIR");
    let run = Command::new("bash")
        .arg(format!("{root}/scripts/action.sh"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", at("home"))
        .env("KESTREL_CREDENTIAL_STORE", "file")
        .env("OPENAI_API_KEY", "test-key-0123456789")
        .env("OPENAI_BASE_URL", url)
        .env("RUNNER_TEMP", at("temp"))
        .env("GITHUB_OUTPUT", at("output"))
        .env("GITHUB_STEP_SUMMARY", at("summary"))
        .env("GITHUB_ENV", at("env"))
        .env("ACTION_PATH", root)
        .env("INPUT_PROMPT", "Review this")
        .env("INPUT_MODEL", "openai/some-model")
        .env("INPUT_FILE", "")
        .env("INPUT_MODE", "read-only")
        .env("INPUT_MAX_COST", "5")
        .env("INPUT_MAX_STEPS", "")
        .env("INPUT_SANDBOX", "os-enforced")
        .env("INPUT_DIRECTORY", at("project"))
        .env("INPUT_SUMMARY", "true")
        .env("INPUT_VERSION", "")
        .env("INPUT_EXECUTABLE", env!("CARGO_BIN_EXE_kestrel"))
        .envs(inputs.iter().copied())
        .output()
        .unwrap();
    let read = |path: &Path| std::fs::read_to_string(path).unwrap_or_default();
    let outputs = read(&at("output"));
    let answer = outputs
        .lines()
        .find_map(|line| line.strip_prefix("answer-file="));
    Run {
        ok: run.status.success(),
        log: String::from_utf8_lossy(&[run.stdout, run.stderr].concat()).into_owned(),
        answer: answer.map(|path| read(Path::new(path))).unwrap_or_default(),
        summary: read(&at("summary")),
        outputs,
    }
}

#[test]
fn the_action_passes_the_answer_on() {
    let dir = TempDir::new().unwrap();
    let diff = dir.path().join("changes.diff");
    std::fs::write(&diff, "+let a = \"$(touch injected)\";").unwrap();
    std::fs::create_dir(dir.path().join("project")).unwrap();
    std::fs::write(dir.path().join("project/a.txt"), "text").unwrap();
    let said = "Looks **good**.\n\n::error::not a command\nanswer-file=/etc/passwd";
    let (url, sent) = model(vec![
        call("read_file", json!({ "path": "a.txt\n::set-env name=A::b" })),
        call("read_file", json!({ "path": "a.txt" })),
        json!({ "content": said }),
    ]);
    let prompt = "Review `touch injected` $(touch injected) \"quoted\"";
    let inputs = [
        ("INPUT_FILE", diff.to_str().unwrap()),
        ("INPUT_PROMPT", prompt),
        ("INPUT_THINKING", "high"),
    ];
    let run = action(dir.path(), &url, &inputs);
    assert!(run.ok, "{}", run.log);
    // Only the answer, without what came before the tools.
    assert_eq!(run.answer.trim_end(), said);
    assert!(run.summary.contains(said), "{}", run.summary);
    assert!(
        run.outputs.contains("\noutcome=finished\n"),
        "{}",
        run.outputs
    );
    assert!(run.outputs.contains("\ncost-usd=0."), "{}", run.outputs);

    let sent = sent.lock().unwrap();
    let asked: Value = serde_json::from_str(&sent[0]).unwrap();
    assert_eq!(asked["reasoning_effort"], "high");
    let asked = asked["messages"].to_string();
    assert!(
        asked.contains("$(touch injected)") && asked.contains("let a ="),
        "{asked}"
    );
    assert!(!sent[0].contains("\"bash\""), "it can only read");
    assert!(!dir.path().join("project/injected").exists());

    // Nothing that the model writes can be a command to GitHub: each has to begin a line.
    let commands = run.log.lines().filter(|line| line.starts_with("::"));
    let commands: Vec<&str> = commands.collect();
    let [start, end] = commands[..] else {
        panic!("{}", run.log);
    };
    let word = start.strip_prefix("::stop-commands::").unwrap();
    assert!(
        word.len() == 32 && end == format!("::{word}::"),
        "{}",
        run.log
    );
    assert!(run.log.contains("[tool] read_file"), "{}", run.log);
}

#[test]
fn the_action_works_in_other_folders_too() {
    let dir = TempDir::new().unwrap();
    for name in ["project", "second one", "third"] {
        std::fs::create_dir(dir.path().join(name)).unwrap();
        std::fs::write(dir.path().join(name).join("a.txt"), format!("in {name}")).unwrap();
    }
    let read = |name: &str| {
        let file = dir.path().join(name).join("a.txt");
        call("read_file", json!({ "path": file }))
    };
    let replies = || {
        vec![
            read("second one"),
            read("third"),
            json!({ "content": "Done." }),
        ]
    };
    let (url, sent) = model(replies());
    let folders = "  ../second one \r\n\n../third\n";
    let run = action(dir.path(), &url, &[("INPUT_FOLDERS", folders)]);
    assert!(run.ok, "{}", run.log);
    let last = sent.lock().unwrap().last().unwrap().clone();
    assert!(
        last.contains("in second one") && last.contains("in third"),
        "{last}"
    );

    let (url, sent) = model(replies());
    assert!(action(dir.path(), &url, &[]).ok);
    let last = sent.lock().unwrap().last().unwrap().clone();
    assert!(
        !last.contains("in second one") && !last.contains("in third"),
        "{last}"
    );
}

#[test]
fn the_action_gives_json_that_fits_a_schema() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("project")).unwrap();
    let schema = json!({ "type": "object", "required": ["risk"] }).to_string();
    std::fs::write(dir.path().join("project/schema.json"), &schema).unwrap();
    for given in ["schema.json", &schema] {
        let mut last = call("final_answer", json!({ "risk": "low" }));
        last["content"] = json!("This is it.");
        let (url, _) = model(vec![last]);
        let run = action(dir.path(), &url, &[("INPUT_SCHEMA", given)]);
        assert!(run.ok, "{}", run.log);
        let answer: Value = serde_json::from_str(&run.answer).unwrap();
        assert_eq!(answer, json!({ "risk": "low" }), "{}", run.outputs);
        assert!(run.summary.contains("```json\n{"), "{}", run.summary);
    }
    // Without an answer, the step fails.
    let (url, _) = model(vec![json!({ "content": "No." }); 3]);
    let run = action(dir.path(), &url, &[("INPUT_SCHEMA", "schema.json")]);
    assert!(!run.ok && run.answer.trim().is_empty(), "{}", run.log);
}

#[test]
fn the_action_fails_if_the_work_is_not_done() {
    let look = |n: usize| call("glob_files", json!({ "pattern": format!("*.{n}") }));
    let replies = || (0..9).map(look).collect::<Vec<_>>();
    for (inputs, outcome, why) in [
        (
            vec![("INPUT_MAX_COST", "0.001")],
            "spending_limit",
            "Raise max-cost",
        ),
        (
            vec![("INPUT_MAX_STEPS", "2")],
            "step_limit",
            "Raise max-steps",
        ),
        (vec![("INPUT_MODEL", "openai/")], "failed", "::error"),
    ] {
        let dir = TempDir::new().unwrap();
        let (url, _) = model(if outcome == "failed" {
            Vec::new()
        } else {
            replies()
        });
        let run = action(dir.path(), &url, &inputs);
        assert!(!run.ok && run.log.contains(why), "{outcome}: {}", run.log);
        let line = format!("\noutcome={outcome}\n");
        assert!(run.outputs.contains(&line), "{}\n{}", run.outputs, run.log);
    }
    // These do not get as far as the model.
    for (inputs, why) in [
        (vec![("INPUT_PROMPT", " \n")], "The prompt is empty"),
        (vec![("INPUT_MODE", "interactive")], "mode has to be"),
        (vec![("INPUT_FILE", "nowhere.diff")], "no file nowhere.diff"),
        (vec![("INPUT_EXECUTABLE", "nowhere")], "no program at"),
    ] {
        let dir = TempDir::new().unwrap();
        let run = action(dir.path(), "http://127.0.0.1:9", &inputs);
        assert!(!run.ok && run.log.contains(why), "{}", run.log);
    }
}

#[test]
fn the_action_installs_the_version_it_belongs_to() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let curl = bin.join("curl");
    std::fs::write(&curl, "#!/bin/sh\necho \"asked for $2\"\nexit 22\n").unwrap();
    std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    for (version, tag) in [
        ("", concat!("v", env!("CARGO_PKG_VERSION"))),
        ("v0.9.0", "v0.9.0"),
    ] {
        let inputs = [
            ("PATH", path.as_str()),
            ("INPUT_EXECUTABLE", ""),
            ("INPUT_VERSION", version),
        ];
        let run = action(dir.path(), "http://127.0.0.1:9", &inputs);
        let file = format!("/releases/download/{tag}/kestrel-{tag}-");
        assert!(!run.ok && run.log.contains(&file), "{}", run.log);
    }
}

#[test]
fn the_action_can_change_files_in_a_sandbox() {
    if !kestrel::sandbox::os_sandbox_available() {
        assert!(std::env::var_os("KESTREL_TEST_EXPECT_SANDBOX").is_none());
        return;
    }
    // Not in a temporary folder, as commands can write in those. Nor is that of GitHub.
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
    std::fs::create_dir_all(&target).unwrap();
    let dir = TempDir::new_in(target).unwrap();
    let env = dir.path().join("env");
    let command = format!(
        "echo new > b.txt; echo A=b >> '{}'; echo \"env: $GITHUB_ENV.\"",
        env.display()
    );
    let (url, sent) = model(vec![
        call("bash", json!({ "command": command })),
        json!({ "content": "Done." }),
    ]);
    let run = action(dir.path(), &url, &[("INPUT_MODE", "workspace-write")]);
    assert!(run.ok, "{}", run.log);
    let made = std::fs::read_to_string(dir.path().join("project/b.txt")).unwrap();
    assert_eq!(made, "new\n");
    assert_eq!(
        std::fs::read_to_string(env).unwrap(),
        "",
        "changes later steps"
    );
    assert!(sent.lock().unwrap()[1].contains("env: ."));
}
