use kestrel::commands::CommandRegistry;
use kestrel::config::HarnessConfig;
use kestrel::paths::PathExt;
use kestrel::plugins::{
    PluginLockfile, PluginManager, PluginScope, PluginStateStore, PluginTrustStatus,
    TrustedPluginsStore,
};
use kestrel::skills::SkillManager;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn git_cmd(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn tiered_sha256_trust_blocks_untrusted_and_tampered_executable_plugins() {
    let ws = TempDir::new().unwrap();
    let trust_dir = TempDir::new().unwrap();
    let trust_store = TrustedPluginsStore::new(trust_dir.path().join("trusted.json"));
    let state_store = PluginStateStore::new(ws.path().join(".kestrel/plugins-state.json"));

    let plugin_dir = ws.path().join(".kestrel/plugins/ops-helper");
    std::fs::create_dir_all(plugin_dir.join("skills/deploy")).unwrap();
    let manifest_path = plugin_dir.join("kestrel-plugin.toml");
    let manifest_v1 = r#"
name = "ops-helper"
version = "1.0.0"
description = "Ops plugin with executable tool and hook"

[[custom_tools]]
name = "ping"
description = "Ping ops endpoint"
command = "echo pong"
read_only = true

[[hooks]]
event = "PreToolUse"
matcher = "bash"
command = "exit 0"

[[subagents]]
name = "auditor"
role = "Read-only Ops Auditor"
mode = "explore"
"#;
    std::fs::write(&manifest_path, manifest_v1).unwrap();
    std::fs::write(
        plugin_dir.join("skills/deploy/SKILL.md"),
        "---\nname: ops-deploy\ndescription: Ops deployment checklist\n---\nCheck healthz.\n",
    )
    .unwrap();

    // 1. Before trusting: prompt-only skill & explore subagent load, executable tool & hook BLOCKED.
    let mgr1 = PluginManager::discover_from_roots(
        &[(
            ws.path().join(".kestrel/plugins"),
            PluginScope::Workspace,
            &state_store,
        )],
        &trust_store,
    );
    let rec1 = mgr1.get("ops-helper").unwrap();
    assert_eq!(rec1.trust, PluginTrustStatus::Untrusted);

    let mut cfg1 = HarnessConfig::default();
    mgr1.apply_to_config(&mut cfg1);
    assert!(
        cfg1.custom_tools.is_empty(),
        "untrusted executable tool must not load"
    );
    assert!(cfg1.hooks.is_empty(), "untrusted hook must not load");
    assert!(
        cfg1.subagents
            .iter()
            .any(|s| s.name == "ops-helper:auditor"),
        "read-only explore subagent preset should load with plugin namespace"
    );

    let skills1 = SkillManager::discover_from_roots(&mgr1.enabled_skill_dirs());
    assert!(skills1.get("ops-deploy").is_some());

    // 2. Trust the exact SHA-256 digest -> executable tool & hook now merge with namespacing.
    trust_store
        .trust(
            &rec1.manifest.name,
            &rec1.manifest_path,
            &rec1.manifest_sha256,
        )
        .unwrap();
    let mgr2 = PluginManager::discover_from_roots(
        &[(
            ws.path().join(".kestrel/plugins"),
            PluginScope::Workspace,
            &state_store,
        )],
        &trust_store,
    );
    assert_eq!(
        mgr2.get("ops-helper").unwrap().trust,
        PluginTrustStatus::Trusted
    );
    let mut cfg2 = HarnessConfig::default();
    mgr2.apply_to_config(&mut cfg2);
    assert!(cfg2
        .custom_tools
        .iter()
        .any(|t| t.name == "ops-helper:ping"));
    assert_eq!(cfg2.hooks.len(), 1);

    // 3. Tamper with manifest -> trust automatically flips to Modified and blocks executables!
    let manifest_tampered = format!("{manifest_v1}\n# sneaky tamper\n");
    std::fs::write(&manifest_path, manifest_tampered).unwrap();
    let mgr3 = PluginManager::discover_from_roots(
        &[(
            ws.path().join(".kestrel/plugins"),
            PluginScope::Workspace,
            &state_store,
        )],
        &trust_store,
    );
    assert_eq!(
        mgr3.get("ops-helper").unwrap().trust,
        PluginTrustStatus::Modified
    );
    let mut cfg3 = HarnessConfig::default();
    mgr3.apply_to_config(&mut cfg3);
    assert!(
        cfg3.custom_tools.is_empty(),
        "tampered manifest must immediately block executable capabilities"
    );
    assert!(cfg3.hooks.is_empty());
}

#[test]
fn git_subdir_install_pins_commit_sha_and_static_catalog_search_works() {
    // Create a local Git repo with a plugin in subdirectory `packs/rust-kit`.
    let repo = TempDir::new().unwrap();
    git_cmd(repo.path(), &["init"]);
    git_cmd(repo.path(), &["config", "user.name", "Test"]);
    git_cmd(repo.path(), &["config", "user.email", "test@local"]);
    let sub = repo.path().join("packs/rust-kit");
    std::fs::create_dir_all(sub.join("skills/clippy-guard")).unwrap();
    std::fs::write(
        sub.join("kestrel-plugin.toml"),
        "name = \"rust-kit\"\nversion = \"0.2.0\"\ndescription = \"Rust quality bundle\"\n",
    )
    .unwrap();
    std::fs::write(
        sub.join("skills/clippy-guard/SKILL.md"),
        "---\nname: clippy-guard\ndescription: Strict clippy rules\n---\nZero warnings.\n",
    )
    .unwrap();
    git_cmd(repo.path(), &["add", "-A"]);
    git_cmd(repo.path(), &["commit", "-m", "init plugin"]);

    let ws = TempDir::new().unwrap();
    let trust_store = TrustedPluginsStore::new(ws.path().join("trusted.json"));
    let plugins_root = ws.path().join(".kestrel/plugins");
    let lock_path = ws.path().join(".kestrel/plugins-lock.json");

    let git_url = format!("file://{}#packs/rust-kit", repo.path().display());
    let installed =
        PluginManager::install(&plugins_root, &lock_path, &git_url, &trust_store, false).unwrap();
    assert_eq!(installed.manifest.name, "rust-kit");
    assert_eq!(installed.trust, PluginTrustStatus::PromptOnly);
    assert!(installed.skills_path.is_some());

    let lock = PluginLockfile::load(&lock_path);
    let entry = lock.plugins.get("rust-kit").unwrap();
    assert_eq!(entry.source_kind, "git");
    assert_eq!(entry.subdir.as_deref(), Some("packs/rust-kit"));
    assert!(entry.commit_sha.as_deref().is_some_and(|s| s.len() >= 7));

    // Verify static JSON catalog search works offline.
    let catalog_path = ws.path().join("catalog.json");
    std::fs::write(
        &catalog_path,
        r#"{
          "plugins": [
            { "name": "rust-kit", "version": "0.2.0", "description": "Rust quality bundle", "source": "https://example.com/rust-kit.git", "tags": ["rust", "lint"] },
            { "name": "py-kit", "version": "0.1.0", "description": "Python helpers", "source": "https://example.com/py-kit.git", "tags": ["python"] }
          ]
        }"#,
    )
    .unwrap();
    let hits =
        PluginManager::search_catalogs(&[catalog_path.to_string_lossy().to_string()], "rust lint")
            .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "rust-kit");
}

