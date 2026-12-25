//! How subagents start, what they may do, and what the user sees of them.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink};
use kestrel::llm::capabilities::{ModelCapabilities, ModelSpec};
use kestrel::llm::normalize::PreparedRequest;
use kestrel::llm::types::{
    CompletionResponse, ContentPart, Message, Role, StopReason, StreamEvent, TokenUsage, ToolCall,
};
use kestrel::llm::{transport::LlmError, LlmClient, LlmProvider};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::tools::subagent_tool::SubagentPreset;
use kestrel::worktree::WorktreeManager;
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;

/// Makes the calls its prompt lists, as `[[tool, arguments], ...]`, and then repeats the last
/// result. Any other prompt fails.
struct Puppet;

impl LlmProvider for Puppet {
    fn complete(
        &self,
        prep: &PreparedRequest,
        _caps: &ModelCapabilities,
        _on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let messages = &prep.request.messages;
        let user = messages.iter().find(|m| m.role == Role::User).unwrap();
        let Some(ContentPart::Text { text, .. }) = user.parts.first() else {
            panic!("no prompt");
        };
        let calls: Vec<(String, Value)> = serde_json::from_str(text)
            .map_err(|_| LlmError::AuthMissing("no API key for puppets".into()))?;
        let done = messages
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .count();
        let mut message = Message::assistant_text("");
        if let Some((name, arguments)) = calls.get(done) {
            message.parts = vec![ContentPart::ToolCall(ToolCall {
                id: format!("call_{done}"),
                name: name.clone(),
                arguments: arguments.clone(),
                thought_signature: None,
            })];
        } else {
            let last = messages.last().unwrap().parts.iter().find_map(|p| match p {
                ContentPart::ToolResult(res) => Some(res.content.clone()),
                _ => None,
            });
            message = Message::assistant_text(last.unwrap_or_else(|| "nothing to do".into()));
        }
        Ok(CompletionResponse {
            stop_reason: if message.has_tool_calls() {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            },
            message,
            model: "puppet".into(),
            raw_provider: "puppet".into(),
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 10,
                ..Default::default()
            },
        })
    }
}

fn harness_with(dir: &Path, mode: PermissionMode) -> AgentHarness {
    let spec = ModelSpec::parse("anthropic/claude-opus-5-6");
    let caps = ModelCapabilities::infer(&spec);
    let client = LlmClient::with_custom_provider(spec, caps, Arc::new(Puppet));
    let config = AgentConfig {
        stream: false,
        verify: false,
        ..Default::default()
    };
    let policy = WorkspacePolicy::new(dir.into(), mode).unwrap();
    AgentHarness::new(Arc::new(client), policy, config)
}

fn harness(dir: &Path) -> AgentHarness {
    harness_with(dir, PermissionMode::WorkspaceWrite)
}

/// The prompt that makes the model do these calls.
fn doing(calls: Value) -> String {
    calls.to_string()
}

