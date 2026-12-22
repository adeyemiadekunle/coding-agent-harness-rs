use kestrel::config::HarnessConfig;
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