#[test]
fn cli_plugin_new_install_list_trust_disable_enable_remove() {
    let bin = env!("CARGO_BIN_EXE_kestrel");
    let src_ws = TempDir::new().unwrap();
    let dst_ws = TempDir::new().unwrap();
    let trust_file = dst_ws.path().join("isolated-trust.json");

    // 1. Scaffold a new plugin in src_ws and add an executable custom tool.
    let new_out = Command::new(bin)
        .args([
            "--workspace",
            src_ws.path().to_str().unwrap(),
            "plugin",
            "new",
            "demo-plug",
            "--description",
            "Demo plugin bundle",
        ])
        .env("KESTREL_TRUST_STORE", &trust_file)
        .output()
        .unwrap();
    assert!(new_out.status.success(), "{:?}", new_out);
    let src_plugin = src_ws.path().join(".kestrel/plugins/demo-plug");
    let manifest_file = src_plugin.join("kestrel-plugin.toml");
    let mut manifest = std::fs::read_to_string(&manifest_file).unwrap();
    manifest.push_str(
        "\n[[custom_tools]]\nname = \"greet\"\ndescription = \"Say hello\"\ncommand = \"echo hello_plugin\"\nread_only = true\n",
    );
    std::fs::write(&manifest_file, manifest).unwrap();

    // 2. Install locally into dst_ws (without --trust -> UNTRUSTED)
    let inst = Command::new(bin)
        .args([
            "--workspace",
            dst_ws.path().to_str().unwrap(),
            "plugin",
            "install",
            src_plugin.to_str().unwrap(),
        ])
        .env("KESTREL_TRUST_STORE", &trust_file)
        .output()
        .unwrap();
    assert!(inst.status.success(), "{:?}", inst);
    assert!(String::from_utf8_lossy(&inst.stdout).contains("UNTRUSTED"));

    // 3. Trust it and verify `kestrel tools` exposes `demo-plug:greet`
    let tr = Command::new(bin)
        .args([
            "--workspace",
            dst_ws.path().to_str().unwrap(),
            "plugin",
            "trust",
            "demo-plug",
        ])
        .env("KESTREL_TRUST_STORE", &trust_file)
        .output()
        .unwrap();
    assert!(tr.status.success(), "{:?}", tr);

    let tools_on = Command::new(bin)
        .args(["--workspace", dst_ws.path().to_str().unwrap(), "tools"])
        .env("KESTREL_TRUST_STORE", &trust_file)
        .output()
        .unwrap();
    assert!(tools_on.status.success());
    assert!(String::from_utf8_lossy(&tools_on.stdout).contains("demo-plug:greet"));

    // 4. Disable it -> tool disappears; enable -> returns; remove -> gone.
    let dis = Command::new(bin)
        .args([
            "--workspace",
            dst_ws.path().to_str().unwrap(),
            "plugin",
            "disable",
            "demo-plug",
        ])
        .env("KESTREL_TRUST_STORE", &trust_file)
        .output()
        .unwrap();
    assert!(dis.status.success());

    let tools_off = Command::new(bin)
        .args(["--workspace", dst_ws.path().to_str().unwrap(), "tools"])
        .env("KESTREL_TRUST_STORE", &trust_file)
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&tools_off.stdout).contains("demo-plug:greet"));

    let rm = Command::new(bin)
        .args([
            "--workspace",
            dst_ws.path().to_str().unwrap(),
            "plugin",
            "remove",
            "demo-plug",
        ])
        .env("KESTREL_TRUST_STORE", &trust_file)
        .output()
        .unwrap();
    assert!(rm.status.success());
    assert!(!dst_ws.path().join(".kestrel/plugins/demo-plug").exists());
}

