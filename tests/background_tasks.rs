use kestrel::checkpoint::CheckpointManager;
use kestrel::codemode::tool::CodeExecuteTool;
use kestrel::intel::lsp::LspManager;
use kestrel::memory::MemoryStore;
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::sandbox::SandboxMode;
use kestrel::tasks::{BackgroundTaskManager, BackgroundTaskState};
use kestrel::tools::{Tool, ToolContext, ToolRegistry};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

#[test]
fn background_task_lifecycle_logs_tail_and_stop() {
    let tmp = TempDir::new().unwrap();
    let mut policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    policy.sandbox_mode = SandboxMode::EnvScrub;
    let (_, catalog) = ToolRegistry::with_catalog(false, false, Vec::new());
    let tasks = Arc::new(BackgroundTaskManager::new(tmp.path().to_path_buf()));
    let ctx = ToolContext {
        policy,
        checkpoints: Arc::new(CheckpointManager::new()),
        plan: Arc::new(Mutex::new(Vec::new())),
        subagent_runner: None,
        catalog: Some(catalog),
        vm_state: Arc::new(Mutex::new(BTreeMap::new())),
        memory: Arc::new(MemoryStore::with_paths(
            tmp.path().join(".harness/memory.json"),
            None,
        )),
        lsp: Arc::new(LspManager::new(tmp.path().to_path_buf(), Vec::new())),
        tasks: tasks.clone(),
        browser: Default::default(),
        model: None,
        skills: Arc::new(kestrel::skills::SkillManager::empty()),
        depth: 0,
        max_depth: 1,
        line_numbers: Default::default(),
        folders: Default::default(),
        gate: Default::default(),
    };

    let start_out = CodeExecuteTool.execute(
        json!({
            "code": r#"
return tools.task_start({
  label: "dev-watcher",
  command: "echo 'bg-ready-line-1'; echo 'bg-err-line' >&2; sleep 10"
});
"#
        }),
        &ctx,
    );
    assert!(!start_out.is_error, "task_start err: {}", start_out.content);

    // Extract task ID from manager list
    let list = tasks.list();
    assert_eq!(list.len(), 1);
    let id = list[0].id.clone();
    assert_eq!(list[0].state, BackgroundTaskState::Running);
    assert_eq!(tasks.running_count(), 1);

    // Wait briefly for stdout/stderr reader threads to capture lines
    let mut captured = String::new();
    for _ in 0..25 {
        let (_, text) = tasks.output(&id, 50).unwrap();
        if text.contains("bg-ready-line-1") && text.contains("bg-err-line") {
            captured = text;
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(captured.contains("bg-ready-line-1"), "got: {captured}");
    assert!(captured.contains("[stderr] bg-err-line"), "got: {captured}");

    let log_disk = std::fs::read_to_string(&list[0].log_path).unwrap();
    assert!(log_disk.contains("bg-ready-line-1"));

    // Read output + stop via Code Mode tools
    let stop_out = CodeExecuteTool.execute(
        json!({
            "code": format!(r#"
const out = tools.task_output({{ id: "{id}", tail_lines: 10 }});
const stopped = tools.task_stop({{ id: "{id}" }});
const st = tools.task_status({{ id: "{id}" }});
return {{ out: out.content, stopped: stopped.content, st: st.content }};
"#)
        }),
        &ctx,
    );
    assert!(!stop_out.is_error, "task_stop err: {}", stop_out.content);
    let final_st = tasks.status(&id).unwrap();
    assert_eq!(final_st.state, BackgroundTaskState::Stopped);
    assert_eq!(tasks.running_count(), 0);
}

#[test]
fn background_task_manager_cleans_up_children_on_drop_and_respects_readonly() {
    let tmp = TempDir::new().unwrap();
    let mut policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    policy.sandbox_mode = SandboxMode::EnvScrub;

    let pid: u32;
    {
        let mgr = BackgroundTaskManager::new(tmp.path().to_path_buf());
        let summary = mgr
            .start(&policy, "sleep 30", Some("orphan-check"), None)
            .unwrap();
        pid = summary.pid;
        assert_eq!(summary.state, BackgroundTaskState::Running);
    } // Drop fires stop_all() here!

    #[cfg(unix)]
    {
        // Give OS a brief moment to reap the terminated process group
        let mut alive = true;
        for _ in 0..10 {
            let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
            if rc != 0 {
                alive = false;
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(!alive, "background process {pid} leaked after manager drop");
    }

    // Verify ReadOnly catalog excludes task_start and task_stop
    let (_, ro_cat) = ToolRegistry::with_catalog(true, false, Vec::new());
    assert!(ro_cat.get("task_list").is_some());
    assert!(ro_cat.get("task_status").is_some());
    assert!(ro_cat.get("task_output").is_some());
    assert!(ro_cat.get("task_start").is_none());
    assert!(ro_cat.get("task_stop").is_none());
    let _ = Value::Null;
}
