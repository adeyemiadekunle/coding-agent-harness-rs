//! The `/commands` that work the same in the terminal app and in `kestrel repl`.

use crate::agent::AgentHarness;
use crate::checkpoint::CheckpointManager;
use crate::config::{usd, HarnessConfig, ModelProfile};
use crate::context::ContextPart;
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
#[derive(Debug, Default, Clone)]
pub(crate) struct Usage {
    pub tokens: TokenUsage,
    pub cost_usd: f64,
    pub max_cost_usd: Option<f64>,
    pub context: usize,
    pub window: usize,
    pub compact_at: usize,
    pub parts: Vec<ContextPart>,
}

impl Usage {
    pub fn text(&self) -> String {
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
        ) + &filled(&self.parts)
    }
}

/// What fills the context, as a table.
fn filled(parts: &[ContextPart]) -> String {
    let all: usize = parts.iter().map(|part| part.tokens).sum();
    if all == 0 {
        return String::new();
    }
    let lines = parts.iter().map(|part| {
        let share = (100.0 * part.tokens as f64 / all as f64).round();
        format!("\n  {:<24} {:>9} {share:>3}%", part.name, part.tokens)
    });
    format!(
        "\nWhat fills the context, in tokens (estimated):{}",
        lines.collect::<String>()
    )
}

