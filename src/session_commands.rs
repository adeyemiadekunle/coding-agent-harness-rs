//! The `/commands` that work the same in the terminal app and in `kestrel repl`.

use crate::agent::AgentHarness;
use crate::checkpoint::CheckpointManager;
use crate::config::{usd, HarnessConfig, ModelProfile};
use crate::llm::capabilities::ModelSpec;
use crate::llm::types::TokenUsage;
use crate::memory::MemoryStore;
use crate::policy::{visible, PermissionMode};
use crate::session::PlanStep;
use crate::tasks::BackgroundTaskManager;
use crate::tools::memory_tools::{place, shown};
use crate::turn::TurnControl;
use anyhow::Result;
use std::sync::{Arc, Mutex};

/// The numbers that a turn changes, as of its last step.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Usage {
    pub tokens: TokenUsage,
    pub cost_usd: f64,
    pub max_cost_usd: Option<f64>,
    pub context: usize,
    pub window: usize,
    pub compact_at: usize,
}

impl Usage {
    fn text(&self) -> String {
        let used = &self.tokens;
        let cached = match used.input_tokens {
            0 => String::new(),
            all => format!(" ({}% of in)", 100 * used.cached_tokens / all),
        };
        let limit = self.max_cost_usd.map(|limit| format!(" of {}", usd(limit)));
        let limit = limit.unwrap_or_default();
        format!(
            "Session usage: in={}, out={}, reasoning={}, cached={}{cached}, cost=${:.4}{limit}, context={}/{} (compacts at {})",
            used.input_tokens,
            used.output_tokens,
            used.reasoning_tokens,
            used.cached_tokens,
            self.cost_usd,
            self.context,
            self.window,
            self.compact_at
        )
    }
}

/// What can be looked at while a turn runs on another thread, which has the agent itself.
#[derive(Clone)]
pub(crate) struct Watch {
    plan: Arc<Mutex<Vec<PlanStep>>>,
    checkpoints: Arc<CheckpointManager>,
    pub tasks: Arc<BackgroundTaskManager>,
    usage: Arc<Mutex<Usage>>,
    control: TurnControl,
    memory: Arc<MemoryStore>,
}

impl Watch {
    pub fn new(harness: &AgentHarness) -> Self {
        Self {
            plan: harness.plan.clone(),
            checkpoints: harness.checkpoints.clone(),
            tasks: harness.tasks.clone(),
            usage: harness.usage_now.clone(),
            control: harness.control.clone(),
            memory: harness.memory.clone(),
        }
    }

    pub fn usage(&self) -> Usage {
        *self.usage.lock().unwrap()
    }

    /// Runs a command that needs no more than this. `None` if it is another one.
    pub fn run(&self, command: &str, arg: &str) -> Option<Result<String>> {
        Some(match command {
            "/plan" => Ok(plan(&self.plan.lock().unwrap())),
            "/diff" => Ok(changes(&self.checkpoints)),
            "/tokens" => Ok(self.usage().text()),
            "/tasks" => tasks(&self.tasks, arg),
            "/memory" => memory(&self.memory, arg),
            "/mode" => Ok(match mode_named(arg) {
                Some(mode) => {
                    self.control.set_mode(mode);
                    format!(
                        "Permission mode is {} from the next step on. What runs now is not changed; /stop ends it.",
                        mode.as_str()
                    )
                }
                None => MODE_USAGE.into(),
            }),
            _ => return None,
        })
    }
}

