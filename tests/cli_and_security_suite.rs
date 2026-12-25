use kestrel::checkpoint::CheckpointManager;
use kestrel::codemode::tool::CodeExecuteTool;
use kestrel::intel::lsp::LspManager;
use kestrel::llm::types::{Message, TokenUsage};
use kestrel::memory::{MemoryScope, MemoryStore};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::session::{PlanStep, Session};
use kestrel::tasks::BackgroundTaskManager;
use kestrel::tools::fs_tools::{ApplyPatchTool, EditFileTool, ReadFileTool, WriteFileTool};
use kestrel::tools::search_tools::ListDirTool;
use kestrel::tools::{Tool, ToolContext, ToolRegistry};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

fn make_ctx(dir: &TempDir) -> ToolContext {
    let policy =
        WorkspacePolicy::new(dir.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let (_, catalog) = ToolRegistry::with_catalog(false, false, Vec::new());
    ToolContext {
        browser: Default::default(),
        model: None,
        policy,
        checkpoints: Arc::new(CheckpointManager::new()),
        plan: Arc::new(Mutex::new(Vec::new())),
        subagent_runner: None,
        catalog: Some(catalog),
        vm_state: Arc::new(Mutex::new(BTreeMap::new())),
        memory: Arc::new(MemoryStore::with_paths(
            dir.path().join(".harness/memory.json"),
            None,
        )),
        lsp: Arc::new(LspManager::new(dir.path().to_path_buf(), Vec::new())),
        tasks: Arc::new(BackgroundTaskManager::new(dir.path().to_path_buf())),
        skills: Arc::new(kestrel::skills::SkillManager::empty()),
        depth: 0,
        max_depth: 1,
        line_numbers: Default::default(),
        folders: Default::default(),
        gate: Default::default(),
    }
}

/// The program, without a way to change what the user of this computer trusts.
fn cli(bin: impl AsRef<std::ffi::OsStr>) -> Command {
    static TRUSTED: std::sync::LazyLock<TempDir> =
        std::sync::LazyLock::new(|| TempDir::new().unwrap());
    let mut command = Command::new(bin);
    command.env("KESTREL_TRUST_STORE", TRUSTED.path().join("trusted.json"));
    command
}

#[test]
fn cli_binary_end_to_end_subcommands_memory_tools_exec_code_and_stdio_rpc() {
    let bin = env!("CARGO_BIN_EXE_kestrel");
    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join("sample.txt"), "hello cli\n").unwrap();

    // 1. doctor & models & tools
    let doctor = cli(bin)
        .args(["--workspace", ws.path().to_str().unwrap(), "doctor"])
        .output()
        .unwrap();
    assert!(doctor.status.success(), "doctor failed: {:?}", doctor);
    let doc_out = String::from_utf8_lossy(&doctor.stdout);
    assert!(doc_out.contains("Kestrel Doctor"));
    assert!(doc_out.contains("Detected Language Servers"));

    let models = cli(bin)
        .args([
            "--workspace",
            ws.path().to_str().unwrap(),
            "models",
            "--provider",
            "gemini",
        ])
        .output()
        .unwrap();
    assert!(models.status.success());
    assert!(String::from_utf8_lossy(&models.stdout).contains("gemini/"));

    // 2. Durable memory across separate CLI processes
    let mem_save = cli(bin)
        .args([
            "--workspace",
            ws.path().to_str().unwrap(),
            "memory",
            "save",
            "Always run clippy before PR",
            "--key",
            "ci_rule",
            "--tag",
            "rust",
            "--importance",
            "5",
        ])
        .output()
        .unwrap();
    assert!(mem_save.status.success());

    let mem_search = cli(bin)
        .args([
            "--workspace",
            ws.path().to_str().unwrap(),
            "memory",
            "search",
            "clippy",
        ])
        .output()
        .unwrap();
    assert!(mem_search.status.success());
    assert!(String::from_utf8_lossy(&mem_search.stdout).contains("Always run clippy before PR"));

    let mem_del = cli(bin)
        .args([
            "--workspace",
            ws.path().to_str().unwrap(),
            "memory",
            "delete",
            "ci_rule",
        ])
        .output()
        .unwrap();
    assert!(mem_del.status.success());

    // 3. Declarative custom tool add -> list -> remove (--local)
    let tool_add = cli(bin)
        .args([
            "--workspace",
            ws.path().to_str().unwrap(),
            "tools",
            "add",
            "cli_ping",
            "--description",
            "CLI ping test tool",
            "--command",
            "echo pong",
            "--read-only",
            "--local",
        ])
        .output()
        .unwrap();
    assert!(tool_add.status.success());

    let tool_list = cli(bin)
        .args(["--workspace", ws.path().to_str().unwrap(), "tools"])
        .output()
        .unwrap();
    assert!(tool_list.status.success());
    assert!(String::from_utf8_lossy(&tool_list.stdout).contains("cli_ping"));

    let tool_rm = cli(bin)
        .args([
            "--workspace",
            ws.path().to_str().unwrap(),
            "tools",
            "remove",
            "cli_ping",
            "--local",
        ])
        .output()
        .unwrap();
    assert!(tool_rm.status.success());

    // 4. exec-code --dry-run rolls back file mutation
    let dry = cli(bin)
        .args([
            "--workspace",
            ws.path().to_str().unwrap(),
            "exec-code",
            "--dry-run",
            r#"tools.write_file({ path: "should_not_exist.txt", content: "temp" }); return "dry_ok";"#,
        ])
        .output()
        .unwrap();
    assert!(dry.status.success());
    assert!(String::from_utf8_lossy(&dry.stdout).contains("dry_ok"));
    assert!(
        !ws.path().join("should_not_exist.txt").exists(),
        "--dry-run must roll back all writes"
    );

    // 5. serve --stdio JSON-RPC 2.0 round-trip
    let mut rpc_child = cli(bin)
        .args([
            "--workspace",
            ws.path().to_str().unwrap(),
            "--model",
            "mock://echo",
            "serve",
            "--stdio",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    {
        let stdin = rpc_child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":7,"method":"harness.info"}}"#
        )
        .unwrap();
    }
    let rpc_out = rpc_child.wait_with_output().unwrap();
    assert!(rpc_out.status.success());
    let rpc_txt = String::from_utf8_lossy(&rpc_out.stdout);
    let parsed: Value = serde_json::from_str(rpc_txt.trim()).unwrap();
    assert_eq!(parsed["id"], 7);
    assert!(parsed["result"]["model"]
        .as_str()
        .unwrap_or("")
        .contains("mock://echo"));
}

#[test]
fn security_symlink_escape_and_path_traversal_blocked_across_fs_tools() {
    let ws = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let secret_file = outside.path().join("secret.txt");
    std::fs::write(&secret_file, "TOP_SECRET_OUTSIDE_WORKSPACE").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&secret_file, ws.path().join("escape_link.txt")).unwrap();
        std::os::unix::fs::symlink(outside.path(), ws.path().join("escape_dir")).unwrap();
    }

    let ctx = make_ctx(&ws);

    // Direct traversal & absolute outside paths must be blocked
    assert!(ctx.policy.resolve_workspace_path("../outside.txt").is_err());
    assert!(ctx
        .policy
        .resolve_workspace_path(secret_file.to_str().unwrap())
        .is_err());

    #[cfg(unix)]
    {
        // Symlink to outside file must be blocked across read, write, edit, and patch
        let r = ReadFileTool.execute(json!({ "path": "escape_link.txt" }), &ctx);
        assert!(r.is_error, "read_file must block symlink escape");

        let w = WriteFileTool.execute(
            json!({ "path": "escape_link.txt", "content": "OVERWRITTEN" }),
            &ctx,
        );
        assert!(w.is_error, "write_file must block symlink escape");

        let w_nested = WriteFileTool.execute(
            json!({ "path": "escape_dir/new_file.txt", "content": "PWN" }),
            &ctx,
        );
        assert!(
            w_nested.is_error,
            "write_file must block symlinked directory escape"
        );

        let e = EditFileTool.execute(
            json!({ "path": "escape_link.txt", "old_string": "TOP", "new_string": "HACK" }),
            &ctx,
        );
        assert!(e.is_error, "edit_file must block symlink escape");

        let l = ListDirTool.execute(json!({ "path": "escape_dir" }), &ctx);
        assert!(l.is_error, "list_dir must block symlinked directory escape");

        // Confirm external file was never modified
        assert_eq!(
            std::fs::read_to_string(&secret_file).unwrap(),
            "TOP_SECRET_OUTSIDE_WORKSPACE"
        );
    }
}

