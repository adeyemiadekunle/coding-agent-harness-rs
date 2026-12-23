use crate::llm::types::ToolDefinition;
use crate::tools::{Tool, ToolContext, ToolOutput};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Reusable named subagent preset configurable under `[[subagents]]` in `harness.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubagentPreset {
    pub name: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default = "default_subagent_mode")]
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
    let preset = args
        .get("preset")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let role = args
        .get("role")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let system_prompt = args
        .get("system_prompt")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let model = args
        .get("model")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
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
    let isolation = args
        .get("isolation")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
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
                    "preset": { "type": "string", "description": "Optional named [[subagents]] preset from harness.toml" },
                    "role": { "type": "string", "description": "Dynamic job role for the child agent (e.g. 'Security Auditor', 'Rust Test Writer')" },
                    "system_prompt": { "type": "string", "description": "Optional custom instructions injected into the child agent's system prompt" },
                    "mode": { "type": "string", "enum": ["explore", "worker"], "description": "Child permission scope (default 'explore')" },
                    "model": { "type": "string", "description": "Optional model spec or alias override" },
                    "allowed_tools": { "type": "array", "items": { "type": "string" }, "description": "Optional tool name allowlist restricting the child agent's tools" },
                    "max_steps": { "type": "integer", "description": "Optional max step budget for this child (1..20)" },
                    "isolation": { "type": "string", "enum": ["none", "worktree"], "description": "Set 'worktree' to run the child inside an isolated ephemeral git worktree (.harness/worktrees/<id>)" },
                    "auto_merge": { "type": "boolean", "description": "When isolation='worktree', automatically merge back if conflict-free (preserves branch on conflict; default false)" }
                },
                "required": ["prompt"]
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
        let spec = match parse_subagent_spec(&args) {
            Ok(s) => s,
            Err(e) => return ToolOutput::err(e),
        };
        let Some(ref runner) = ctx.subagent_runner else {
            return ToolOutput::err("subagent runner is not configured");
        };

        match runner.run_subagent(&spec, ctx.depth + 1) {
            Ok(report) => ToolOutput::ok(report),
            Err(e) => ToolOutput::err(format!("subagent failed: {e}")),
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
            return ToolOutput::err("missing required array argument: tasks");
        };
        if arr.is_empty() {
            return ToolOutput::ok("[]");
        }
        if arr.len() > 6 {
            return ToolOutput::err("subagents_parallel supports at most 6 tasks per call");
        }
        let mut specs = Vec::with_capacity(arr.len());
        for item in arr {
            match parse_subagent_spec(item) {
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
                    "error": e.to_string(),
                }),
            })
            .collect();
        ToolOutput::ok(serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "[]".into()))
    }
}
