use crate::paths::PathExt;
use crate::skills::SkillManager;
use kestrel_core::skills::parse_skill_markdown;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Origin of a discovered slash command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandSource {
    Workspace,
    Plugin(String),
    User,
    Builtin,
}

impl CommandSource {
    pub fn label(&self) -> String {
        match self {
            Self::Workspace => "workspace".into(),
            Self::Plugin(name) => format!("plugin:{name}"),
            Self::User => "user".into(),
            Self::Builtin => "built-in".into(),
        }
    }
}

/// Custom or built-in Markdown slash command (`/<name> [arguments]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
    pub template: String,
    pub source: CommandSource,
    pub path: Option<PathBuf>,
}

/// Registry of slash commands discovered across workspace `.kestrel/commands/`,
/// enabled plugins' `commands/`, user `~/.config/kestrel/commands/`, and the
/// 4 overridable built-in starter commands (`/review`, `/fix`, `/test`, `/refactor`).
#[derive(Debug, Clone, Default)]
pub struct CommandRegistry {
    commands: BTreeMap<String, SlashCommand>,
}

impl CommandRegistry {
    /// Discovers commands in precedence order:
    /// 1. `<workspace>/.kestrel/commands/*.md`
    /// 2. Enabled plugin command directories (`<plugin>:<name>` + short `<name>` if free)
    /// 3. `~/.config/kestrel/commands/*.md`
    /// 4. Built-in starter commands (`/review`, `/fix`, `/test`, `/refactor`)
    pub fn discover(workspace_root: &Path, plugin_command_dirs: &[(PathBuf, String)]) -> Self {
        let mut commands: BTreeMap<String, SlashCommand> = BTreeMap::new();

        // 1. Workspace commands (highest precedence — overrides everything including built-ins).
        Self::load_dir(
            &workspace_root.join(".kestrel").join("commands"),
            CommandSource::Workspace,
            None,
            &mut commands,
        );

        // 2. Enabled plugin commands (namespaced `<plugin>:<cmd>` + short alias if free).
        for (dir, plugin_name) in plugin_command_dirs {
            Self::load_dir(
                dir,
                CommandSource::Plugin(plugin_name.clone()),
                Some(plugin_name.as_str()),
                &mut commands,
            );
        }

        // 3. User-level commands.
        if let Some(conf) = dirs::config_dir() {
            Self::load_dir(
                &conf.join("kestrel").join("commands"),
                CommandSource::User,
                None,
                &mut commands,
            );
        }

        // 4. Built-in overridable starter commands.
        for starter in builtin_starter_commands() {
            let key = starter.name.to_ascii_lowercase();
            commands.entry(key).or_insert(starter);
        }

        Self { commands }
    }

    fn load_dir(
        dir: &Path,
        source: CommandSource,
        plugin_prefix: Option<&str>,
        out: &mut BTreeMap<String, SlashCommand>,
    ) {
        if !dir.is_dir() {
            return;
        }
        let Ok(root_canon) = dir.canonical() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(&root_canon) else {
            return;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            })
            .collect();
        files.sort();

        for file in files {
            let Ok(file_canon) = file.canonical() else {
                continue;
            };
            if !file_canon.starts_with(&root_canon) {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&file_canon) else {
                continue;
            };
            let stem = file_canon
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .trim();
            if stem.is_empty() {
                continue;
            }
            let parsed = parse_skill_markdown(&raw, stem);
            let base_name = parsed
                .frontmatter
                .name
                .trim()
                .trim_start_matches('/')
                .to_string();
            if base_name.is_empty() {
                continue;
            }
            let desc = parsed.frontmatter.description;
            let template = parsed.body;

            if let Some(prefix) = plugin_prefix {
                let ns_name = format!("{prefix}:{base_name}");
                let ns_key = ns_name.to_ascii_lowercase();
                out.entry(ns_key).or_insert_with(|| SlashCommand {
                    name: ns_name,
                    description: desc.clone(),
                    template: template.clone(),
                    source: source.clone(),
                    path: Some(file_canon.clone()),
                });
            }

            let short_key = base_name.to_ascii_lowercase();
            out.entry(short_key).or_insert_with(|| SlashCommand {
                name: base_name,
                description: desc,
                template,
                source: source.clone(),
                path: Some(file_canon),
            });
        }
    }

    pub fn list(&self) -> Vec<&SlashCommand> {
        self.commands.values().collect()
    }

    pub fn get(&self, name: &str) -> Option<&SlashCommand> {
        let key = name.trim().trim_start_matches('/').to_ascii_lowercase();
        self.commands.get(&key)
    }

    /// Expands a slash input (`/<cmd> [args]`) against registered commands first, then falls back
    /// to discovered skills (`/<skill> [args]`). Returns `Some((resolved_name, expanded_prompt))`.
    pub fn expand_slash_input(
        &self,
        input: &str,
        skills: &SkillManager,
    ) -> Option<(String, String)> {
        let trimmed = input.trim();
        let rest = trimmed.strip_prefix('/')?;
        let mut parts = rest.splitn(2, char::is_whitespace);
        let name = parts.next()?.trim();
        if name.is_empty() {
            return None;
        }
        let args = parts.next().unwrap_or("").trim();

        if let Some(cmd) = self.get(name) {
            return Some((cmd.name.clone(), expand_template(&cmd.template, args)));
        }
        if let Some(skill) = skills.get(name) {
            let request = if args.is_empty() {
                format!(
                    "Apply the `{}` skill to the current workspace.",
                    skill.meta.name
                )
            } else {
                format!("User request: {args}")
            };
            if skill.remote.is_some() {
                // `skill_load` asks the user before it lets the server's text in.
                let name = &skill.meta.name;
                let prompt = format!("Load the skill `{name}` with `skill_load`. {request}");
                return Some((name.clone(), prompt));
            }
            let prompt = format!(
                "<active_skill name=\"{}\" source=\"{}\">\n{}{}\n</active_skill>\n\n{request}",
                skill.meta.name,
                skill.source.label(),
                skills.details(skill),
                skill.body
            );
            return Some((skill.meta.name.clone(), prompt));
        }
        None
    }
}

