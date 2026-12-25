//! The `/commands` that work the same in the terminal app and in `kestrel repl`.

use crate::agent::AgentHarness;
use crate::config::{HarnessConfig, ModelProfile};
use crate::llm::capabilities::ModelSpec;
use crate::policy::{visible, PermissionMode};
use anyhow::Result;

/// Runs a command and returns what to tell the user. `None` if the command is not one of these.
pub(crate) fn run(
    command: &str,
    arg: &str,
    harness: &mut AgentHarness,
    config: &mut HarnessConfig,
) -> Option<Result<String>> {
    let sub = arg.split_whitespace().next();
    Some(match command {
        "/plan" => Ok(plan(harness)),
        "/diff" => Ok(changes(harness)),
        "/tokens" => Ok(usage(harness)),
        "/skills" => Ok(skills(harness)),
        "/plugins" => Ok(plugins(harness)),
        "/save" => harness.session.save().map(|path| {
            let id = &harness.session.id;
            format!("Saved session {id} in {}", path.display())
        }),
        "/sessions" => sessions(harness),
        "/undo" => undo(harness),
        "/redo" => redo(harness),
        "/mode" => Ok(set_mode(harness, arg)),
        "/models" if sub == Some("add") => add_model(harness, config, arg),
        "/models" if sub == Some("remove") => remove_model(harness, config, arg),
        _ => return None,
    })
}

fn plan(harness: &AgentHarness) -> String {
    let plan = harness.plan.lock().unwrap();
    if plan.is_empty() {
        return "There is no plan at the moment.".into();
    }
    let steps = plan.iter().enumerate();
    let steps = steps.map(|(i, step)| format!("  {}. [{}] {}", i + 1, step.status, step.title));
    steps.collect::<Vec<_>>().join("\n")
}

fn changes(harness: &AgentHarness) -> String {
    match harness.checkpoints.changes_of_last_turn() {
        changes if changes.is_empty() => "The last turn changed no files.".into(),
        changes => visible(&changes.join("\n\n")),
    }
}

fn usage(harness: &AgentHarness) -> String {
    let used = &harness.session.total_usage;
    format!(
        "Session usage: in={}, out={}, reasoning={}, cached={}, context={}/{} (compacts at {})",
        used.input_tokens,
        used.output_tokens,
        used.reasoning_tokens,
        used.cached_tokens,
        harness.context_tokens(),
        harness.client.capabilities.context_window,
        harness.compact_at()
    )
}

fn skills(harness: &AgentHarness) -> String {
    if harness.skills.is_empty() {
        return "No SKILL.md skills discovered.".into();
    }
    let lines = harness.skills.list().into_iter().map(|skill| {
        let (name, source) = (&skill.meta.name, skill.source.label());
        format!("  /{name:<22} [{source}] {}", skill.meta.description)
    });
    lines.collect::<Vec<_>>().join("\n")
}

fn plugins(harness: &AgentHarness) -> String {
    if harness.plugins.is_empty() {
        return "No plugins installed.".into();
    }
    let lines = harness.plugins.list().into_iter().map(|plugin| {
        let state = if plugin.enabled {
            "enabled"
        } else {
            "disabled"
        };
        format!(
            "  {:<22} v{:<8} [{:<9} | {state:<8} | {}] {}",
            plugin.manifest.name,
            plugin.manifest.version,
            plugin.scope.label(),
            plugin.trust.label(),
            plugin.manifest.description
        )
    });
    lines.collect::<Vec<_>>().join("\n")
}

fn sessions(harness: &AgentHarness) -> Result<String> {
    let list = crate::session::session_list(&harness.policy.workspace_root)?;
    Ok(match list {
        Some(list) => {
            format!("Sessions of this project:\n{list}\nGo on with one: /resume <number>")
        }
        None => "There are no earlier sessions in this project.".into(),
    })
}

fn undo(harness: &AgentHarness) -> Result<String> {
    let undone = harness.checkpoints.undo()?;
    if undone.restored.is_empty() {
        return Ok("Nothing to undo.".into());
    }
    let note = undone.note().map(|note| format!("\n{note}"));
    Ok(format!(
        "Reverted {}{}",
        list_files(&undone.restored),
        note.unwrap_or_default()
    ))
}

fn redo(harness: &AgentHarness) -> Result<String> {
    let files = harness.checkpoints.redo()?;
    Ok(if files.is_empty() {
        "Nothing to redo.".into()
    } else {
        format!("Brought back {}", list_files(&files))
    })
}

fn list_files(files: &[std::path::PathBuf]) -> String {
    let names = files.iter().map(|path| format!("\n  {}", path.display()));
    format!("{} file(s):{}", files.len(), names.collect::<String>())
}

fn set_mode(harness: &mut AgentHarness, arg: &str) -> String {
    let mode = match arg {
        "read-only" => PermissionMode::ReadOnly,
        "workspace-write" | "workspace" => PermissionMode::WorkspaceWrite,
        "interactive" => PermissionMode::Interactive,
        _ => return "Usage: /mode <read-only|workspace-write|interactive>".into(),
    };
    harness.set_permission_mode(mode);
    format!("Permission mode set to {}", mode.as_str())
}

fn add_model(harness: &AgentHarness, config: &mut HarnessConfig, arg: &str) -> Result<String> {
    let mut words = arg.split_whitespace().skip(1);
    let (Some(alias), Some(spec)) = (words.next(), words.next()) else {
        return Ok("Usage: /models add <alias> <provider/model> [base_url]".into());
    };
    let spec = ModelSpec::parse(spec);
    let profile = ModelProfile {
        provider: Some(spec.provider.as_str().to_string()),
        model: Some(spec.model.clone()),
        base_url: words.next().map(ToString::to_string),
        ..Default::default()
    };
    let path = HarnessConfig::default_user_config_path(&harness.policy.canonical_root, false);
    HarnessConfig::add_custom_model(&path, alias, profile.clone())?;
    config.profiles.insert(alias.to_string(), profile);
    let (spec, path) = (spec.canonical_id(), path.display());
    Ok(format!(
        "Added custom model `{alias}` -> `{spec}` (saved to {path})"
    ))
}

fn remove_model(harness: &AgentHarness, config: &mut HarnessConfig, arg: &str) -> Result<String> {
    let Some(alias) = arg.split_whitespace().nth(1) else {
        return Ok("Usage: /models remove <alias>".into());
    };
    let root = &harness.policy.canonical_root;
    let mut removed = false;
    for in_project in [false, true] {
        for path in HarnessConfig::user_config_removal_paths(root, in_project) {
            removed |= crate::trust::preserving_trust(root, || {
                HarnessConfig::remove_custom_model(&path, alias)
            })?;
        }
    }
    if !removed {
        return Ok(format!("Custom model `{alias}` not found."));
    }
    config.profiles.remove(alias);
    Ok(format!("Removed custom model `{alias}`."))
}
