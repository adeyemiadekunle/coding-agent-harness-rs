//! Files that a project shares with other agents: subagents as Markdown files, and `.mcp.json`.

use crate::llm::get_env_var;
use crate::mcp::{McpOAuthConfig, McpServerConfig};
use crate::paths::PathExt;
use crate::tools::subagent_tool::SubagentPreset;
use anyhow::{bail, Context, Result};
use kestrel_core::skills::split_frontmatter;
use serde_json::Value;
use std::path::{Path, PathBuf};

const MOST_FILES: usize = 200;
const LARGEST_FILE: u64 = 256 * 1024;
const MCP_JSON: &str = ".mcp.json";
/// In a project, and in the order in which they count.
const AGENT_DIRS: [&str; 2] = [".kestrel/agents", ".claude/agents"];

/// The Markdown files in a folder and those below it, sorted, with their text. Links that lead out
/// of the folder do not count.
pub(crate) fn markdown_in(dir: &Path) -> Vec<(PathBuf, String)> {
    const DEEPEST: usize = 4;
    let Ok(root) = dir.canonical() else {
        return Vec::new();
    };
    let mut files = Vec::new();
    let mut dirs = vec![(root.clone(), 0)];
    while let Some((dir, depth)) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for path in entries.flatten().take(1000).map(|entry| entry.path()) {
            let Some(path) = path.canonical().ok().filter(|p| p.starts_with(&root)) else {
                continue;
            };
            let is_markdown = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("md"));
            if path.is_dir() && depth < DEEPEST {
                dirs.push((path, depth + 1));
            } else if path.is_file() && is_markdown {
                files.push(path);
            }
        }
    }
    files.sort();
    files.dedup();
    files.truncate(MOST_FILES);
    let read = |path: PathBuf| {
        let size = path.metadata().ok()?.len();
        let text = (size <= LARGEST_FILE).then(|| std::fs::read_to_string(&path).ok());
        Some((path, text??))
    };
    files.into_iter().filter_map(read).collect()
}

/// The subagents in a folder. Files without a description are none, such as a `README.md`.
pub(crate) fn agents_in(dir: &Path) -> Vec<SubagentPreset> {
    let is_from_claude = dir.components().any(|part| part.as_os_str() == ".claude");
    let files = markdown_in(dir).into_iter();
    files
        .filter_map(|(file, raw)| agent(file, &raw, is_from_claude))
        .collect()
}

