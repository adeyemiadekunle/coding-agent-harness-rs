use crate::llm::types::ToolDefinition;
use crate::policy::PermissionMode;
use crate::tools::gate::fix_types;
use crate::tools::{Tool, ToolContext, ToolOutput};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;

/// Reusable named subagent preset configurable under `[[subagents]]` in `harness.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubagentPreset {
    pub name: String,
    /// When to use it. The model gets it with the name.
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default = "default_subagent_mode")]
    pub mode: String,
    #[serde(default)]
    pub model: Option<String>,
    /// Names of tools. `github__*` stands for all tools of the MCP server `github`.
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    /// Tools that it does not get, also if they are in `allowed_tools`.
    #[serde(default)]
    pub disallowed_tools: Vec<String>,
    #[serde(default)]
    pub max_steps: Option<usize>,
    #[serde(default)]
    pub isolation: Option<String>,
    #[serde(default)]
    pub auto_merge: bool,
    /// The Markdown file that it comes from, if it is not from the settings.
    #[serde(skip)]
    pub file: Option<PathBuf>,
}

/// What the model has to know to use the presets.
pub(crate) fn index(presets: &[SubagentPreset]) -> Option<String> {
    const MOST: usize = 40;
    const LONGEST: usize = 300;
    if presets.is_empty() {
        return None;
    }
    let mut text = String::from(
        "\n<available_subagents>\nWhen a task fits one of these, or the user asks for it, call the \
         tool `subagent` with its name as `preset`:\n",
    );
    for preset in presets.iter().take(MOST) {
        let about = preset.description.as_deref().or(preset.role.as_deref());
        let about = about.unwrap_or_default().split_whitespace();
        let about: String = about.collect::<Vec<_>>().join(" ");
        let short: String = about.chars().take(LONGEST).collect();
        let more = if short.len() < about.len() { "…" } else { "" };
        text.push_str(&format!("- {}: {short}{more}\n", preset.name));
    }
    if presets.len() > MOST {
        let left = presets.len() - MOST;
        text.push_str(&format!("({left} more are not listed.)\n"));
    }
    text.push_str("</available_subagents>\n");
    Some(text)
}

impl SubagentSpec {
    pub fn is_explore(&self) -> bool {
        self.mode.is_empty() || self.mode.eq_ignore_ascii_case("explore")
    }

    pub fn uses_worktree(&self) -> bool {
        self.isolation
            .as_deref()
            .is_some_and(|i| i.eq_ignore_ascii_case("worktree"))
    }

    /// Whether it can run next to other tools without a question for approval.
    fn leaves_workspace_alone(&self, ctx: &ToolContext) -> bool {
        self.is_explore()
            || self.uses_worktree() && ctx.policy.mode == PermissionMode::WorkspaceWrite
    }

    /// Refuses a mode or isolation it does not know: guessing could give a subagent that was meant
    /// to look around write access, or let it edit the workspace itself.
    pub fn check(&self) -> Result<()> {
        let is =
            |value: &str, known: [&str; 2]| known.iter().any(|k| value.eq_ignore_ascii_case(k));
        if !self.mode.is_empty() && !is(&self.mode, ["explore", "worker"]) {
            bail!(
                "unknown subagent mode '{}': use 'explore' (read-only) or 'worker' (can edit)",
                self.mode
            );
        }
        match self.isolation.as_deref() {
            Some(i) if !i.is_empty() && !is(i, ["none", "worktree"]) => {
                bail!("unknown subagent isolation '{i}': use 'none' or 'worktree'")
            }
            _ => Ok(()),
        }
    }
}

fn default_subagent_mode() -> String {
    "explore".to_string()
}

/// Fully dynamic runtime subagent specification.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubagentSpec {
    pub prompt: String,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// `explore` or `worker`. Empty means the preset's mode, or `explore` without one.
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default)]
    pub max_steps: Option<usize>,
    #[serde(default)]
    pub isolation: Option<String>,
    #[serde(default)]
    pub auto_merge: bool,
    /// Those of the preset.
    #[serde(default)]
    pub disallowed_tools: Vec<String>,
}

/// Abstraction implemented by `AgentHarness` so `SubagentTool` & `ParallelSubagentsTool`
/// can spawn bounded, fully dynamic child agent loops without circular dependencies.
pub trait SubagentRunner: Send + Sync {
    fn run_subagent(&self, spec: &SubagentSpec, next_depth: usize) -> Result<String>;

    fn run_subagents_parallel(
        &self,
        specs: &[SubagentSpec],
        next_depth: usize,
    ) -> Vec<Result<String>> {
        specs
            .iter()
            .map(|s| self.run_subagent(s, next_depth))
            .collect()
    }
}

fn parse_subagent_spec(args: &Value) -> Result<SubagentSpec, String> {
    let prompt = args
        .get("prompt")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing required argument: prompt".to_string())?
        .to_string();
    // Models fill in optional fields with empty text.
    let text = |name: &str| {
        let value = args.get(name)?.as_str()?.trim();
        (!value.is_empty()).then(|| value.to_string())
    };
    let preset = text("preset");
    let role = text("role");
    let system_prompt = text("system_prompt");
    let mode = text("mode").unwrap_or_default();
    let model = text("model");
    let allowed_tools: Vec<String> = args
        .get("allowed_tools")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let max_steps = args
        .get("max_steps")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
    let isolation = text("isolation");
    let auto_merge = args
        .get("auto_merge")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    Ok(SubagentSpec {
        prompt,
        preset,
        role,
        system_prompt,
        mode,
        model,
        allowed_tools,
        max_steps,
        isolation,
        auto_merge,
        disallowed_tools: Vec::new(),
    })
}