#[test]
fn codemode_vm_adversarial_recursion_utf8_syntax_and_fuel_resilience() {
    let ws = TempDir::new().unwrap();
    let ctx = make_ctx(&ws);

    // 1. Unbounded recursion must fail cleanly via MAX_CALL_DEPTH (never stack-overflow Rust!)
    let rec = CodeExecuteTool.execute(
        json!({ "code": "function boom(n) { return boom(n + 1); } return boom(0);" }),
        &ctx,
    );
    assert!(rec.is_error, "expected recursion limit error");
    assert!(
        rec.content.contains("call depth") || rec.content.contains("fuel"),
        "unexpected error: {}",
        rec.content
    );

    // 2. Malformed syntax inputs must return clean errors and never panic
    let malformed_scripts = [
        "let x = ;",
        "\"unterminated string",
        "`unterminated template ${1 + 2",
        "function f(a, b { return a; }",
        "let r = /unterminated_regex",
        "[[[[[[[[",
        "}}}}}}",
        "const { a } = ;",
    ];
    for script in malformed_scripts {
        let out = CodeExecuteTool.execute(json!({ "code": script }), &ctx);
        assert!(out.is_error, "malformed script should error: {script}");
    }

    // 3. UTF-8 multibyte / emoji / CJK strings work cleanly without slicing panics
    let utf8 = CodeExecuteTool.execute(
        json!({
            "code": r#"
const greeting = "🦀 Rust café 日本語";
tools.write_file({ path: "utf8.txt", content: greeting });
const readBack = tools.read_file({ path: "utf8.txt" }).content;
assert(readBack.includes("🦀") && readBack.includes("日本語"));
return { len: greeting.length, ok: true };
"#
        }),
        &ctx,
    );
    assert!(!utf8.is_error, "UTF-8 script failed: {}", utf8.content);
    assert!(utf8.content.contains("\"ok\": true"));
}