/// Lists the background tasks with their last lines, or stops one.
fn tasks(tasks: &BackgroundTaskManager, arg: &str) -> Result<String> {
    let mut all = tasks.list();
    all.sort_by(|a, b| (a.started_at, &a.id).cmp(&(b.started_at, &b.id)));
    let mut words = arg.split_whitespace();
    match (words.next(), words.next()) {
        (None, _) => {}
        (Some("stop"), Some(which)) => {
            let number = which.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
            let id = match number {
                Some(number) => all.get(number).map(|task| task.id.clone()),
                None => Some(which.to_string()),
            };
            let id = id.ok_or_else(|| anyhow::anyhow!("there is no task with number {which}"))?;
            let stopped = tasks.stop(&id)?;
            return Ok(format!("Stopped: {}", visible(&stopped.command)));
        }
        _ => return Ok("Usage: /tasks, or /tasks stop <number>".into()),
    }
    if all.is_empty() {
        return Ok("There are no background tasks.".into());
    }
    let mut lines = Vec::new();
    for (n, task) in all.iter().enumerate() {
        let state = match task.exit_code {
            Some(code) => format!("{}, exit code {code}", task.state.as_str()),
            None => task.state.as_str().to_string(),
        };
        lines.push(format!("  {}. [{state}] {}", n + 1, visible(&task.command)));
        let last = tasks.glance(&task.id, 3);
        lines.extend(last.lines().map(|line| format!("       {}", visible(line))));
    }
    lines.push("Stop one with /tasks stop <number>.".into());
    Ok(lines.join("\n"))
}

/// Lists what is remembered between sessions, or deletes some of it.
pub(crate) fn memory(store: &MemoryStore, arg: &str) -> Result<String> {
    let all = store.list(None);
    let mut words = arg.split_whitespace();
    match (words.next(), words.next(), words.next()) {
        (None, ..) => {}
        (Some("delete"), Some(which), None) => {
            let number = which.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
            let entry = number.and_then(|number| all.get(number));
            let entry =
                entry.ok_or_else(|| anyhow::anyhow!("there is no memory with number {which}"))?;
            store.delete(&entry.id, Some(entry.scope))?;
            return Ok(format!(
                "No longer remembered for {}: {}",
                place(entry.scope),
                shown(&entry.content)
            ));
        }
        _ => return Ok("Usage: /memory, or /memory delete <number>".into()),
    }
    if all.is_empty() {
        return Ok("Nothing is remembered yet. Tell Kestrel what to remember.".into());
    }
    let lines = all.iter().enumerate().map(|(n, entry)| {
        let (place, text) = (place(entry.scope), shown(&entry.content));
        format!("  {}. [{place}] {text}", n + 1)
    });
    let mut lines: Vec<String> = lines.collect();
    lines.push("Delete one with /memory delete <number>.".into());
    Ok(lines.join("\n"))
}

/// Runs a command and returns what to tell the user. `None` if the command is not one of these.
pub(crate) fn run(
    command: &str,
    arg: &str,
    harness: &mut AgentHarness,
    config: &mut HarnessConfig,
) -> Option<Result<String>> {
    let sub = arg.split_whitespace().next();
    Some(match command {
        "/plan" | "/diff" | "/tokens" | "/tasks" | "/memory" => {
            harness.note_usage();
            return Watch::new(harness).run(command, arg);
        }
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
        "/limit" => limit(harness, arg),
        "/thinking" => thinking(harness, arg),
        "/models" if sub == Some("add") => add_model(harness, config, arg),
        "/models" if sub == Some("remove") => remove_model(harness, config, arg),
        _ => return None,
    })
}

fn plan(plan: &[PlanStep]) -> String {
    if plan.is_empty() {
        return "There is no plan at the moment.".into();
    }
    let steps = plan.iter().enumerate();
    let steps = steps.map(|(i, step)| format!("  {}. [{}] {}", i + 1, step.status, step.title));
    steps.collect::<Vec<_>>().join("\n")
}

