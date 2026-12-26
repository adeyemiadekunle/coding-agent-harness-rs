use crate::llm::types::ContentPart;
use crate::mcp::{McpClient, McpPromptArg, McpPromptSpec};
use crate::paths::PathExt;
use crate::skills::SkillManager;
use anyhow::{bail, Result};
use kestrel_core::skills::{parse_skill_markdown, split_frontmatter};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Origin of a discovered slash command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CommandSource {
    Workspace,
    Plugin(String),
    Mcp(String),
    User,
    Builtin,
}

impl CommandSource {
    pub fn label(&self) -> String {
        match self {
            Self::Workspace => "workspace".into(),
            Self::Plugin(name) => format!("plugin:{name}"),
            Self::Mcp(name) => format!("mcp:{name}"),
            Self::User => "user".into(),
            Self::Builtin => "built-in".into(),
        }
    }
}

/// Live binding to a remote MCP prompt (`prompts/get`).
#[derive(Clone)]
#[non_exhaustive]
pub struct McpPromptBinding {
    pub client: Arc<McpClient>,
    pub spec: McpPromptSpec,
}

impl std::fmt::Debug for McpPromptBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpPromptBinding")
            .field("server", &self.client.server_name)
            .field("prompt", &self.spec.name)
            .finish()
    }
}

/// Custom, MCP, or built-in Markdown slash command (`/<name> [arguments]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
    pub template: String,
    pub source: CommandSource,
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<McpPromptArg>,
    #[serde(skip)]
    pub mcp_prompt: Option<McpPromptBinding>,
}

/// Registry of slash commands discovered across workspace `.kestrel/commands/`,
/// enabled plugins' `commands/`, user `~/.config/kestrel/commands/`, and the
/// overridable built-in starter commands (`/init`, `/review`, `/fix`, `/test`, `/refactor`).
#[derive(Debug, Clone, Default)]
pub struct CommandRegistry {
    commands: BTreeMap<String, SlashCommand>,
}

impl CommandRegistry {
    /// Discovers commands in precedence order:
    /// 1. `<workspace>/.kestrel/commands/*.md`, then `<workspace>/.claude/commands/**/*.md`
    /// 2. Enabled plugin command directories (`<plugin>:<name>` + short `<name>` if free)
    /// 3. `~/.config/kestrel/commands/*.md`, then `~/.claude/commands/**/*.md`
    /// 4. Built-in starter commands (`/init`, `/review`, `/fix`, `/test`, `/refactor`)
    pub fn discover(workspace_root: &Path, plugin_command_dirs: &[(PathBuf, String)]) -> Self {
        let mut commands: BTreeMap<String, SlashCommand> = BTreeMap::new();

        // 1. Workspace commands (highest precedence — overrides everything including built-ins).
        Self::load_dir(
            &workspace_root.join(".kestrel").join("commands"),
            CommandSource::Workspace,
            None,
            &mut commands,
        );
        Self::load_shared(workspace_root, CommandSource::Workspace, &mut commands);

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

        if let Some(home) = dirs::home_dir() {
            Self::load_shared(&home, CommandSource::User, &mut commands);
        }

        // 4. Built-in overridable starter commands.
        for starter in builtin_starter_commands() {
            let key = starter.name.to_ascii_lowercase();
            commands.entry(key).or_insert(starter);
        }

        Self { commands }
    }