#[test]
fn apply_patch_multi_file_unified_diff_and_edit_file_edge_cases() {
    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join("a.txt"), "alpha\nbeta\ngamma\n").unwrap();
    std::fs::write(ws.path().join("obsolete.txt"), "delete me\n").unwrap();
    std::fs::write(ws.path().join("dup.txt"), "foo\nfoo\n").unwrap();
    let ctx = make_ctx(&ws);

    // 1. *** Begin Patch with Add + Update + Delete in one call
    let patch = r#"*** Begin Patch
*** Add File: created.txt
+hello created
*** Update File: a.txt
@@
 alpha
-beta
+BETA_UPDATED
 gamma
*** Delete File: obsolete.txt
*** End Patch"#;
    let res = ApplyPatchTool.execute(json!({ "patch": patch }), &ctx);
    assert!(!res.is_error, "apply_patch failed: {}", res.content);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("created.txt")).unwrap(),
        "hello created\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("a.txt")).unwrap(),
        "alpha\nBETA_UPDATED\ngamma\n"
    );
    assert!(!ws.path().join("obsolete.txt").exists());

    // 2. Standard unified diff format
    let udiff =
        "--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n alpha\n-BETA_UPDATED\n+BETA_FINAL\n gamma\n";
    let ures = ApplyPatchTool.execute(json!({ "patch": udiff }), &ctx);
    assert!(!ures.is_error, "unified diff failed: {}", ures.content);
    assert!(std::fs::read_to_string(ws.path().join("a.txt"))
        .unwrap()
        .contains("BETA_FINAL"));

    // 3. edit_file rejects ambiguous non-unique match unless replace_all=true
    let ambig = EditFileTool.execute(
        json!({ "path": "dup.txt", "old_string": "foo", "new_string": "bar" }),
        &ctx,
    );
    assert!(ambig.is_error, "ambiguous edit_file should fail");
    let all = EditFileTool.execute(
        json!({ "path": "dup.txt", "old_string": "foo", "new_string": "bar", "replace_all": true }),
        &ctx,
    );
    assert!(!all.is_error, "replace_all should succeed: {}", all.content);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("dup.txt")).unwrap(),
        "bar\nbar\n"
    );
}

