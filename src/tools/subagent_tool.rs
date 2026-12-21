use crate::llm::types::ToolDefinition;
use crate::tools::{Tool, ToolContext, ToolOutput};
use anyhow::Result;
use serde_json::{json, Value};

/// Abstraction implemented by `AgentHarness` so `SubagentTool` can spawn bounded
/// child agent loops without circular module dependencies.
pub trait SubagentRunner: Send + Sync {
    fn run_subagent(
        &self,
        prompt: &str,
        mode: &str,
        model_override: Option<&str>,
        next_depth: usize,
    ) -> Result<String>;
}

pub struct SubagentTool;

impl Tool for SubagentTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "subagent".into(),
            description: "Delegate a focused subtask to a bounded child coding agent (mode: 'explore' for read-only research, or 'worker' for workspace edits).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Clear task description for the child agent" },
                    "mode": { "type": "string", "enum": ["explore", "worker"], "description": "Child permission scope (default 'explore')" },
                    "model": { "type": "string", "description": "Optional model spec override (e.g. 'anthropic/claude-haiku-4')" }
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
        let Some(prompt) = args.get("prompt").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: prompt");
        };
        let mode = args
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("explore");
        let model_override = args.get("model").and_then(|v| v.as_str());

        let Some(ref runner) = ctx.subagent_runner else {
            return ToolOutput::err("subagent runner is not configured");
        };

        match runner.run_subagent(prompt, mode, model_override, ctx.depth + 1) {
            Ok(report) => ToolOutput::ok(report),
            Err(e) => ToolOutput::err(format!("subagent failed: {e}")),
        }
    }
}