fn write(path: &str, content: &str) -> Value {
    json!(["write_file", { "path": path, "content": content }])
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@local"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "git {args:?}: {err}");
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// A repository with one commit of `a.txt`, ten numbered lines.
fn repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    git(dir.path(), &["init", "-q"]);
    // Git for Windows turns this on by default, which would change the line endings below.
    git(dir.path(), &["config", "core.autocrlf", "false"]);
    std::fs::write(dir.path().join("a.txt"), lines(&[])).unwrap();
    std::fs::write(dir.path().join("gone.txt"), "old\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "start"]);
    dir
}

/// `1` to `10` on a line each, with some lines replaced.
fn lines(changes: &[(usize, &str)]) -> String {
    (1..=10)
        .map(|n| match changes.iter().find(|(at, _)| *at == n) {
            Some((_, text)) => format!("{text}\n"),
            None => format!("{n}\n"),
        })
        .collect()
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap()
}

#[test]
fn a_mistyped_mode_or_isolation_never_gives_more_access() {
    let dir = repo();
    let mut h = harness(dir.path());
    h.set_subagent_presets(vec![SubagentPreset {
        name: "looker".into(),
        mode: "exploer".into(),
        ..Default::default()
    }]);
    let prompt = doing(json!([write("made.txt", "x")]));
    for extra in [
        json!({ "mode": "exploer" }),
        json!({ "mode": "worker", "isolation": "worktre" }),
        json!({ "preset": "looker" }),
    ] {
        let mut args = extra.clone();
        args["prompt"] = json!(prompt);
        let out = h.execute_tool("subagent", args.clone());
        assert!(out.is_error, "{extra} ran: {}", out.content);
        assert!(out.content.contains("use "), "{}", out.content);
        let out = h.execute_tool("subagents_parallel", json!({ "tasks": [args] }));
        assert!(out.content.contains("\"ok\": false"), "{}", out.content);
        assert!(!dir.path().join("made.txt").exists(), "{extra} wrote");
    }

    // Capital letters are no mistake, and nothing given means read-only.
    for mode in [json!("Worker"), json!("Explore"), json!(null), json!("")] {
        let made = dir.path().join("made.txt");
        let _ = std::fs::remove_file(&made);
        let args = json!({ "prompt": prompt, "mode": mode });
        assert!(!h.execute_tool("subagent", args).is_error);
        assert_eq!(made.exists(), mode == "Worker", "{mode}");
    }
}

#[test]
fn an_unknown_preset_is_an_error_that_names_the_known_ones() {
    let dir = TempDir::new().unwrap();
    let mut h = harness(dir.path());
    let args = json!({ "prompt": "[]", "preset": "auditer" });
    let out = h.execute_tool("subagent", args.clone());
    assert!(out.is_error && out.content.contains("auditer"));

    h.set_subagent_presets(vec![SubagentPreset {
        name: "auditor".into(),
        mode: "explore".into(),
        ..Default::default()
    }]);
    let out = h.execute_tool("subagent", args);
    assert!(out.is_error, "{}", out.content);
    assert!(out.content.contains("auditor"), "{}", out.content);
}

#[test]
fn lists_and_objects_sent_as_text_are_understood() {
    let dir = repo();
    let h = harness(dir.path());
    let tasks = json!([{
        "prompt": doing(json!([write("Made.txt", "Kept Case")])),
        "mode": "worker",
        "isolation": "worktree",
        "auto_merge": "True",
        "max_steps": "3",
    }]);
    let args = json!({ "tasks": tasks.to_string() });
    let out = h.execute_tool("subagents_parallel", args);
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(read(dir.path(), "Made.txt"), "Kept Case");

    let out = h.execute_tool("subagents_parallel", json!({ "tasks": "all of them" }));
    assert!(out.is_error && out.content.contains("must be an array"));
}

#[test]
fn a_failed_subagent_says_why_and_leaves_nothing_behind() {
    let dir = repo();
    let h = harness(dir.path());
    let task = json!({ "prompt": "fail", "mode": "worker", "isolation": "worktree" });
    let out = h.execute_tool("subagent", task.clone());
    assert!(out.is_error);
    assert!(out.content.contains("no API key"), "{}", out.content);
    let out = h.execute_tool("subagents_parallel", json!({ "tasks": [task] }));
    assert!(out.content.contains("no API key"), "{}", out.content);
    assert!(WorktreeManager::list(dir.path()).unwrap().is_empty());
}

#[test]
fn workers_build_on_uncommitted_work_and_keep_it_uncommitted() {
    let dir = repo();
    let root = dir.path();
    std::fs::write(root.join("a.txt"), lines(&[(1, "mine")])).unwrap();
    std::fs::write(root.join("new.txt"), "mine too\n").unwrap();
    std::fs::write(root.join("bytes.bin"), b"\x00\xff\r\n\x01").unwrap();
    std::fs::write(root.join("staged.txt"), "staged\n").unwrap();
    git(root, &["add", "staged.txt"]);
    std::fs::remove_file(root.join("gone.txt")).unwrap();
    let before = git(root, &["status", "--porcelain"]);

    let edit = |old: &str, new: &str| json!(["edit_file", { "path": "a.txt", "old_string": old, "new_string": new }]);
    let h = harness(root);
    let mut tasks = vec![
        json!([edit("5\n", "first worker\n"), write("one.txt", "1\n")]),
        json!([
            edit("10\n", "second worker\n"),
            write("new.txt", "mine too\nand theirs\n")
        ]),
    ];
    if cfg!(unix) {
        let copy = "cp bytes.bin copy.bin && test ! -e gone.txt && test -e staged.txt";
        tasks[0]
            .as_array_mut()
            .unwrap()
            .push(json!(["bash", { "command": copy }]));
    }
    let tasks: Vec<Value> = tasks
        .into_iter()
        .map(|calls| json!({ "prompt": doing(calls), "mode": "worker", "isolation": "worktree", "auto_merge": true }))
        .collect();
    let out = h.execute_tool("subagents_parallel", json!({ "tasks": tasks }));
    assert!(!out.content.contains("exit_code: 1"), "{}", out.content);

    let all = lines(&[(1, "mine"), (5, "first worker"), (10, "second worker")]);
    assert_eq!(read(root, "a.txt"), all, "{}", out.content);
    assert_eq!(read(root, "new.txt"), "mine too\nand theirs\n");
    assert_eq!(read(root, "one.txt"), "1\n");
    assert!(!root.join("gone.txt").exists());
    if cfg!(unix) {
        assert_eq!(
            std::fs::read(root.join("copy.bin")).unwrap(),
            b"\x00\xff\r\n\x01"
        );
    }
    // The user's work is where they left it: not committed, and staged only if they staged it.
    assert_eq!(git(root, &["rev-list", "--count", "HEAD"]).trim(), "1");
    let after = git(root, &["status", "--porcelain"]);
    for line in before.lines() {
        assert!(after.contains(line), "{line:?} is not in\n{after}");
    }
    assert!(WorktreeManager::list(root).unwrap().is_empty());
    assert!(!git(root, &["branch", "--list"]).contains("kestrel/"));

    // Git cannot bring uncommitted work back, so `/undo` has to.
    h.checkpoints.undo_last_turn().unwrap();
    assert_eq!(read(root, "a.txt"), lines(&[(1, "mine")]));
    assert_eq!(read(root, "new.txt"), "mine too\n");
    assert!(!root.join("one.txt").exists());
}

#[test]
fn a_worker_that_conflicts_with_uncommitted_work_changes_nothing() {
    let dir = repo();
    let root = dir.path();
    std::fs::write(root.join("a.txt"), lines(&[(1, "mine")])).unwrap();
    let h = harness(root);
    let task = |text: &str| {
        let calls =
            json!([["edit_file", { "path": "a.txt", "old_string": "5\n", "new_string": text }]]);
        json!({ "prompt": doing(calls), "mode": "worker", "isolation": "worktree" })
    };
    let tasks = json!({ "tasks": [task("one\n"), task("two\n")] });
    let out = h.execute_tool("subagents_parallel", tasks);
    let left = WorktreeManager::list(root).unwrap();
    assert_eq!(left.len(), 2, "{}", out.content);

    // What is shown for review is the worker's change, not the user's own.
    let diff = WorktreeManager::diff(root, &left[0].id).unwrap();
    assert!(diff.contains("-5") && !diff.contains("+mine"), "{diff}");

    let first = h.execute_tool("worktree_merge", json!({ "id": left[0].id }));
    assert!(!first.is_error, "{}", first.content);
    let merged = read(root, "a.txt");
    let second = h.execute_tool("worktree_merge", json!({ "id": left[1].id }));
    assert!(second.is_error && second.content.contains("a.txt"));
    assert_eq!(read(root, "a.txt"), merged);
    assert!(merged.starts_with("mine\n"));

    // Its work is kept, without conflict markers, for the model to look at.
    let kept = WorktreeManager::list(root).unwrap();
    assert_eq!(kept.len(), 1);
    assert!(!read(&kept[0].path, "a.txt").contains("<<<<"));
}

#[test]
fn a_worker_in_a_subfolder_gets_its_uncommitted_files() {
    let dir = repo();
    let sub = dir.path().join("pkg");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("b.txt"), "new\n").unwrap();
    let calls = json!([
        ["read_file", { "path": "b.txt" }],
        ["edit_file", { "path": "b.txt", "old_string": "new", "new_string": "newer" }]
    ]);
    let args = json!({ "prompt": doing(calls), "mode": "worker", "isolation": "worktree", "auto_merge": true });
    let out = harness(&sub).execute_tool("subagent", args);
    assert_eq!(read(&sub, "b.txt"), "newer\n", "{}", out.content);
}