#[test]
fn session_persistence_roundtrip_and_corrupted_json_resilience() {
    let ws = TempDir::new().unwrap();
    let mut sess = Session::new("gemini/gemini-3.5-flash", ws.path().to_path_buf());
    sess.messages.push(Message::system("sys"));
    sess.messages.push(Message::user("hi"));
    sess.messages.push(Message::assistant_text("hello"));
    sess.plan.push(PlanStep {
        title: "Verify CI".into(),
        status: "done".into(),
    });
    sess.vm_state.insert("counter".into(), json!(42));
    sess.total_usage = TokenUsage {
        input_tokens: 1200,
        output_tokens: 340,
        reasoning_tokens: 50,
        cached_tokens: 200,
        cache_write_tokens: 0,
        cost_usd: None,
    };
    sess.total_cost_usd = 0.0123;
    sess.turns_completed = 2;

    let saved_path = sess.save().unwrap();
    assert!(saved_path.is_file());

    let loaded = Session::load(ws.path(), &sess.id).unwrap();
    assert_eq!(loaded.id, sess.id);
    assert_eq!(loaded.messages.len(), 3);
    assert_eq!(loaded.plan.len(), 1);
    assert_eq!(loaded.vm_state.get("counter"), Some(&json!(42)));
    assert_eq!(loaded.total_usage.input_tokens, 1200);
    assert!((loaded.total_cost_usd - 0.0123).abs() < 1e-9);
    assert_eq!(loaded.turns_completed, 2);

    let listed = Session::list(ws.path()).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, sess.id);

    // Corrupted JSON file must return clean Err without panicking
    std::fs::write(
        Session::sessions_dir(ws.path()).join("corrupt.json"),
        "{not valid json!!!",
    )
    .unwrap();
    assert!(Session::load(ws.path(), "corrupt").is_err());
}

#[test]
fn concurrent_memory_store_stress_across_eight_threads() {
    let ws = TempDir::new().unwrap();
    let store = Arc::new(MemoryStore::with_paths(
        ws.path().join(".harness/memory.json"),
        None,
    ));

    std::thread::scope(|s| {
        for tid in 0..8usize {
            let st = store.clone();
            s.spawn(move || {
                for j in 0..10usize {
                    let key = format!("t{tid}_k{j}");
                    st.save(
                        format!("Thread {tid} durable fact #{j}"),
                        Some(key.clone()),
                        vec![format!("t{tid}")],
                        MemoryScope::Workspace,
                        ((j % 5) + 1) as u8,
                    )
                    .unwrap();
                    let hits = st.search("durable fact", Some(MemoryScope::Workspace), &[], 5);
                    assert!(!hits.is_empty());
                }
            });
        }
    });

    let all = store.list(Some(MemoryScope::Workspace));
    assert_eq!(
        all.len(),
        80,
        "all 80 concurrent saves must persist atomically"
    );
}