fn changes(checkpoints: &CheckpointManager) -> String {
    match checkpoints.changes_of_last_turn() {
        changes if changes.is_empty() => "The last turn changed no files.".into(),
        changes => visible(&changes.join("\n\n")),
    }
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

fn undo(harness: &mut AgentHarness) -> Result<String> {
    let undone = harness.undo()?;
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

fn redo(harness: &mut AgentHarness) -> Result<String> {
    let files = harness.redo()?;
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

const MODE_USAGE: &str = "Usage: /mode <read-only|workspace-write|interactive>";

fn mode_named(name: &str) -> Option<PermissionMode> {
    match name {
        "read-only" => Some(PermissionMode::ReadOnly),
        "workspace-write" | "workspace" => Some(PermissionMode::WorkspaceWrite),
        "interactive" => Some(PermissionMode::Interactive),
        _ => None,
    }
}

fn set_mode(harness: &mut AgentHarness, arg: &str) -> String {
    let Some(mode) = mode_named(arg) else {
        return MODE_USAGE.into();
    };
    harness.set_permission_mode(mode);
    format!("Permission mode set to {}", mode.as_str())
}

/// Shows or changes what this session may cost.
pub(crate) fn limit(harness: &mut AgentHarness, arg: &str) -> Result<String> {
    match arg {
        "" => {}
        "off" => harness.config.max_cost_usd = None,
        amount => {
            let amount = crate::config::parse_usd(amount).map_err(anyhow::Error::msg)?;
            harness.config.max_cost_usd = Some(amount);
        }
    }
    let spent = harness.session.total_cost_usd;
    Ok(match harness.config.max_cost_usd {
        Some(limit) => format!(
            "This session has cost ${spent:.4} and stops at {}. Change that with /limit <dollars> or /limit off.",
            usd(limit)
        ),
        None => format!(
            "This session has cost ${spent:.4} and has no spending limit. Set one with /limit <dollars>."
        ),
    })
}

/// Shows or changes how much the model thinks in this session.
pub(crate) fn thinking(harness: &mut AgentHarness, arg: &str) -> Result<String> {
    match arg {
        "" => {}
        "default" => harness.set_thinking_level(None),
        level => {
            let level = level.parse().map_err(|why| {
                anyhow::anyhow!("There is no level `{}`: {why}, or default.", visible(level))
            })?;
            harness.set_thinking_level(Some(level));
        }
    }
    let model = harness.client.spec.canonical_id();
    let now = harness.thinking_level().map(|(wanted, got)| {
        let unlike = harness.thinking_note();
        unlike.unwrap_or_else(|| format!("{model} thinks at the level {}.", got.unwrap_or(wanted)))
    });
    let now = now.unwrap_or_else(|| format!("{model} thinks as much as its company has set."));
    let levels = harness.client.thinking_levels();
    if levels.is_empty() {
        return Ok(now);
    }
    let levels: Vec<&str> = levels.iter().map(|level| level.as_str()).collect();
    Ok(format!(
        "{now} Change that for this session with /thinking <level>: {}, or default for what your \
         settings say.",
        levels.join(", ")
    ))
}

fn add_model(harness: &mut AgentHarness, config: &mut HarnessConfig, arg: &str) -> Result<String> {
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
    harness.set_profiles(config);
    let (spec, path) = (spec.canonical_id(), path.display());
    Ok(format!(
        "Added custom model `{alias}` -> `{spec}` (saved to {path})"
    ))
}

fn remove_model(
    harness: &mut AgentHarness,
    config: &mut HarnessConfig,
    arg: &str,
) -> Result<String> {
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
    harness.set_profiles(config);
    Ok(format!("Removed custom model `{alias}`."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryScope;

    #[test]
    fn memories_can_be_listed_and_deleted() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = |name: &str| dir.path().join(name);
        let store = MemoryStore::with_paths(path("a.json"), Some(path("b.json")));
        assert!(memory(&store, "").unwrap().starts_with("Nothing"));
        let save = |text: &str, scope, importance| {
            store
                .save(text, None, Vec::new(), scope, importance)
                .unwrap();
        };
        save("Tests need\nDocker", MemoryScope::Workspace, 2);
        save("Be brief", MemoryScope::Global, 5);
        assert_eq!(
            memory(&store, "").unwrap(),
            "  1. [all projects] Be brief\n  2. [this project] Tests need Docker\n\
             Delete one with /memory delete <number>."
        );
        for wrong in ["delete 0", "delete 3", "delete x"] {
            assert!(memory(&store, wrong).is_err(), "{wrong}");
        }
        for wrong in ["delete", "delete 1 2", "clear"] {
            assert!(memory(&store, wrong).unwrap().starts_with("Usage"));
        }
        assert_eq!(
            memory(&store, "delete 1").unwrap(),
            "No longer remembered for all projects: Be brief"
        );
        let left = store.list(None);
        assert!(left.len() == 1 && left[0].scope == MemoryScope::Workspace);
    }
}