#[test]
fn subagent_steps_are_shown_and_their_tokens_counted() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x\n").unwrap();
    let mut h = harness(dir.path());
    let look = doing(json!([["read_file", { "path": "a.txt" }]]));
    // A subagent of a subagent counts too.
    let nested = doing(json!([["subagent", { "prompt": look, "role": "Inner" }]]));
    let tasks = json!([
        { "prompt": look, "role": "Reader" },
        { "prompt": nested, "role": "Outer", "mode": "worker" },
    ]);
    let sink = CollectingEventSink::default();
    let prompt = doing(json!([["subagents_parallel", { "tasks": tasks }]]));
    h.run_prompt(&prompt, Vec::new(), &sink).unwrap();

    let events: Vec<Value> = sink
        .events
        .lock()
        .unwrap()
        .iter()
        .map(|e| serde_json::to_value(e).unwrap())
        .collect();
    for role in ["Reader", "Outer", "Inner"] {
        let of_role: Vec<&Value> = events
            .iter()
            .filter(|e| e["type"] == "subagent" && e["role"] == role)
            .collect();
        let kinds: Vec<&str> = of_role
            .iter()
            .map(|e| e["event"]["type"].as_str().unwrap())
            .collect();
        for kind in [
            "step_started",
            "tool_call_requested",
            "tool_call_completed",
            "turn_finished",
        ] {
            assert!(kinds.contains(&kind), "{role}: {kinds:?}");
        }
        assert!(of_role.iter().all(|e| e["id"] == of_role[0]["id"]));
    }
    // They are shown while the call runs, not after it.
    let position = |kind: &str| events.iter().position(|e| e["type"] == kind).unwrap();
    assert!(position("tool_call_requested") < position("subagent"));
    let last = events
        .iter()
        .rposition(|e| e["type"] == "subagent")
        .unwrap();
    assert!(last < position("tool_call_completed"));

    // Two requests each for the main agent and three subagents.
    assert_eq!(h.session.total_usage.input_tokens, 800);
    assert_eq!(h.session.total_usage.output_tokens, 80);
    assert_eq!(events.last().unwrap()["usage"]["input_tokens"], 800);
    assert!(h.session.total_cost_usd > 0.0);
}