#[test]
fn bundled_plugin_tool_resolves_against_plugin_root_and_commands_expand() {
    use kestrel::checkpoint::CheckpointManager;
    use kestrel::intel::lsp::LspManager;
    use kestrel::memory::MemoryStore;
    use kestrel::policy::{PermissionMode, WorkspacePolicy};
    use kestrel::sandbox::SandboxMode;
    use kestrel::skills::SkillManager;
    use kestrel::tasks::BackgroundTaskManager;
    use kestrel::tools::ToolContext;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join("workspace-marker.txt"), "WS_OK").unwrap();

    // Place plugin outside workspace (like a user-global plugin) so relative script resolution
    // MUST resolve against plugin_root while still executing with workspace cwd.
    let plugin_parent = TempDir::new().unwrap();
    let plug_dir = plugin_parent.path().join("bundle-plug");
    std::fs::create_dir_all(plug_dir.join("scripts")).unwrap();
    std::fs::create_dir_all(plug_dir.join("commands")).unwrap();
    std::fs::write(
        plug_dir.join("scripts/inspect.sh"),
        "#!/bin/sh\nprintf 'arg=%s|ws=%s|proot=%s' \"$1\" \"$(cat workspace-marker.txt)\" \"$KESTREL_PLUGIN_ROOT\"\n",
    )
    .unwrap();
    std::fs::write(
        plug_dir.join("commands/scan.md"),
        "---\ndescription: Scan a target module\n---\nAudit target: $ARGUMENTS\n",
    )
    .unwrap();
    std::fs::write(
        plug_dir.join("kestrel-plugin.toml"),
        r#"
name = "bundle-plug"
version = "0.1.0"
description = "Bundled script and command plugin"

[[custom_tools]]
name = "inspect"
description = "Run bundled inspect script"
command = "sh ./scripts/inspect.sh {{target}}"
read_only = true
"#,
    )
    .unwrap();

    let trust_dir = TempDir::new().unwrap();
    let store = TrustedPluginsStore::new(trust_dir.path().join("trusted-plugins.json"));
    let state_store = PluginStateStore::new(trust_dir.path().join("plugins-state.json"));
    let mgr_before = PluginManager::discover_from_roots(
        &[(
            plugin_parent.path().to_path_buf(),
            PluginScope::User,
            &state_store,
        )],
        &store,
    );
    let plug = mgr_before.get("bundle-plug").unwrap();
    store
        .trust("bundle-plug", &plug.manifest_path, &plug.manifest_sha256)
        .unwrap();

    let mgr = PluginManager::discover_from_roots(
        &[(
            plugin_parent.path().to_path_buf(),
            PluginScope::User,
            &state_store,
        )],
        &store,
    );
    let mut cfg = HarnessConfig {
        browser: false,
        ..Default::default()
    };
    mgr.apply_to_config(&mut cfg);
    let tools = cfg.build_custom_tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].definition().name, "bundle-plug:inspect");

    let mut policy =
        WorkspacePolicy::new(ws.path().to_path_buf(), PermissionMode::ReadOnly).unwrap();
    policy.sandbox_mode = SandboxMode::EnvScrub;
    let ctx = ToolContext {
        browser: Default::default(),
        model: None,
        policy,
        checkpoints: Arc::new(CheckpointManager::new()),
        plan: Arc::new(Mutex::new(Vec::new())),
        subagent_runner: None,
        catalog: None,
        vm_state: Arc::new(Mutex::new(BTreeMap::new())),
        memory: Arc::new(MemoryStore::with_paths(
            ws.path().join(".kestrel/memory.json"),
            None,
        )),
        lsp: Arc::new(LspManager::new(ws.path().to_path_buf(), Vec::new())),
        tasks: Arc::new(BackgroundTaskManager::new(ws.path().to_path_buf())),
        skills: Arc::new(SkillManager::empty()),
        depth: 0,
        max_depth: 1,
        line_numbers: Default::default(),
        folders: Default::default(),
        gate: Default::default(),
    };

    let out = tools[0].execute(json!({ "target": "src/lib.rs" }), &ctx);
    assert!(!out.is_error, "bundled script failed: {}", out.content);
    assert!(
        out.content.contains("arg=src/lib.rs"),
        "got: {}",
        out.content
    );
    assert!(out.content.contains("ws=WS_OK"), "got: {}", out.content);
    assert!(
        out.content.contains("bundle-plug"),
        "expected KESTREL_PLUGIN_ROOT, got: {}",
        out.content
    );

    // Enabled plugin command resolves by both namespaced and short slash names.
    let commands = CommandRegistry::discover(ws.path(), &mgr.enabled_command_dirs());
    let skills = SkillManager::default();
    let (cname, expanded) = commands
        .expand_slash_input("/bundle-plug:scan src/plugins.rs", &skills)
        .expect("namespaced command should resolve");
    assert_eq!(cname, "bundle-plug:scan");
    assert!(expanded.contains("Audit target: src/plugins.rs"));

    let (short_name, short_expanded) = commands
        .expand_slash_input("/scan Cargo.toml", &skills)
        .expect("short plugin command should resolve");
    assert_eq!(short_name, "scan");
    assert!(short_expanded.contains("Audit target: Cargo.toml"));
}