    /// The commands of Claude Code, in the home folder or in a project. A folder in between only
    /// sorts them.
    fn load_shared(place: &Path, source: CommandSource, out: &mut BTreeMap<String, SlashCommand>) {
        for (file, raw) in crate::shared_files::markdown_in(&place.join(".claude/commands")) {
            let (fields, mut template) = split_frontmatter(&raw);
            let name = file.file_stem().and_then(|stem| stem.to_str());
            let name = name
                .unwrap_or_default()
                .trim()
                .replace(char::is_whitespace, "-");
            if name.is_empty() {
                continue;
            }
            let field = |key: &str| {
                let field = fields.iter().find(|field| field.key == key)?;
                (!field.text.is_empty()).then(|| field.text.clone())
            };
            let first = |text: &str| {
                let line = text.lines().map(|l| l.trim_start_matches('#').trim());
                let line = line.filter(|l| !l.is_empty()).take(1).next();
                line.map(|l| l.chars().take(160).collect::<String>())
            };
            let mut description = field("description")
                .or_else(|| first(&template))
                .unwrap_or_default();
            if let Some(hint) = field("argument_hint") {
                description.push_str(&format!(" ({hint})"));
            }
            // Claude Code runs them itself. Here, the model does, as far as it may.
            if template.contains("!`") {
                template.push_str(
                    "\n\n(Text such as !`command` above stands for the output of that command. Run it first.)",
                );
            }
            let key = name.to_ascii_lowercase();
            out.entry(key).or_insert_with(|| SlashCommand {
                name,
                description,
                template,
                source: source.clone(),
                path: Some(file),
                arguments: Vec::new(),
                mcp_prompt: None,
            });
        }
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
                    arguments: Vec::new(),
                    mcp_prompt: None,
                });
            }

            let short_key = base_name.to_ascii_lowercase();
            out.entry(short_key).or_insert_with(|| SlashCommand {
                name: base_name,
                description: desc,
                template,
                source: source.clone(),
                path: Some(file_canon),
                arguments: Vec::new(),
                mcp_prompt: None,
            });
        }
    }

    /// Registers MCP server prompts as `/mcp:<server>:<prompt>` slash commands.
    /// Existing workspace/plugin/user/built-in commands take precedence and are never overwritten.
    pub fn add_mcp_prompts(&mut self, prompts: Vec<(Arc<McpClient>, McpPromptSpec)>) {
        for (client, spec) in prompts {
            let server = client.server_name.trim().to_string();
            let prompt_name = spec.name.trim();
            if server.is_empty() || prompt_name.is_empty() {
                continue;
            }
            // A command ends at the first space.
            let word = |text: &str| -> String {
                let fits = |c: char| !c.is_whitespace() && !c.is_control();
                text.chars()
                    .map(|c| if fits(c) { c } else { '_' })
                    .collect()
            };
            let first = format!("mcp:{}:{}", word(&server), word(prompt_name));
            let taken = |name: &String| {
                let other = self.commands.get(&name.to_ascii_lowercase());
                let other = other.map(|c| c.mcp_prompt.as_ref());
                other.is_some_and(|b| {
                    b.is_none_or(|b| b.client.server_name != server || b.spec.name != spec.name)
                })
            };
            let names = (1..).map(|n| match n {
                1 => first.clone(),
                n => format!("{first}_{n}"),
            });
            let cmd_name = names.into_iter().find(|name| !taken(name)).unwrap();
            let key = cmd_name.to_ascii_lowercase();
            let base_desc = spec
                .description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("MCP server prompt");
            let base_desc: String = base_desc
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let desc = if spec.arguments.is_empty() {
                base_desc
            } else {
                let arg_list: Vec<String> = spec
                    .arguments
                    .iter()
                    .map(|a| {
                        if a.required {
                            a.name.clone()
                        } else {
                            format!("{}?", a.name)
                        }
                    })
                    .collect();
                format!("{base_desc} (args: {})", arg_list.join(", "))
            };
            self.commands.entry(key).or_insert_with(|| SlashCommand {
                name: cmd_name,
                description: desc,
                template: String::new(),
                source: CommandSource::Mcp(server),
                path: None,
                arguments: spec.arguments.clone(),
                mcp_prompt: Some(McpPromptBinding { client, spec }),
            });
        }
    }

    /// Puts these prompts in the place of those that this server had.
    pub fn renew_mcp_prompts(&mut self, client: &Arc<McpClient>, prompts: Vec<McpPromptSpec>) {
        self.commands.retain(|_, command| {
            let prompt = command.mcp_prompt.as_ref();
            !prompt.is_some_and(|prompt| Arc::ptr_eq(&prompt.client, client))
        });
        let prompts = prompts.into_iter();
        self.add_mcp_prompts(prompts.map(|prompt| (client.clone(), prompt)).collect());
    }

    /// Returns all currently registered MCP prompt bindings so they can be preserved across
    /// plugin/command reloads.
    pub fn mcp_prompt_bindings(&self) -> Vec<(Arc<McpClient>, McpPromptSpec)> {
        self.commands
            .values()
            .filter_map(|c| {
                c.mcp_prompt
                    .as_ref()
                    .map(|b| (b.client.clone(), b.spec.clone()))
            })
            .collect()
    }

    pub fn list(&self) -> Vec<&SlashCommand> {
        self.commands.values().collect()
    }

    pub fn get(&self, name: &str) -> Option<&SlashCommand> {
        let key = name.trim().trim_start_matches('/').to_ascii_lowercase();
        self.commands.get(&key)
    }

    /// The command or skill that this input starts, without running anything.
    pub fn find<'a>(&'a self, input: &str, skills: &'a SkillManager) -> Option<&'a str> {
        let name = input.trim().strip_prefix('/')?;
        let name = name.split_whitespace().next()?;
        match self.get(name) {
            Some(command) => Some(&command.name),
            None => skills.get(name).map(|skill| skill.meta.name.as_str()),
        }
    }

    /// Expands a slash input (`/<cmd> [args]`) against registered commands (including MCP
    /// `/mcp:<server>:<prompt>` prompts) first, then falls back to discovered skills.
    /// Returns `Ok(Some((resolved_name, expanded_prompt, extra_parts)))` on match.
    pub fn expand_slash_input_with_parts(
        &self,
        input: &str,
        skills: &SkillManager,
        workspace_root: Option<&Path>,
    ) -> Result<Option<(String, String, Vec<ContentPart>)>> {
        let trimmed = input.trim();
        let Some(rest) = trimmed.strip_prefix('/') else {
            return Ok(None);
        };
        let mut parts = rest.splitn(2, char::is_whitespace);
        let Some(name) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let args = parts.next().unwrap_or("").trim();

        if let Some(cmd) = self.get(name) {
            if let Some(binding) = &cmd.mcp_prompt {
                let arg_map = parse_mcp_prompt_args(&binding.spec, args)?;
                let (mut rendered, images) =
                    binding.client.get_prompt(&binding.spec.name, arg_map)?;
                if let Some(root) = workspace_root {
                    if let Some(redacted) = crate::secrets::redact(&rendered, root) {
                        rendered = redacted;
                    }
                }
                return Ok(Some((cmd.name.clone(), rendered, images)));
            }
            return Ok(Some((
                cmd.name.clone(),
                expand_template(&cmd.template, args),
                Vec::new(),
            )));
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
                return Ok(Some((name.clone(), prompt, Vec::new())));
            }
            let prompt = format!(
                "<active_skill name=\"{}\" source=\"{}\">\n{}{}\n</active_skill>\n\n{request}",
                skill.meta.name,
                skill.source.label(),
                skills.details(skill),
                skill.body
            );
            return Ok(Some((skill.meta.name.clone(), prompt, Vec::new())));
        }
        Ok(None)
    }

    /// Backwards-compatible wrapper around [`Self::expand_slash_input_with_parts`] returning the
    /// expanded prompt text when a command or skill matches.
    pub fn expand_slash_input(
        &self,
        input: &str,
        skills: &SkillManager,
    ) -> Option<(String, String)> {
        self.expand_slash_input_with_parts(input, skills, None)
            .ok()
            .flatten()
            .map(|(name, text, _)| (name, text))
    }
}