/// Each command waits for the other, so both finish only if they run at the same time.
#[cfg(unix)]
#[test]
fn scripts_run_shell_commands_in_parallel() {
    let dir = TempDir::new().unwrap();
    let script = "const meet = (me, other) => ({tool: 'bash', args: {timeout_secs: 20, command:
            `touch ${me}; for i in $(seq 100); do [ -e ${other} ] && exit 0; sleep 0.1; done; exit 1`}});
        const met = parallel([meet('a', 'b'), meet('b', 'a')]);
        // Many commands do not all start at once, but all of them run.
        const many = parallel(Array.from({length: 20}, (_, n) => ({tool: 'bash', args: {command: 'echo n' + n}})));
        return [met.every(r => r.ok), many.map(r => r.content.split('n').pop().trim()).join()];";
    let out = harness(dir.path()).execute_code(json!({ "code": script }));
    let numbers: Vec<String> = (0..20).map(|n| n.to_string()).collect();
    assert!(out.content.contains("true"), "{}", out.content);
    assert!(out.content.contains(&numbers.join(",")), "{}", out.content);
}

/// Only one question can be asked at a time.
#[cfg(unix)]
#[test]
fn commands_that_need_approval_are_asked_about_one_by_one() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    #[derive(Default)]
    struct Asker {
        busy: AtomicBool,
        overlaps: AtomicUsize,
        asked: AtomicUsize,
    }
    impl kestrel::policy::ApprovalHandler for Asker {
        fn confirm(&self, _: &str) -> bool {
            self.asked.fetch_add(1, SeqCst);
            if self.busy.swap(true, SeqCst) {
                self.overlaps.fetch_add(1, SeqCst);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            self.busy.store(false, SeqCst);
            true
        }
    }
    let dir = TempDir::new().unwrap();
    let asker = Arc::new(Asker::default());
    let mut h = harness_with(dir.path(), PermissionMode::Interactive);
    h.policy.approval = asker.clone();
    let script = "return parallel([1, 2, 3].map(n => ({tool: 'bash', args: {command: 'echo ' + n}}))).every(r => r.ok);";
    let out = h.execute_code(json!({ "code": script }));
    assert!(out.content.contains("true"), "{}", out.content);
    assert_eq!(asker.asked.load(SeqCst), 3);
    assert_eq!(asker.overlaps.load(SeqCst), 0);
}