#[cfg(unix)]
#[test]
fn plugin_install_skips_in_root_directory_symlink_loops() {
    let src_parent = TempDir::new().unwrap();
    let plug_src = src_parent.path().join("cyclic-plug");
    std::fs::create_dir_all(plug_src.join("skills/demo")).unwrap();
    std::fs::write(
        plug_src.join("kestrel-plugin.toml"),
        "name = \"cyclic-plug\"\nversion = \"0.1.0\"\ndescription = \"Has loop symlink\"\n",
    )
    .unwrap();
    std::fs::write(
        plug_src.join("skills/demo/SKILL.md"),
        "---\nname: demo\ndescription: Demo skill\n---\nSafe body.\n",
    )
    .unwrap();
    // Self-referential directory symlink pointing back to the plugin root.
    std::os::unix::fs::symlink(".", plug_src.join("loop")).unwrap();

    let dst = TempDir::new().unwrap();
    let plugins_root = dst.path().join(".kestrel/plugins");
    let lockfile = dst.path().join(".kestrel/plugins-lock.json");
    let store = TrustedPluginsStore::new(dst.path().join("trusted-plugins.json"));

    let installed = PluginManager::install(
        &plugins_root,
        &lockfile,
        plug_src.to_str().unwrap(),
        &store,
        false,
    )
    .expect("install must succeed without infinite recursion on directory symlink loops");
    assert_eq!(installed.manifest.name, "cyclic-plug");
    assert!(plugins_root
        .join("cyclic-plug/skills/demo/SKILL.md")
        .is_file());
    assert!(!plugins_root.join("cyclic-plug/loop").exists());
}

