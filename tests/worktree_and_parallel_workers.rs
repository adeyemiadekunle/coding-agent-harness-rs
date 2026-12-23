use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink};
use kestrel::codemode::ExecutionMode;
use kestrel::llm::transport::{HttpTransport, LlmError};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::tools::ToolRegistry;
use kestrel::worktree::WorktreeManager;
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

fn init_temp_git_repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init"]);
    // Git for Windows turns this on by default, which would change the line endings below.
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(tmp.path().join("shared.txt"), "line1\nline2\n").unwrap();
    run(&["add", "."]);
    run(&[
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@local",
        "commit",
        "-m",
        "initial commit",
    ]);
    tmp
}

fn git_status_clean(dir: &Path) -> bool {
    let out = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().is_empty()
}

#[test]
fn worktree_lifecycle_create_diff_merge_and_remove() {
    let repo = init_temp_git_repo();
    assert!(WorktreeManager::is_git_repo(repo.path()));

    let wt = WorktreeManager::create(repo.path(), Some("feature-alpha"), None).unwrap();
    assert!(wt.id.contains("feature-alpha"));
    assert!(wt.branch.starts_with("kestrel/"));
    assert!(wt.path.is_dir());
    assert!(
        git_status_clean(repo.path()),
        "parent repo git status must stay clean (.kestrel excluded locally)"
    );

    let listed = WorktreeManager::list(repo.path()).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, wt.id);

    // Edit a file inside the isolated worktree without touching parent workspace
    std::fs::write(wt.path.join("alpha.rs"), "pub fn alpha() -> i32 { 42 }\n").unwrap();
    assert!(!repo.path().join("alpha.rs").exists());

    let diff = WorktreeManager::diff(repo.path(), &wt.id).unwrap();
    assert!(diff.contains("alpha.rs"));

    // Clean merge with auto-cleanup
    let outcome = WorktreeManager::merge_into_workspace(repo.path(), &wt.id, true).unwrap();
    assert!(outcome.merged, "expected clean merge: {}", outcome.summary);
    assert!(outcome.had_changes);
    assert!(outcome.cleaned_up);
    assert!(repo.path().join("alpha.rs").is_file());
    assert!(WorktreeManager::list(repo.path()).unwrap().is_empty());

    // Verify manual remove works too
    let wt2 = WorktreeManager::create(repo.path(), Some("discard-me"), None).unwrap();
    assert_eq!(WorktreeManager::list(repo.path()).unwrap().len(), 1);
    WorktreeManager::remove(repo.path(), &wt2.id, true).unwrap();
    assert!(WorktreeManager::list(repo.path()).unwrap().is_empty());
}

#[test]
fn worktree_merge_conflict_aborts_cleanly_and_preserves_branch() {
    let repo = init_temp_git_repo();
    let wt1 = WorktreeManager::create(repo.path(), Some("worker-1"), None).unwrap();
    let wt2 = WorktreeManager::create(repo.path(), Some("worker-2"), None).unwrap();

    // Both worktrees modify the same line of shared.txt differently
    std::fs::write(wt1.path.join("shared.txt"), "worker1-edit\nline2\n").unwrap();
    std::fs::write(wt2.path.join("shared.txt"), "worker2-edit\nline2\n").unwrap();

    // First merge succeeds cleanly
    let o1 = WorktreeManager::merge_into_workspace(repo.path(), &wt1.id, true).unwrap();
    assert!(o1.merged);
    assert_eq!(
        std::fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
        "worker1-edit\nline2\n"
    );

    // Second merge conflicts -> must abort cleanly, keep parent intact, and preserve wt2
    let o2 = WorktreeManager::merge_into_workspace(repo.path(), &wt2.id, true).unwrap();
    assert!(!o2.merged, "expected conflict to block merge");
    assert!(!o2.cleaned_up, "conflicted worktree must be preserved");
    assert!(o2.conflicts.iter().any(|f| f == "shared.txt"));
    assert!(
        git_status_clean(repo.path()),
        "parent repo must not be left in half-merged state"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
        "worker1-edit\nline2\n"
    );
    assert_eq!(WorktreeManager::list(repo.path()).unwrap().len(), 1);

    // Cleanup preserved worktree
    WorktreeManager::remove(repo.path(), &wt2.id, true).unwrap();
}