pub struct SubagentTool;

impl Tool for SubagentTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "subagent".into(),
            description: "Dynamically spawn a specialized child coding agent with custom role, system_prompt, allowed_tools, max_steps, preset, mode ('explore' read-only or 'worker' read/write), and optional model override.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Clear task description for the child agent" },
                    "preset": { "type": "string", "description": "Name of a subagent that the user has set up" },
                    "role": { "type": "string", "description": "Dynamic job role for the child agent (e.g. 'Security Auditor', 'Rust Test Writer')" },
                    "system_prompt": { "type": "string", "description": "Optional custom instructions injected into the child agent's system prompt" },
                    "mode": { "type": "string", "enum": ["explore", "worker"], "description": "Child permission scope (default 'explore')" },
                    "model": { "type": "string", "description": "Optional model spec or alias override" },
                    "allowed_tools": { "type": "array", "items": { "type": "string" }, "description": "Optional tool name allowlist restricting the child agent's tools" },
                    "max_steps": { "type": "integer", "description": "Most steps this child may take (default 20 to explore, otherwise as many as you may)" },
                    "isolation": { "type": "string", "enum": ["none", "worktree"], "description": "Set 'worktree' to run the child inside an isolated ephemeral git worktree (.kestrel/worktrees/<id>), which starts with the uncommitted work of this one" },
                    "auto_merge": { "type": "boolean", "description": "When isolation='worktree', automatically merge back if conflict-free (preserves branch on conflict; default false)" }
                },
                "required": ["prompt"]
            }),
        }
    }

    fn runs_alongside(&self, args: &Value, ctx: &ToolContext) -> bool {
        // A preset may allow edits.
        parse_subagent_spec(args).is_ok_and(|s| s.preset.is_none() && s.leaves_workspace_alone(ctx))
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        if ctx.depth >= ctx.max_depth {
            return ToolOutput::err(format!(
                "subagent depth limit reached (depth {} / max {})",
                ctx.depth, ctx.max_depth
            ));
        }
        let spec = match parse_subagent_spec(&args) {
            Ok(s) => s,
            Err(e) => return ToolOutput::err(e),
        };
        let Some(ref runner) = ctx.subagent_runner else {
            return ToolOutput::err("subagent runner is not configured");
        };

        match runner.run_subagent(&spec, ctx.depth + 1) {
            Ok(report) => ToolOutput::ok(report),
            Err(e) => ToolOutput::err(format!("subagent failed: {e:#}")),
        }
    }
}

pub struct ParallelSubagentsTool;

impl Tool for ParallelSubagentsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "subagents_parallel".into(),
            description: "Spawn multiple dynamic subagents in parallel (up to 6 tasks; read-only 'explore' subagents and worktree-isolated 'worker' subagents execute concurrently on OS threads) and return all structured reports.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tasks": {
                        "type": "array",
                        "description": "List of subagent task specs ({ prompt, role?, system_prompt?, preset?, mode?, model?, allowed_tools?, max_steps?, isolation?, auto_merge? })",
                        "items": { "type": "object" }
                    }
                },
                "required": ["tasks"]
            }),
        }
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        if ctx.depth >= ctx.max_depth {
            return ToolOutput::err(format!(
                "subagent depth limit reached (depth {} / max {})",
                ctx.depth, ctx.max_depth
            ));
        }
        let Some(arr) = args.get("tasks").and_then(|v| v.as_array()) else {
            return ToolOutput::err(match args.get("tasks") {
                None => "missing required argument: tasks",
                Some(_) => "tasks must be an array of objects, each with a prompt",
            });
        };
        if arr.is_empty() {
            return ToolOutput::ok("[]");
        }
        if arr.len() > 6 {
            return ToolOutput::err("subagents_parallel supports at most 6 tasks per call");
        }
        let mut specs = Vec::with_capacity(arr.len());
        let schema = SubagentTool.definition().parameters;
        for item in arr {
            let mut item = item.clone();
            fix_types(&schema, &mut item);
            match parse_subagent_spec(&item) {
                Ok(s) => specs.push(s),
                Err(e) => return ToolOutput::err(format!("invalid task in tasks: {e}")),
            }
        }
        let Some(ref runner) = ctx.subagent_runner else {
            return ToolOutput::err("subagent runner is not configured");
        };

        let results = runner.run_subagents_parallel(&specs, ctx.depth + 1);
        let payload: Vec<Value> = specs
            .iter()
            .zip(results)
            .map(|(spec, res)| match res {
                Ok(output) => json!({
                    "role": spec.role.as_deref().or(spec.preset.as_deref()).unwrap_or("subagent"),
                    "ok": true,
                    "output": output,
                }),
                Err(e) => json!({
                    "role": spec.role.as_deref().or(spec.preset.as_deref()).unwrap_or("subagent"),
                    "ok": false,
                    "error": format!("{e:#}"),
                }),
            })
            .collect();
        ToolOutput::ok(serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "[]".into()))
    }
}