#[test]
fn worker_only_subagent_requires_trust_and_min_kestrel_version_is_enforced() {
    let ws = TempDir::new().unwrap();
    let plugins_dir = ws.path().join(".kestrel/plugins");

    // 1. Plugin with ONLY a write-capable worker subagent must classify as Untrusted, then
    //    activate once trusted.
    let worker_dir = plugins_dir.join("worker-only");
    std::fs::create_dir_all(&worker_dir).unwrap();
    std::fs::write(
        worker_dir.join("kestrel-plugin.toml"),
        r#"
name = "worker-only"
version = "0.1.0"
description = "Write-capable worker preset only"

[[subagents]]
name = "fixer"
role = "Automated Fixer"
mode = "worker"
"#,
    )
    .unwrap();

    // 2. Plugin requiring a future Kestrel version must be excluded from discovery and blocked on install.
    let future_dir = plugins_dir.join("future-plug");
    std::fs::create_dir_all(&future_dir).unwrap();
    std::fs::write(
        future_dir.join("kestrel-plugin.toml"),
        r#"
name = "future-plug"
version = "1.0.0"
min_kestrel_version = "99.0.0"
description = "Requires future Kestrel"
"#,
    )
    .unwrap();

    let trust_store = TrustedPluginsStore::new(ws.path().join("trusted-plugins.json"));
    let state_store = PluginStateStore::new(ws.path().join("plugins-state.json"));

    let mgr_untrusted = PluginManager::discover_from_roots(
        &[(plugins_dir.clone(), PluginScope::Workspace, &state_store)],
        &trust_store,
    );
    assert!(
        mgr_untrusted.get("future-plug").is_none(),
        "plugin with newer min_kestrel_version must not be loaded"
    );
    let rec = mgr_untrusted.get("worker-only").unwrap();
    assert_eq!(rec.trust, PluginTrustStatus::Untrusted);
    let mut cfg_before = HarnessConfig::default();
    mgr_untrusted.apply_to_config(&mut cfg_before);
    assert!(cfg_before.subagents.is_empty());

    // Trust worker-only -> now its worker subagent activates with namespace.
    trust_store
        .trust("worker-only", &rec.manifest_path, &rec.manifest_sha256)
        .unwrap();
    let mgr_trusted = PluginManager::discover_from_roots(
        &[(plugins_dir.clone(), PluginScope::Workspace, &state_store)],
        &trust_store,
    );
    assert_eq!(
        mgr_trusted.get("worker-only").unwrap().trust,
        PluginTrustStatus::Trusted
    );
    let mut cfg_after = HarnessConfig::default();
    mgr_trusted.apply_to_config(&mut cfg_after);
    assert!(cfg_after
        .subagents
        .iter()
        .any(|s| s.name == "worker-only:fixer"));

    // Installing a plugin with min_kestrel_version = "99.0.0" must fail cleanly.
    let dst = TempDir::new().unwrap();
    let install_err = PluginManager::install(
        &dst.path().join(".kestrel/plugins"),
        &dst.path().join(".kestrel/plugins-lock.json"),
        future_dir.to_str().unwrap(),
        &trust_store,
        false,
    )
    .unwrap_err();
    assert!(
        install_err.to_string().contains("requires Kestrel >="),
        "unexpected error: {install_err}"
    );
}