#[test]
fn parallel_worktree_workers_edit_concurrently_and_auto_merge() {
    let repo = init_temp_git_repo();

    struct ParallelWorkerTransport {
        parent_step: Mutex<usize>,
    }

    impl HttpTransport for ParallelWorkerTransport {
        fn send_stream(
            &self,
            _method: &str,
            _url: &str,
            _headers: &[(&str, &str)],
            body: Option<&[u8]>,
            _timeout_secs: u64,
            on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
        ) -> Result<(u16, Vec<(String, String)>), LlmError> {
            let body_str = body
                .map(|b| String::from_utf8_lossy(b).to_string())
                .unwrap_or_default();
            let payload: Value = serde_json::from_str(&body_str).unwrap_or(Value::Null);
            let msgs = payload["messages"].as_array().cloned().unwrap_or_default();
            let sys = msgs
                .first()
                .and_then(|m| m["content"].as_str())
                .unwrap_or("");
            let last_role = msgs.last().and_then(|m| m["role"].as_str()).unwrap_or("");

            // Child worktree worker turns
            if sys.contains("Dynamic Subagent Role:") {
                let (file, content) = if sys.contains("Alpha Worker") {
                    ("alpha.txt", "created by alpha worker\n")
                } else {
                    ("beta.txt", "created by beta worker\n")
                };
                let resp = if last_role == "tool" {
                    json!({
                        "id": "chatcmpl-child-done",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": format!("Wrote {file} in isolated worktree.") },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 10, "completion_tokens": 6, "total_tokens": 16 }
                    })
                } else {
                    json!({
                        "id": "chatcmpl-child-write",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": null,
                                "tool_calls": [{
                                    "id": format!("call_{file}"),
                                    "type": "function",
                                    "function": {
                                        "name": "code_execute",
                                        "arguments": json!({
                                            "code": format!("return tools.write_file({{ path: \"{file}\", content: \"{content}\" }});")
                                        }).to_string()
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": { "prompt_tokens": 15, "completion_tokens": 12, "total_tokens": 27 }
                    })
                };
                on_chunk(resp.to_string().as_bytes())?;
                return Ok((200, vec![]));
            }

            // Parent orchestrator turns
            let mut st = self.parent_step.lock().unwrap();
            *st += 1;
            let resp = if *st == 1 {
                json!({
                    "id": "chatcmpl-parent-1",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_parallel_wt",
                                "type": "function",
                                "function": {
                                    "name": "code_execute",
                                    "arguments": json!({
                                        "code": r#"
return tools.subagents_parallel({
  tasks: [
    { role: "Alpha Worker", mode: "worker", isolation: "worktree", auto_merge: true, prompt: "Create alpha.txt" },
    { role: "Beta Worker", mode: "worker", isolation: "worktree", auto_merge: true, prompt: "Create beta.txt" }
  ]
});
"#
                                    }).to_string()
                                }
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }],
                    "usage": { "prompt_tokens": 20, "completion_tokens": 20, "total_tokens": 40 }
                })
            } else {
                let tool_out = msgs
                    .last()
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("");
                json!({
                    "id": "chatcmpl-parent-2",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": format!("MERGED: {tool_out}") },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 20, "completion_tokens": 10, "total_tokens": 30 }
                })
            };
            on_chunk(resp.to_string().as_bytes())?;
            Ok((200, vec![]))
        }
    }

    let transport = Arc::new(ParallelWorkerTransport {
        parent_step: Mutex::new(0),
    });
    let client = Arc::new(LlmClient::from_spec(
        "compatible/test-wt-orchestrator",
        ClientOptions {
            base_url: Some("http://mock.local/v1".into()),
            api_key: Some("test-key".into()),
            transport: Some(transport),
            ..Default::default()
        },
    ));
    let policy =
        WorkspacePolicy::new(repo.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let mut parent = AgentHarness::new(
        client,
        policy,
        AgentConfig {
            stream: false,
            execution_mode: ExecutionMode::Code,
            ..Default::default()
        },
    );
    let sink = CollectingEventSink::default();
    let reply = parent
        .run_prompt("Run two parallel worktree workers", Vec::new(), &sink)
        .unwrap();

    assert!(
        reply.contains("Wrote alpha.txt"),
        "missing alpha report: {reply}"
    );
    assert!(
        reply.contains("Wrote beta.txt"),
        "missing beta report: {reply}"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("alpha.txt")).unwrap(),
        "created by alpha worker\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("beta.txt")).unwrap(),
        "created by beta worker\n"
    );
    assert!(
        WorktreeManager::list(repo.path()).unwrap().is_empty(),
        "ephemeral worktrees should be cleaned up after clean auto_merge"
    );
}

#[test]
fn worktree_mutating_tools_excluded_in_readonly_mode() {
    let (_, ro_cat) = ToolRegistry::for_mode(ExecutionMode::Code, true, false, Vec::new());
    assert!(ro_cat.get("worktree_list").is_some());
    assert!(ro_cat.get("worktree_diff").is_some());
    assert!(ro_cat.get("worktree_create").is_none());
    assert!(ro_cat.get("worktree_merge").is_none());
    assert!(ro_cat.get("worktree_remove").is_none());
}

#[test]
fn legacy_harness_worktree_stays_discoverable_after_kestrel_dir_created() {
    let repo = init_temp_git_repo();
    // Simulate a legacy workspace that created a worktree under `.harness/worktrees` first.
    std::fs::create_dir_all(repo.path().join(".harness")).unwrap();
    let legacy_wt = WorktreeManager::create(repo.path(), Some("legacy-wt"), None).unwrap();
    assert!(
        legacy_wt
            .path
            .to_string_lossy()
            .contains(".harness/worktrees")
            || legacy_wt
                .path
                .to_string_lossy()
                .contains(".harness\\worktrees")
    );

    // Now the workspace transitions to `.kestrel` and creates a new worktree there too.
    std::fs::create_dir_all(repo.path().join(".kestrel")).unwrap();
    let kestrel_wt = WorktreeManager::create(repo.path(), Some("new-wt"), None).unwrap();
    assert!(
        kestrel_wt
            .path
            .to_string_lossy()
            .contains(".kestrel/worktrees")
            || kestrel_wt
                .path
                .to_string_lossy()
                .contains(".kestrel\\worktrees")
    );

    // Both worktrees must remain discoverable and actionable via list, diff, merge, and remove.
    let listed = WorktreeManager::list(repo.path()).unwrap();
    assert_eq!(
        listed.len(),
        2,
        "expected both legacy and kestrel worktrees"
    );
    assert!(listed.iter().any(|w| w.id == legacy_wt.id));
    assert!(listed.iter().any(|w| w.id == kestrel_wt.id));

    std::fs::write(legacy_wt.path.join("legacy.txt"), "from legacy\n").unwrap();
    let diff = WorktreeManager::diff(repo.path(), &legacy_wt.id).unwrap();
    assert!(diff.contains("legacy.txt"));

    let outcome = WorktreeManager::merge_into_workspace(repo.path(), &legacy_wt.id, true).unwrap();
    assert!(
        outcome.merged,
        "legacy worktree merge failed: {}",
        outcome.summary
    );
    assert!(repo.path().join("legacy.txt").is_file());

    WorktreeManager::remove(repo.path(), &kestrel_wt.id, true).unwrap();
    assert!(WorktreeManager::list(repo.path()).unwrap().is_empty());
}