fn agent(file: PathBuf, raw: &str, is_from_claude: bool) -> Option<SubagentPreset> {
    /// What a subagent that changes nothing can have, or does not miss.
    const HARMLESS: [&str; 22] = [
        "read_file",
        "list_dir",
        "glob_files",
        "grep_search",
        "repo_map",
        "diagnostics",
        "memory_search",
        "skill_list",
        "skill_load",
        "skill_read_resource",
        "worktree_list",
        "worktree_diff",
        "lsp_definition",
        "lsp_references",
        "lsp_hover",
        "lsp_symbols",
        "lsp_diagnostics",
        "task_list",
        "task_output",
        "task_plan",
        "web_fetch",
        "web_search",
    ];
    let (fields, body) = split_frontmatter(raw);
    let find = |keys: &[&str]| {
        let field = fields.iter().find(|f| keys.contains(&f.key.as_str()))?;
        (!field.text.is_empty() || !field.list.is_empty()).then_some(field)
    };
    let text = |keys: &[&str]| find(keys).map(|field| field.text.clone());
    let tools = |keys: &[&str]| {
        let names = find(keys).map(|field| field.list.as_slice());
        let names = names.unwrap_or_default().iter().flat_map(|name| {
            let name = name.trim();
            // All tools of an MCP server.
            let server = name.strip_prefix("mcp__").filter(|s| !s.contains("__"));
            match server {
                Some(server) => vec![format!("{server}__*")],
                None => {
                    let name = [name.to_string()];
                    let own = crate::skills::own_names(&name).into_iter();
                    own.map(str::to_string).collect()
                }
            }
        });
        names.collect::<Vec<String>>()
    };
    let description = text(&["description"])?;
    let stem = file.file_stem()?.to_str()?.to_string();
    let name = text(&["name"]).unwrap_or(stem);
    let name = name.trim().replace(char::is_whitespace, "-");
    if name.is_empty() || body.trim().is_empty() {
        return None;
    }
    let allowed_tools = tools(&["allowed_tools", "tools"]);
    let harmless = |tool: &String| HARMLESS.contains(&tool.to_ascii_lowercase().as_str());
    let only_reads = !allowed_tools.is_empty() && allowed_tools.iter().all(harmless)
        || text(&["permission_mode", "permissionmode"]).as_deref() == Some("plan");
    let mode = text(&["mode"]).unwrap_or_else(|| {
        match only_reads {
            true => "explore",
            false => "worker",
        }
        .into()
    });
    // Those of Claude Code only have names of Claude models, for which there may be no key. A copy of
    // such a file can still have a name that only Claude Code knows.
    const ITS_NAMES: [&str; 5] = ["inherit", "sonnet", "opus", "haiku", "fable"];
    let model = text(&["model"]).filter(|m| !is_from_claude && !ITS_NAMES.contains(&m.as_str()));
    let max_steps = text(&["max_steps", "max_turns", "maxturns"]);
    Some(SubagentPreset {
        name,
        description: Some(description),
        system_prompt: Some(body.trim().to_string()),
        mode,
        model,
        allowed_tools,
        disallowed_tools: tools(&["disallowed_tools", "disallowedtools"]),
        max_steps: max_steps.and_then(|steps| steps.parse().ok()),
        isolation: text(&["isolation"]).filter(|kind| kind == "worktree"),
        file: Some(file),
        ..Default::default()
    })
}

/// Of files with the same name for the subagent, the first counts.
fn first_of_each(agents: impl Iterator<Item = SubagentPreset>) -> Vec<SubagentPreset> {
    let mut all: Vec<SubagentPreset> = Vec::new();
    for agent in agents {
        if !all.iter().any(|a| a.name.eq_ignore_ascii_case(&agent.name)) {
            all.push(agent);
        }
    }
    all
}

pub(crate) fn agents_of_project(root: &Path) -> Vec<SubagentPreset> {
    first_of_each(AGENT_DIRS.iter().flat_map(|dir| agents_in(&root.join(dir))))
}

pub(crate) fn agents_of_user() -> Vec<SubagentPreset> {
    let own = dirs::config_dir().map(|dir| dir.join("kestrel").join("agents"));
    let claude = dirs::home_dir().map(|dir| dir.join(".claude").join("agents"));
    let dirs = own.into_iter().chain(claude);
    first_of_each(dirs.flat_map(|dir| agents_in(&dir)))
}

/// The files that the user's trust in a project covers, with their names in it.
pub(crate) fn vetted(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    if let Ok(bytes) = std::fs::read(root.join(MCP_JSON)) {
        files.push((MCP_JSON.to_string(), bytes));
    }
    for name in AGENT_DIRS {
        let dir = root.join(name);
        let Ok(canonical) = dir.canonical() else {
            continue;
        };
        for (path, text) in markdown_in(&dir) {
            let inside = path.strip_prefix(&canonical).unwrap_or(&path).slashed();
            files.push((format!("{name}/{inside}"), text.into_bytes()));
        }
    }
    files
}

/// The MCP servers that a project has for all agents.
#[derive(Default)]
pub(crate) struct McpJson {
    pub servers: Vec<McpServerConfig>,
    pub problems: Vec<String>,
}