/// The subagents that are set up, and what each may do.
pub(crate) fn agents(harness: &AgentHarness) -> String {
    let all = &harness.subagent_presets;
    if all.is_empty() {
        return "No subagents are set up. Write one as a Markdown file in .kestrel/agents.".into();
    }
    let root = &harness.policy.canonical_root;
    let lines = all.iter().map(|agent| {
        let about = agent.description.as_deref().or(agent.role.as_deref());
        let what = match agent.mode.eq_ignore_ascii_case("explore") {
            true => "only reads",
            false => "can change files",
        };
        let file = agent.file.as_deref();
        let from = file.map(|file| file.strip_prefix(root).unwrap_or(file).display());
        let from = from.map_or(String::new(), |from| format!(", {from}"));
        visible(&format!(
            "  {:<22} [{what}{from}] {}",
            agent.name,
            about.unwrap_or_default()
        ))
    });
    lines.collect::<Vec<_>>().join("\n")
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
        self.usage.lock().unwrap().clone()
    }

    /// Runs a command that needs no more than this. `None` if it is another one.
    pub fn run(&self, command: &str, arg: &str) -> Option<Result<String>> {
        Some(match command {
            "/plan" => Ok(plan(&self.plan.lock().unwrap())),
            "/diff" => Ok(changes(&self.checkpoints)),
            "/tokens" => Ok(self.usage().text()),
            "/usage" => crate::usage::command(arg),
            "/tasks" => tasks(&self.tasks, arg),
            "/memory" => memory(&self.memory, arg),
            "/mode" => Ok(match mode_named(arg) {
                Some(mode) => {
                    if let Err(why) = allowed(mode) {
                        return Some(Ok(why));
                    }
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
        "/plan" | "/diff" | "/tokens" | "/usage" | "/tasks" | "/memory" => {
            harness.note_usage();
            return Watch::new(harness).run(command, arg);
        }
        "/skills" => Ok(skills(harness)),
        "/plugins" => Ok(plugins(harness)),
        "/agents" => Ok(agents(harness)),
        "/save" => harness.session.save().map(|path| {
            let id = &harness.session.id;
            format!("Saved session {id} in {}", path.display())
        }),
        "/sessions" => sessions(harness, arg),
        "/rewind" => rewind(harness, arg).map(|(said, text)| match text {
            Some(text) => format!("{said}\nThe message was:\n{}", visible(&text)),
            None => said,
        }),
        "/fork" => fork(harness),
        "/rename" => rename(harness, arg),
        "/export" => export(harness, arg),
        "/undo" => undo(harness),
        "/redo" => redo(harness),
        "/mode" => Ok(set_mode(harness, arg)),
        "/limit" => limit(harness, arg),
        "/add-dir" => add_folder(harness, arg),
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

fn sessions(harness: &AgentHarness, words: &str) -> Result<String> {
    let root = &harness.policy.workspace_root;
    if !words.is_empty() {
        let found = crate::session::search_list(root, words)?;
        return Ok(match found {
            Some(list) => format!("{list}\nGo on with one: /resume <number>"),
            None => format!("No session of this project has: {}", visible(words)),
        });
    }
    let list = crate::session::session_list(root)?;
    Ok(match list {
        Some(list) => {
            format!("Sessions of this project:\n{list}\nGo on with one: /resume <number>")
        }
        None => "There are no earlier sessions in this project.".into(),
    })
}

/// Lists the messages that the conversation can go back to, or goes back to one. Then it also
/// returns that message.
pub(crate) fn rewind(harness: &mut AgentHarness, arg: &str) -> Result<(String, Option<String>)> {
    const USAGE: &str =
        "Go back to before one of them: /rewind <number>. That also takes back what \
                         was done to files since; `/rewind <number> keep-files` leaves them.";
    let mut words = arg.split_whitespace();
    let (number, keep) = (words.next(), words.next());
    let Some(number) = number else {
        let earlier = harness.session.earlier_messages();
        if earlier.is_empty() {
            return Ok(("There is no message to go back to.".into(), None));
        }
        let lines = earlier.iter().take(20).enumerate().map(|(i, message)| {
            let text = message.text.split_whitespace().collect::<Vec<_>>();
            let text = crate::status::fit(&visible(&text.join(" ")), 90);
            format!("{:>3}. {text}\n", i + 1)
        });
        let list: String = lines.collect();
        let more = match earlier.len().saturating_sub(20) {
            0 => String::new(),
            more => format!("     and {more} older\n"),
        };
        let said = format!("Your messages, the last one first:\n{list}{more}{USAGE}");
        return Ok((said, None));
    };
    let keeps = matches!(keep, Some("keep-files"));
    let number = number.parse::<usize>().ok();
    let Some(number) = number.filter(|_| keep.is_none() || keeps) else {
        return Ok((USAGE.into(), None));
    };
    let rewound = harness.rewind(number, keeps)?;
    let mut said = "The conversation is back to before that message.".to_string();
    if !rewound.restored.is_empty() {
        said.push_str(&format!(" Put back {}", list_files(&rewound.restored)));
    }
    if rewound.images > 0 {
        said.push_str(&format!(
            "\nIts {} image(s) have to be attached again.",
            rewound.images
        ));
    }
    for note in &rewound.notes {
        said.push_str(&format!("\nNote: {note}"));
    }
    if rewound.copy.is_some() {
        said.push_str("\nThe conversation as it was is in /sessions, as a copy.");
    }
    Ok((said, Some(rewound.text)))
}

pub(crate) fn fork(harness: &mut AgentHarness) -> Result<String> {
    harness.fork()?;
    Ok(
        "Kept the conversation as it is now as a copy, which /sessions lists. You go on here."
            .into(),
    )
}

pub(crate) fn rename(harness: &mut AgentHarness, name: &str) -> Result<String> {
    if name.is_empty() {
        return Ok(match &harness.session.name {
            Some(name) => format!("This session is called: {name}"),
            None => "This session has no name yet. Give it one: /rename <name>".into(),
        });
    }
    harness.session.rename(name)?;
    let name = harness.session.name.clone().unwrap_or_default();
    // An empty one is saved with its first message.
    if harness.session.has_messages() {
        harness.save_session()?;
    }
    Ok(format!(
        "This session is called {name} now. /resume {name} goes on with it later."
    ))
}

/// Writes the conversation to a file, by default one in the project that is named after it.
pub(crate) fn export(harness: &AgentHarness, file: &str) -> Result<String> {
    if !harness.session.has_messages() {
        anyhow::bail!("there is nothing in this conversation yet");
    }
    let path = crate::session::export_to(&harness.session, &harness.policy.workspace_root, file)?;
    Ok(format!(
        "Wrote the conversation to {}. Read it before you share it: it has what the model read and \
         ran, and Kestrel only hides the keys it knows.",
        path.display()
    ))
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

/// Whether the administrator allows a mode.
fn allowed(mode: PermissionMode) -> std::result::Result<(), String> {
    let rules = crate::managed::rules();
    let what = || format!("the mode {}", mode.as_str());
    let is_allowed = rules.mode(mode) == mode;
    is_allowed
        .then_some(())
        .ok_or_else(|| rules.refuse(&what()))
}

fn set_mode(harness: &mut AgentHarness, arg: &str) -> String {
    let Some(mode) = mode_named(arg) else {
        return MODE_USAGE.into();
    };
    if let Err(why) = allowed(mode) {
        return why;
    }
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
    let wanted = harness.config.max_cost_usd;
    harness.config.max_cost_usd = crate::managed::rules().cost(wanted);
    let most = harness.config.max_cost_usd.filter(|_| !arg.is_empty());
    if let Some(most) = most.filter(|most| wanted.is_none_or(|wanted| wanted > *most)) {
        let why = crate::managed::rules().refuse(&format!("more than {} for a session", usd(most)));
        return Ok(format!("The limit is now {}: {why}", usd(most)));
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

/// Adds a folder to work in, or lists those there are.
pub(crate) fn add_folder(harness: &mut AgentHarness, arg: &str) -> Result<String> {
    let arg = arg.trim();
    if arg.is_empty() {
        let folders = &harness.policy.folders;
        if folders.is_empty() {
            return Ok(
                "Kestrel works only in the project. Add a folder with /add-dir <folder>.".into(),
            );
        }
        let list = folders.iter().map(|dir| format!("\n  {}", dir.display()));
        return Ok(format!(
            "Besides the project, Kestrel works in:{}",
            list.collect::<String>()
        ));
    }
    let quoted = |mark: char| arg.strip_prefix(mark)?.strip_suffix(mark);
    let folder = quoted('"').or_else(|| quoted('\'')).unwrap_or(arg);
    let before = harness.policy.folders.len();
    let real = harness.policy.add_folder(std::path::Path::new(folder))?;
    if harness.policy.folders.len() == before {
        return Ok(format!(
            "Kestrel works in {} already.",
            harness.policy.root_of(&real).unwrap_or(&real).display()
        ));
    }
    Ok(format!(
        "Kestrel now works in {} too, for this session, with the same permissions as in the \
         project. For every session, name it under `folders` in your settings.",
        real.display()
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

/// What `/compact` tells about the size before and after, in tokens.
pub(crate) fn compacted((before, after): (usize, usize)) -> String {
    if after < before {
        format!("The conversation takes {after} tokens now instead of {before}.")
    } else {
        format!("There is nothing to compact yet, as the conversation takes only {after} tokens.")
    }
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