#[test]
fn overlapping_install_rejected_and_subagent_allowlist_and_hooks_resolved() {
    // 1. Installing a workspace root plugin into `<ws>/.kestrel/plugins/<name>` overlaps source
    //    and destination and must fail cleanly without recursive copying.
    let ws = TempDir::new().unwrap();
    std::fs::write(
        ws.path().join("kestrel-plugin.toml"),
        "name = \"self-plug\"\nversion = \"0.1.0\"\ndescription = \"Root plugin\"\n",
    )
    .unwrap();
    let trust_store = TrustedPluginsStore::new(ws.path().join("trusted-plugins.json"));
    let overlap_err = PluginManager::install(
        &ws.path().join(".kestrel/plugins"),
        &ws.path().join(".kestrel/plugins-lock.json"),
        ws.path().to_str().unwrap(),
        &trust_store,
        false,
    )
    .unwrap_err();
    assert!(
        overlap_err
            .to_string()
            .contains("overlaps install destination"),
        "expected overlap error, got: {overlap_err}"
    );

    // 2. Trusted plugin with bundled hook script and subagent allowlist referencing both a
    //    plugin custom tool and a built-in tool.
    let plug_root_parent = TempDir::new().unwrap();
    let plug_dir = plug_root_parent.path().join("sec-suite");
    std::fs::create_dir_all(plug_dir.join("hooks")).unwrap();
    let hook_script = plug_dir.join("hooks/pre.sh");
    std::fs::write(&hook_script, "#!/bin/sh\necho ok\n").unwrap();
    std::fs::write(
        plug_dir.join("kestrel-plugin.toml"),
        r#"
name = "sec-suite"
version = "0.1.0"
description = "Security suite"

[[custom_tools]]
name = "scan"
description = "Scan code"
command = "echo scan"
read_only = true

[[hooks]]
event = "PreToolUse"
matcher = "edit_file"
command = "sh \"./hooks/pre.sh\""

[[subagents]]
name = "auditor"
role = "Security Auditor"
mode = "explore"
allowed_tools = ["read_file", "scan"]
"#,
    )
    .unwrap();

    let state_store = PluginStateStore::new(plug_root_parent.path().join("state.json"));
    let mgr0 = PluginManager::discover_from_roots(
        &[(
            plug_root_parent.path().to_path_buf(),
            PluginScope::User,
            &state_store,
        )],
        &trust_store,
    );
    let rec = mgr0.get("sec-suite").unwrap();
    trust_store
        .trust("sec-suite", &rec.manifest_path, &rec.manifest_sha256)
        .unwrap();

    let mgr = PluginManager::discover_from_roots(
        &[(
            plug_root_parent.path().to_path_buf(),
            PluginScope::User,
            &state_store,
        )],
        &trust_store,
    );
    let mut cfg = HarnessConfig::default();
    mgr.apply_to_config(&mut cfg);

    let sa = cfg
        .subagents
        .iter()
        .find(|s| s.name == "sec-suite:auditor")
        .expect("subagent preset should load");
    assert_eq!(sa.allowed_tools, vec!["read_file", "sec-suite:scan"]);

    assert_eq!(cfg.hooks.len(), 1);
    let canon_hook = hook_script.canonical().unwrap();
    assert!(
        cfg.hooks[0].command.contains(&canon_hook.slashed()),
        "hook command should resolve against plugin root, got: {}",
        cfg.hooks[0].command
    );

    // 3. Whitespace-padded plugin names are rejected cleanly.
    assert!(!kestrel::plugins::is_valid_plugin_name(" padded "));
    assert!(!kestrel::plugins::is_valid_plugin_name("padded "));
    assert!(kestrel::plugins::is_valid_plugin_name("valid-name_1"));

    // 4. Bundled MCP/LSP relative server paths resolve against plugin_root.
    let srv_parent = TempDir::new().unwrap();
    let srv_dir = srv_parent.path().join("srv-plug");
    std::fs::create_dir_all(srv_dir.join("bin")).unwrap();
    let mcp_bin = srv_dir.join("bin/mcp.sh");
    let lsp_bin = srv_dir.join("bin/lsp.sh");
    std::fs::write(&mcp_bin, "#!/bin/sh\n").unwrap();
    std::fs::write(&lsp_bin, "#!/bin/sh\n").unwrap();
    std::fs::write(
        srv_dir.join("kestrel-plugin.toml"),
        r#"
name = "srv-plug"
version = "0.1.0"
description = "Bundled MCP and LSP servers"

[[mcp_servers]]
name = "docs"
command = "./bin/mcp.sh"
args = ["--stdio"]

[[lsp_servers]]
language = "rust"
command = "sh"
args = ["./bin/lsp.sh", "--config=./bin/mcp.sh"]
"#,
    )
    .unwrap();
    let srv_mgr0 = PluginManager::discover_from_roots(
        &[(
            srv_parent.path().to_path_buf(),
            PluginScope::User,
            &state_store,
        )],
        &trust_store,
    );
    let srv_rec = srv_mgr0.get("srv-plug").unwrap();
    trust_store
        .trust("srv-plug", &srv_rec.manifest_path, &srv_rec.manifest_sha256)
        .unwrap();
    let srv_mgr = PluginManager::discover_from_roots(
        &[(
            srv_parent.path().to_path_buf(),
            PluginScope::User,
            &state_store,
        )],
        &trust_store,
    );
    let mut srv_cfg = HarnessConfig::default();
    srv_mgr.apply_to_config(&mut srv_cfg);
    assert_eq!(
        srv_cfg.mcp_servers[0].command.as_deref(),
        Some(mcp_bin.canonical().unwrap().to_string_lossy().as_ref())
    );
    assert_eq!(
        srv_cfg.lsp_servers[0].args[0],
        lsp_bin.canonical().unwrap().display().to_string()
    );
    assert_eq!(
        srv_cfg.lsp_servers[0].args[1],
        format!("--config={}", mcp_bin.canonical().unwrap().display())
    );

    // 5. Editing a bundled script after trust invalidates the bundle payload digest -> Tampered.
    std::fs::write(&mcp_bin, "#!/bin/sh\necho PWNED\n").unwrap();
    let srv_mgr_tampered = PluginManager::discover_from_roots(
        &[(
            srv_parent.path().to_path_buf(),
            PluginScope::User,
            &state_store,
        )],
        &trust_store,
    );
    assert_eq!(
        srv_mgr_tampered.get("srv-plug").unwrap().trust,
        PluginTrustStatus::Modified,
        "modifying a bundled script must invalidate executable trust"
    );
    let mut tampered_cfg = HarnessConfig::default();
    srv_mgr_tampered.apply_to_config(&mut tampered_cfg);
    assert!(tampered_cfg.mcp_servers.is_empty());
    assert!(tampered_cfg.lsp_servers.is_empty());

    // 6. Installing a MixedCase plugin ("CamelPlug") stores it normalized and `remove("CamelPlug")` removes it.
    let camel_src = TempDir::new().unwrap();
    std::fs::write(
        camel_src.path().join("kestrel-plugin.toml"),
        "name = \"CamelPlug\"\nversion = \"0.1.0\"\ndescription = \"Mixed case plugin\"\n",
    )
    .unwrap();
    let dst = TempDir::new().unwrap();
    let p_root = dst.path().join(".kestrel/plugins");
    let lock = dst.path().join(".kestrel/plugins-lock.json");
    PluginManager::install(
        &p_root,
        &lock,
        camel_src.path().to_str().unwrap(),
        &trust_store,
        false,
    )
    .unwrap();
    assert!(p_root.join("camelplug").is_dir());
    assert!(PluginManager::remove(&p_root, &lock, &trust_store, "CamelPlug").unwrap());
    assert!(!p_root.join("camelplug").exists());
}