/// Tokenizes a slash-command argument line respecting single and double quotes.
fn split_shell_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();
    let mut in_token = false;

    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => {
                quote = None;
            }
            Some('"') if c == '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                in_token = true;
            }
            None if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            None => {
                cur.push(c);
                in_token = true;
            }
        }
    }
    if in_token {
        tokens.push(cur);
    }
    tokens
}

/// Parses positional and `key=value` arguments for an MCP prompt (`prompts/get`).
pub fn parse_mcp_prompt_args(
    spec: &McpPromptSpec,
    raw_args: &str,
) -> Result<BTreeMap<String, String>> {
    let trimmed = raw_args.trim();
    let mut out = BTreeMap::new();

    if !trimmed.is_empty() {
        // Ergonomic single-argument shortcut: if the prompt has exactly 1 argument and the user
        // didn't write `name=value`, pass the entire trimmed text to that argument.
        if spec.arguments.len() == 1 {
            let only = &spec.arguments[0].name;
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == only {
                    let val = v.trim().trim_matches(|c| c == '"' || c == '\'');
                    out.insert(only.clone(), val.to_string());
                } else {
                    out.insert(only.clone(), trimmed.to_string());
                }
            } else {
                out.insert(only.clone(), trimmed.to_string());
            }
        } else {
            let tokens = split_shell_tokens(trimmed);
            let mut positional = Vec::new();
            for tok in tokens {
                if let Some((k, v)) = tok.split_once('=') {
                    let key = k.trim();
                    if !key.is_empty()
                        && (spec.arguments.is_empty()
                            || spec.arguments.iter().any(|a| a.name == key))
                    {
                        out.insert(key.to_string(), v.to_string());
                        continue;
                    }
                }
                positional.push(tok);
            }
            let mut pos_iter = positional.into_iter();
            for arg in &spec.arguments {
                if !out.contains_key(&arg.name) {
                    if let Some(val) = pos_iter.next() {
                        out.insert(arg.name.clone(), val);
                    }
                }
            }
        }
    }

    let missing: Vec<&str> = spec
        .arguments
        .iter()
        .filter(|a| a.required && out.get(&a.name).is_none_or(|v| v.is_empty()))
        .map(|a| a.name.as_str())
        .collect();
    if !missing.is_empty() {
        bail!(
            "MCP prompt `{}` requires argument(s): {} (give them as: {})",
            spec.name,
            missing.join(", "),
            spec.arguments
                .iter()
                .map(|a| format!("{}=<value>", a.name))
                .collect::<Vec<_>>()
                .join(" ")
        );
    }

    Ok(out)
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
            name: "init".into(),
            description: "Write an AGENTS.md with what a newcomer to this project has to know".into(),
            template: "Look at this project and write `AGENTS.md` in its top folder, which coding agents read at the start of each session.\n\
                       Find out how it is built, tested, linted and run: from its manifests, scripts, CI and README. Say how to run a single test. Run a command only to check that it works, if that is quick and changes nothing.\n\
                       Then write down what someone could not guess from a look at the files: these commands, how the parts fit together, conventions that differ from what is usual, and traps. Leave out general advice, lists of files, and anything you are not sure of. Keep it under 80 lines.\n\
                       If `AGENTS.md`, `CLAUDE.md`, `KESTREL.md`, `.cursorrules` or `.github/copilot-instructions.md` is there, take what is still true from it. If `AGENTS.md` is there, improve it with small edits, and keep what the user wrote.\n\
                       $ARGUMENTS".into(),
            source: CommandSource::Builtin,
            path: None,
            arguments: Vec::new(),
            mcp_prompt: None,
        },
        SlashCommand {
            name: "review".into(),
            description: "Review recent changes or target files for bugs, security risks, and test gaps".into(),
            template: "Perform a rigorous code review focusing on correctness, edge cases, concurrency, security, and missing tests.\n\
                       Inspect the relevant files and `git diff` before reporting prioritized findings with exact file paths and line numbers.\n\
                       Target: $ARGUMENTS".into(),
            source: CommandSource::Builtin,
            path: None,
            arguments: Vec::new(),
            mcp_prompt: None,
        },
        SlashCommand {
            name: "fix".into(),
            description: "Diagnose a bug or failing test, apply a minimal surgical fix, and verify".into(),
            template: "Diagnose the root cause, apply a minimal surgical fix without unrelated changes, and verify by running the relevant tests and linters.\n\
                       Issue: $ARGUMENTS".into(),
            source: CommandSource::Builtin,
            path: None,
            arguments: Vec::new(),
            mcp_prompt: None,
        },
        SlashCommand {
            name: "test".into(),
            description: "Write and run focused unit, edge-case, and regression tests".into(),
            template: "Design and add thorough unit and edge-case tests covering normal behavior, boundary inputs, and error handling, then run the test suite to confirm everything passes.\n\
                       Target: $ARGUMENTS".into(),
            source: CommandSource::Builtin,
            path: None,
            arguments: Vec::new(),
            mcp_prompt: None,
        },
        SlashCommand {
            name: "refactor".into(),
            description: "Improve code clarity and structure while keeping behavior unchanged".into(),
            template: "Refactor the target code for clarity, modularity, and maintainability while strictly preserving observable behavior. Run tests and diagnostics to verify zero regressions.\n\
                       Target: $ARGUMENTS".into(),
            source: CommandSource::Builtin,
            path: None,
            arguments: Vec::new(),
            mcp_prompt: None,
        },
    ]
}