#[test]
fn kestrel_primary_and_legacy_harness_fallback_compatibility() {
    // 1. Legacy `.harness` workspace data directory is honored when `.kestrel` is absent.
    let legacy_ws = TempDir::new().unwrap();
    std::fs::create_dir_all(legacy_ws.path().join(".harness")).unwrap();
    assert_eq!(
        kestrel::config::workspace_data_dir(legacy_ws.path()),
        legacy_ws.path().join(".harness")
    );

    // Once `.kestrel` exists, primary `.kestrel` takes precedence.
    std::fs::create_dir_all(legacy_ws.path().join(".kestrel")).unwrap();
    assert_eq!(
        kestrel::config::workspace_data_dir(legacy_ws.path()),
        legacy_ws.path().join(".kestrel")
    );

    // Fresh workspace defaults to `.kestrel`.
    let fresh_ws = TempDir::new().unwrap();
    assert_eq!(
        kestrel::config::workspace_data_dir(fresh_ws.path()),
        fresh_ws.path().join(".kestrel")
    );

    // 2. Legacy `harness.toml` loads cleanly and `kestrel.toml` overrides it.
    let cfg_ws = TempDir::new().unwrap();
    std::fs::write(
        cfg_ws.path().join("harness.toml"),
        "default_model = \"openai/gpt-4o\"\nmax_steps = 11\n",
    )
    .unwrap();
    let legacy_cfg = kestrel::config::HarnessConfig::load(None, cfg_ws.path()).unwrap();
    assert_eq!(legacy_cfg.default_model, "openai/gpt-4o");
    assert_eq!(legacy_cfg.max_steps, 11);

    std::fs::write(
        cfg_ws.path().join("kestrel.toml"),
        "default_model = \"gemini/gemini-3.5-flash-lite\"\n",
    )
    .unwrap();
    let merged_cfg = kestrel::config::HarnessConfig::load(None, cfg_ws.path()).unwrap();
    assert_eq!(merged_cfg.default_model, "gemini/gemini-3.5-flash-lite");
    assert_eq!(merged_cfg.max_steps, 11);

    // 3. Custom shell tools export BOTH `KESTREL_ARG_*` and legacy `HARNESS_ARG_*`.
    let tool_ws = TempDir::new().unwrap();
    let ctx = make_ctx(&tool_ws);
    let custom = kestrel::tools::custom_tools::CustomToolConfig {
        name: "dual_env_echo".into(),
        description: "Verify Kestrel and legacy Harness env vars".into(),
        command: Some(
            "printf 'k=%s|h=%s|kj=%s|hj=%s' \"$KESTREL_ARG_WHO\" \"$HARNESS_ARG_WHO\" \"$KESTREL_TOOL_ARGS_JSON\" \"$HARNESS_TOOL_ARGS_JSON\""
                .into(),
        ),
        http_url: None,
        http_method: None,
        headers: BTreeMap::new(),
        parameters: Some(json!({
            "type": "object",
            "properties": { "who": { "type": "string" } },
            "required": ["who"]
        })),
        read_only: true,
        expose_directly: false,
        plugin_root: None,
        timeout_secs: None,
    }
    .build_tool()
    .unwrap();
    let out = custom.execute(json!({ "who": "kestrel" }), &ctx);
    assert!(!out.is_error, "custom tool failed: {}", out.content);
    assert!(out.content.contains("k=kestrel|h=kestrel|"));
    assert!(out.content.contains("kj={\"who\":\"kestrel\"}"));
    assert!(out.content.contains("hj={\"who\":\"kestrel\"}"));

    // 4. Env var fallback: `HARNESS_MODEL` works and `KESTREL_MODEL` overrides it.
    let bin = env!("CARGO_BIN_EXE_kestrel");
    let legacy_env = cli(bin)
        .args(["--workspace", fresh_ws.path().to_str().unwrap(), "doctor"])
        .env_remove("KESTREL_MODEL")
        .env("HARNESS_MODEL", "openai/gpt-4o-mini")
        .output()
        .unwrap();
    assert!(legacy_env.status.success());
    assert!(
        String::from_utf8_lossy(&legacy_env.stdout).contains("Default Model: openai/gpt-4o-mini")
    );

    let kestrel_env = cli(bin)
        .args(["--workspace", fresh_ws.path().to_str().unwrap(), "doctor"])
        .env("HARNESS_MODEL", "openai/gpt-4o-mini")
        .env("KESTREL_MODEL", "gemini/gemini-3.5-flash")
        .output()
        .unwrap();
    assert!(kestrel_env.status.success());
    assert!(String::from_utf8_lossy(&kestrel_env.stdout)
        .contains("Default Model: gemini/gemini-3.5-flash"));

    // 5. Legacy `.harness/memory.json` stays visible even after `.kestrel/instructions.md` exists.
    let mem_ws = TempDir::new().unwrap();
    let legacy_store = MemoryStore::with_paths(mem_ws.path().join(".harness/memory.json"), None);
    legacy_store
        .save(
            "legacy architecture preference",
            Some("arch_pref".into()),
            vec!["legacy".into()],
            MemoryScope::Workspace,
            5,
        )
        .unwrap();
    std::fs::create_dir_all(mem_ws.path().join(".kestrel")).unwrap();
    std::fs::write(
        mem_ws.path().join(".kestrel/instructions.md"),
        "Use Kestrel conventions.\n",
    )
    .unwrap();
    let reopened = MemoryStore::new(mem_ws.path());
    assert_eq!(
        reopened.workspace_path(),
        mem_ws.path().join(".harness/memory.json")
    );
    let hits = reopened.search(
        "architecture preference",
        Some(MemoryScope::Workspace),
        &[],
        5,
    );
    assert!(
        hits.iter()
            .any(|(e, _)| e.content.contains("legacy architecture preference")),
        "legacy memory entry must remain searchable after .kestrel directory appears"
    );

    // 6. `kestrel models remove` and `kestrel tools remove` clean up aliases/tools in legacy `harness.toml`.
    let rm_ws = TempDir::new().unwrap();
    std::fs::write(
        rm_ws.path().join("harness.toml"),
        "[profiles.legacy_alias]\nprovider = \"openai\"\nmodel = \"gpt-4o\"\n\n[[custom_tools]]\nname = \"legacy_tool\"\ndescription = \"legacy shell tool\"\ncommand = \"echo hi\"\n",
    )
    .unwrap();
    let rm_model = cli(bin)
        .args([
            "--workspace",
            rm_ws.path().to_str().unwrap(),
            "models",
            "remove",
            "legacy_alias",
            "--local",
        ])
        .output()
        .unwrap();
    assert!(rm_model.status.success());
    assert!(
        String::from_utf8_lossy(&rm_model.stdout).contains("Removed custom model `legacy_alias`")
    );

    let rm_tool = cli(bin)
        .args([
            "--workspace",
            rm_ws.path().to_str().unwrap(),
            "tools",
            "remove",
            "legacy_tool",
            "--local",
        ])
        .output()
        .unwrap();
    assert!(rm_tool.status.success());
    assert!(String::from_utf8_lossy(&rm_tool.stdout).contains("Removed custom tool `legacy_tool`"));

    let reloaded = kestrel::config::HarnessConfig::load(None, rm_ws.path()).unwrap();
    assert!(!reloaded.profiles.contains_key("legacy_alias"));
    assert!(reloaded
        .custom_tools
        .iter()
        .all(|t| t.name != "legacy_tool"));
}