#[cfg(unix)]
#[test]
fn a_subagent_cannot_be_given_a_command_as_its_model() {
    let dir = TempDir::new().unwrap();
    let mut h = harness(dir.path());
    let ran = dir.path().join("ran");
    let command = format!("cmd://touch '{}'; echo done", ran.display());
    let task = json!({ "prompt": "x", "model": command });
    let padded = json!({ "prompt": "x", "model": format!("  {command}") });
    for mode in ["explore", "worker"] {
        for task in [&task, &padded] {
            let mut task = task.clone();
            task["mode"] = json!(mode);
            let one = h.execute_tool("subagent", task.clone());
            let many = h.execute_tool("subagents_parallel", json!({ "tasks": [task, task] }));
            assert!(one.is_error, "{}", one.content);
            for out in [one, many] {
                assert!(
                    out.content.contains("command as its model"),
                    "{}",
                    out.content
                );
            }
        }
    }
    let script = format!("return tools.subagent({});", task);
    h.execute_code(json!({ "code": script }));
    assert!(!ran.exists());

    // The user may set one up.
    let mut config = kestrel::config::HarnessConfig::default();
    let profile = toml::from_str(&format!("model = {:?}", command)).unwrap();
    config.profiles.insert("local".into(), profile);
    h.harness_config = Some(Arc::new(config));
    h.execute_tool(
        "subagent",
        json!({ "prompt": "x", "model": "local", "mode": "worker" }),
    );
    assert!(ran.exists());
    std::fs::remove_file(&ran).unwrap();
    h.set_subagent_presets(vec![SubagentPreset {
        name: "own".into(),
        mode: "worker".into(),
        model: Some(command),
        ..Default::default()
    }]);
    h.execute_tool("subagent", json!({ "prompt": "x", "preset": "own" }));
    assert!(ran.exists());
}

#[test]
fn undo_takes_back_a_whole_turn_with_subagents() {
    let dir = repo();
    let root = dir.path();
    let mut h = harness(root);
    let task = |path: &str, isolation: Option<&str>| {
        json!({ "prompt": doing(json!([write(path, "x\n")])), "mode": "worker",
                "isolation": isolation, "auto_merge": isolation.is_some() })
    };
    let prompt = doing(json!([
        write("own.txt", "before\n"),
        ["subagent", task("first.txt", None)],
        ["subagents_parallel", { "tasks": [task("second.txt", None), task("third.txt", None)] }],
        write("late.txt", "after\n"),
        ["subagent", task("own2.txt", Some("worktree"))],
    ]));
    let before = git(root, &["status", "--porcelain"]);
    h.run_prompt(&prompt, Vec::new(), &CollectingEventSink::default())
        .unwrap();
    let names = [
        "own.txt",
        "first.txt",
        "second.txt",
        "third.txt",
        "late.txt",
        "own2.txt",
    ];
    for name in names {
        assert!(root.join(name).exists(), "{name}");
    }
    assert_eq!(h.checkpoints.undo_last_turn().unwrap().len(), names.len());
    assert_eq!(git(root, &["status", "--porcelain"]), before);
}