/// Expands `$ARGUMENTS` and positional `$1`, `$2`, ... placeholders inside a command template
/// using a single-pass token scanner (so `$10` is never corrupted by `$1` and expanded values
/// are never re-scanned). If no placeholder is matched and `args` is non-empty, appends
/// `User request: <args>`.
pub fn expand_template(template: &str, args: &str) -> String {
    let positional: Vec<&str> = args.split_whitespace().collect();
    let bytes = template.as_bytes();
    let mut rendered = String::with_capacity(template.len() + args.len());
    let mut used_placeholder = false;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'$' {
            let rest = &template[i + 1..];
            if rest.starts_with("ARGUMENTS") {
                let after = i + 1 + "ARGUMENTS".len();
                let is_boundary = after >= bytes.len()
                    || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
                if is_boundary {
                    rendered.push_str(args);
                    used_placeholder = true;
                    i = after;
                    continue;
                }
            }
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 {
                if let Ok(n) = template[i + 1..j].parse::<usize>() {
                    if n >= 1 && n <= positional.len() {
                        rendered.push_str(positional[n - 1]);
                        used_placeholder = true;
                        i = j;
                        continue;
                    }
                }
                // Preserve unmatched multi-digit token (e.g. `$10` when fewer than 10 args) verbatim
                // without letting a shorter prefix like `$1` collide with it.
                rendered.push_str(&template[i..j]);
                i = j;
                continue;
            }
        }
        let ch = template[i..].chars().next().unwrap();
        rendered.push(ch);
        i += ch.len_utf8();
    }

    if !used_placeholder && !args.trim().is_empty() {
        rendered.push_str("\n\nUser request: ");
        rendered.push_str(args.trim());
    }
    rendered
}

/// Returns the 4 built-in overridable starter commands (`/review`, `/fix`, `/test`, `/refactor`).
pub fn builtin_starter_commands() -> Vec<SlashCommand> {
    vec![
        SlashCommand {
            name: "review".into(),
            description: "Review recent changes or target files for bugs, security risks, and test gaps".into(),
            template: "Perform a rigorous code review focusing on correctness, edge cases, concurrency, security, and missing tests.\n\
                       Inspect the relevant files and `git diff` before reporting prioritized findings with exact file paths and line numbers.\n\
                       Target: $ARGUMENTS".into(),
            source: CommandSource::Builtin,
            path: None,
        },
        SlashCommand {
            name: "fix".into(),
            description: "Diagnose a bug or failing test, apply a minimal surgical fix, and verify".into(),
            template: "Diagnose the root cause, apply a minimal surgical fix without unrelated changes, and verify by running the relevant tests and linters.\n\
                       Issue: $ARGUMENTS".into(),
            source: CommandSource::Builtin,
            path: None,
        },
        SlashCommand {
            name: "test".into(),
            description: "Write and run focused unit, edge-case, and regression tests".into(),
            template: "Design and add thorough unit and edge-case tests covering normal behavior, boundary inputs, and error handling, then run the test suite to confirm everything passes.\n\
                       Target: $ARGUMENTS".into(),
            source: CommandSource::Builtin,
            path: None,
        },
        SlashCommand {
            name: "refactor".into(),
            description: "Improve code clarity and structure while keeping behavior unchanged".into(),
            template: "Refactor the target code for clarity, modularity, and maintainability while strictly preserving observable behavior. Run tests and diagnostics to verify zero regressions.\n\
                       Target: $ARGUMENTS".into(),
            source: CommandSource::Builtin,
            path: None,
        },
    ]
}