#[test]
fn edit_file_keeps_the_line_endings_of_the_file() {
    let tmp = TempDir::new().unwrap();
    let ctx = make_ctx(&tmp);
    let file = tmp.path().join("a.txt");
    // The model always writes `\n`, because read_file does not show line endings.
    for (before, old, new, all, after) in [
        (
            "a\r\nb\r\nc\r\n",
            "a\nb\n",
            "A\nB\n",
            false,
            "A\r\nB\r\nc\r\n",
        ),
        ("a\r\nb\r\n", "b", "b\nc", false, "a\r\nb\r\nc\r\n"),
        ("a\r\nb\r\n", "a\r\nb", "x\r\ny", false, "x\r\ny\r\n"),
        ("a\r\nb\r\na\r\nb\r\n", "a\nb", "c", true, "c\r\nc\r\n"),
        ("a\nb\n", "a\nb", "c\nd", false, "c\nd\n"),
        // In a file with both kinds, only the edited lines count.
        ("x\na\r\nb\r\n", "a\nb", "c\nd", false, "x\nc\r\nd\r\n"),
        ("x\ny\na\r\n", "x\ny", "c\nd", false, "c\nd\na\r\n"),
    ] {
        std::fs::write(&file, before).unwrap();
        let out = EditFileTool.execute(
            json!({ "path": "a.txt", "old_string": old, "new_string": new, "replace_all": all }),
            &ctx,
        );
        assert!(!out.is_error, "{before:?}: {}", out.content);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), after, "{before:?}");
    }
}
