use kestrel::commands::{CommandRegistry, CommandSource};
use kestrel::skills::{SkillManager, SkillSource};
use tempfile::TempDir;

#[test]
fn builtin_starter_commands_and_workspace_overrides_with_argument_expansion() {
    let ws = TempDir::new().unwrap();
    let plugin_cmds = ws.path().join("plugin_cmds");
    std::fs::create_dir_all(ws.path().join(".kestrel/commands")).unwrap();
    std::fs::create_dir_all(&plugin_cmds).unwrap();

    // Workspace overrides built-in `/review`.
    std::fs::write(
        ws.path().join(".kestrel/commands/review.md"),
        "---\ndescription: Custom workspace review\n---\nWorkspace review for $ARGUMENTS (focus: $1)\n",
    )
    .unwrap();
    // Plugin provides `/ship` (accessible as both `/ops:ship` and `/ship`).
    std::fs::write(
        plugin_cmds.join("ship.md"),
        "---\ndescription: Ship release checklist\n---\nShip target: $ARGUMENTS\n",
    )
    .unwrap();

    let reg = CommandRegistry::discover(ws.path(), &[(plugin_cmds, "ops".into())]);
    let skills = SkillManager::empty();

    // All 4 built-in starters present (`/review` overridden by workspace, `/fix`/`/test`/`/refactor` built-in).
    assert_eq!(reg.get("review").unwrap().source, CommandSource::Workspace);
    assert_eq!(reg.get("fix").unwrap().source, CommandSource::Builtin);
    assert_eq!(reg.get("test").unwrap().source, CommandSource::Builtin);
    assert_eq!(reg.get("refactor").unwrap().source, CommandSource::Builtin);

    let (name, expanded) = reg
        .expand_slash_input("/review src/lib.rs auth", &skills)
        .unwrap();
    assert_eq!(name, "review");
    assert!(expanded.contains("Workspace review for src/lib.rs auth (focus: src/lib.rs)"));

    let (ns_name, ns_exp) = reg.expand_slash_input("/ops:ship v0.7.0", &skills).unwrap();
    assert_eq!(ns_name, "ops:ship");
    assert!(ns_exp.contains("Ship target: v0.7.0"));

    // Fallback to `/<skill>` when no command matches.
    let sk_dir = ws.path().join(".kestrel/skills/perf-check");
    std::fs::create_dir_all(&sk_dir).unwrap();
    std::fs::write(
        sk_dir.join("SKILL.md"),
        "---\nname: perf-check\ndescription: Profile allocations\n---\nRun flamegraph.\n",
    )
    .unwrap();
    let skills_loaded = SkillManager::discover_from_roots(&[(
        ws.path().join(".kestrel/skills"),
        SkillSource::WorkspaceKestrel,
    )]);
    let (sk_name, sk_prompt) = reg
        .expand_slash_input("/perf-check src/vm.rs", &skills_loaded)
        .unwrap();
    assert_eq!(sk_name, "perf-check");
    assert!(sk_prompt.contains("Run flamegraph."));
    assert!(sk_prompt.contains("User request: src/vm.rs"));
}
