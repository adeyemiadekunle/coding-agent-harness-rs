use crate::llm::types::ToolDefinition;
use crate::session::PlanStep;
use crate::tools::{Tool, ToolContext, ToolOutput};
use serde_json::{json, Value};

pub struct TaskPlanTool;

impl Tool for TaskPlanTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "task_plan".into(),
            description: "Write or update your list of steps for a task with several parts, so that none is forgotten.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "steps": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": { "type": "string" },
                                "status": { "type": "string", "enum": ["pending", "in_progress", "done", "skipped"] }
                            },
                            "required": ["title", "status"]
                        }
                    }
                },
                "required": ["steps"]
            }),
        }
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(arr) = args.get("steps").and_then(|v| v.as_array()) else {
            return ToolOutput::err("missing required array argument: steps");
        };
        let mut steps = Vec::with_capacity(arr.len());
        for item in arr {
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let status = item
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("pending")
                .trim()
                .to_string();
            if !title.is_empty() {
                steps.push(PlanStep { title, status });
            }
        }
        let summary = steps
            .iter()
            .enumerate()
            .map(|(i, s)| format!("{}. [{}] {}", i + 1, s.status, s.title))
            .collect::<Vec<_>>()
            .join("\n");
        *ctx.plan.lock().unwrap() = steps;
        ToolOutput::ok(format!("Updated plan:\n{summary}"))
    }
}