impl McpJson {
    pub fn read(root: &Path) -> Result<Self> {
        let path = root.join(MCP_JSON);
        if !path.is_file() {
            return Ok(Self::default());
        }
        let size = path.metadata()?.len();
        anyhow::ensure!(size <= LARGEST_FILE, "it is too large");
        let raw = std::fs::read_to_string(&path)?;
        let all: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
            .context("it is not valid JSON")?;
        let mut found = Self::default();
        for (name, entry) in all["mcpServers"].as_object().into_iter().flatten() {
            if entry["disabled"] == true {
                continue;
            }
            match server(name, entry) {
                Ok(server) => found.servers.push(server),
                Err(e) => found.problems.push(format!(
                    "the MCP server {} of {MCP_JSON} is not used: {e:#}",
                    crate::policy::visible(name)
                )),
            }
        }
        Ok(found)
    }
}

fn server(name: &str, entry: &Value) -> Result<McpServerConfig> {
    let text = |key: &str| entry[key].as_str().map(str::to_string);
    let texts = |key: &str| {
        let entries = entry[key].as_object().into_iter().flatten();
        entries
            .map(|(name, value)| {
                let value = value.as_str().map_or(value.to_string(), str::to_string);
                (name.clone(), value)
            })
            .collect()
    };
    match entry["type"].as_str().unwrap_or("http") {
        "stdio" | "http" | "streamable-http" | "streamableHttp" => {}
        other => bail!(
            "Kestrel does not know connections of the type {}",
            crate::policy::visible(other)
        ),
    }
    let args = entry["args"].as_array().into_iter().flatten();
    let oauth = entry["oauth"].as_object().map(|oauth| {
        let id = oauth.get("clientId").and_then(Value::as_str);
        let port = oauth.get("callbackPort").and_then(Value::as_u64);
        McpOAuthConfig {
            client_id: id.map(str::to_string),
            redirect_port: port.and_then(|port| port.try_into().ok()),
            ..Default::default()
        }
    });
    let server = McpServerConfig {
        name: name.to_string(),
        command: text("command"),
        args: args
            .filter_map(|a| a.as_str().map(str::to_string))
            .collect(),
        env: texts("env"),
        url: text("url").or_else(|| text("serverUrl")),
        headers: texts("headers"),
        oauth,
        // In milliseconds there.
        timeout_secs: entry["timeout"].as_u64().map(|ms| ms.div_ceil(1000)),
        ..Default::default()
    };
    if server.command.is_none() && server.url.is_none() {
        bail!("it has neither a `command` nor a `url`");
    }
    Ok(server)
}

/// Puts the values of variables in place of `${NAME}` and `${NAME:-otherwise}`.
pub(crate) fn fill_in(server: &mut McpServerConfig) -> Result<()> {
    let texts = server.command.iter_mut().chain(&mut server.args);
    for text in texts.chain(server.env.values_mut()).chain(&mut server.url) {
        *text = with_values(text, |name, otherwise| {
            let value = get_env_var(name).or_else(|| otherwise.map(str::to_string));
            let value = value.with_context(|| format!("the variable {name} is not set"))?;
            if crate::sandbox::names_a_credential(name) {
                crate::secrets::register(&value);
            }
            Ok(value)
        })?;
    }
    // The connection fills in these, and keeps the values secret.
    for text in server.headers.values_mut() {
        *text = with_values(text, |name, otherwise| {
            Ok(match (get_env_var(name), otherwise) {
                (None, Some(otherwise)) => otherwise.to_string(),
                _ => format!("${{{name}}}"),
            })
        })?;
    }
    Ok(())
}

fn with_values(text: &str, value: impl Fn(&str, Option<&str>) -> Result<String>) -> Result<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("${") {
        let (inside, after) = after.split_once('}').context("a `${` has no `}`")?;
        let (name, otherwise) = match inside.split_once(":-") {
            Some((name, otherwise)) => (name, Some(otherwise)),
            None => (inside, None),
        };
        out.push_str(before);
        out.push_str(&value(name, otherwise)?);
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}
