use crate::llm::types::ToolDefinition;
use crate::policy::ActionKind;
use crate::tools::{truncate_output, Tool, ToolContext, ToolOutput};
use crate::worktree::WorktreeManager;
use serde_json::{json, Value};

pub struct WorktreeListTool;

impl Tool for WorktreeListTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "worktree_list".into(),
            description:
                "List active harness-managed isolated git worktrees under .harness/worktrees/."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {}
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, _args: Value, ctx: &ToolContext) -> ToolOutput {
        match WorktreeManager::list(&ctx.policy.canonical_root) {
            Ok(list) => {
                ToolOutput::ok(serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into()))
            }
            Err(e) => ToolOutput::err(format!("worktree_list failed: {e}")),
        }
    }
}

pub struct WorktreeDiffTool;

impl Tool for WorktreeDiffTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "worktree_diff".into(),
            description: "Inspect committed and uncommitted changes in an isolated harness git worktree relative to HEAD.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Worktree ID (wt-...) or branch name (harness/wt-...)" }
                },
                "required": ["id"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(id) = args
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        else {
            return ToolOutput::err("missing required argument: id");
        };
        match WorktreeManager::diff(&ctx.policy.canonical_root, id) {
            Ok(diff) => ToolOutput::ok(truncate_output(&diff, 32_000, 600)),
            Err(e) => ToolOutput::err(format!("worktree_diff failed: {e}")),
        }
    }
}

pub struct WorktreeCreateTool;

impl Tool for WorktreeCreateTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "worktree_create".into(),
            description: "Create an isolated git worktree under .harness/worktrees/<id> on a fresh harness/* branch.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "label": { "type": "string", "description": "Optional short label included in the worktree ID and branch name" },
                    "base_ref": { "type": "string", "description": "Optional base git ref/branch/commit (default HEAD)" }
                }
            }),
        }
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        if let Err(e) =
            ctx.policy
                .check_action(&ActionKind::WriteFile(WorktreeManager::worktrees_dir(
                    &ctx.policy.canonical_root,
                )))
        {
            return ToolOutput::err(format!("worktree_create denied: {e}"));
        }
        let label = args.get("label").and_then(|v| v.as_str());
        let base_ref = args.get("base_ref").and_then(|v| v.as_str());
        match WorktreeManager::create(&ctx.policy.canonical_root, label, base_ref) {
            Ok(info) => ToolOutput::ok(serde_json::to_string_pretty(&info).unwrap_or(info.id)),
            Err(e) => ToolOutput::err(format!("worktree_create failed: {e}")),
        }
    }
}

pub struct WorktreeMergeTool;

impl Tool for WorktreeMergeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "worktree_merge".into(),
            description: "Merge a harness worktree branch back into the parent workspace. Auto-cleans up on clean merge; aborts safely and preserves worktree on conflicts.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Worktree ID (wt-...) or branch name (harness/wt-...)" },
                    "cleanup": { "type": "boolean", "description": "Remove worktree & ephemeral branch after a clean merge (default true)" }
                },
                "required": ["id"]
            }),
        }
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(id) = args
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        else {
            return ToolOutput::err("missing required argument: id");
        };
        let target_path = WorktreeManager::resolve(&ctx.policy.canonical_root, id)
            .map(|wt| wt.path)
            .unwrap_or_else(|_| {
                WorktreeManager::worktrees_dir(&ctx.policy.canonical_root).join(id)
            });
        if let Err(e) = ctx.policy.check_action(&ActionKind::WriteFile(target_path)) {
            return ToolOutput::err(format!("worktree_merge denied: {e}"));
        }
        let cleanup = args
            .get("cleanup")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        match WorktreeManager::merge_recording(&ctx.policy.canonical_root, id, cleanup, &|path| {
            ctx.checkpoints.record_before_write(path)
        }) {
            Ok(outcome) => {
                let text = serde_json::to_string_pretty(&outcome)
                    .unwrap_or_else(|_| outcome.summary.clone());
                if outcome.merged {
                    ToolOutput::ok(text)
                } else {
                    ToolOutput::err(truncate_output(&text, 32_000, 600))
                }
            }
            Err(e) => ToolOutput::err(format!("worktree_merge failed: {e}")),
        }
    }
}

pub struct WorktreeRemoveTool;

impl Tool for WorktreeRemoveTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "worktree_remove".into(),
            description:
                "Remove a harness-managed git worktree and delete its ephemeral harness/* branch."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Worktree ID (wt-...) or branch name (harness/wt-...)" },
                    "force": { "type": "boolean", "description": "Force removal even with uncommitted changes (default true)" }
                },
                "required": ["id"]
            }),
        }
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(id) = args
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        else {
            return ToolOutput::err("missing required argument: id");
        };
        let target_path = WorktreeManager::resolve(&ctx.policy.canonical_root, id)
            .map(|wt| wt.path)
            .unwrap_or_else(|_| {
                WorktreeManager::worktrees_dir(&ctx.policy.canonical_root).join(id)
            });
        if let Err(e) = ctx.policy.check_action(&ActionKind::WriteFile(target_path)) {
            return ToolOutput::err(format!("worktree_remove denied: {e}"));
        }
        let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(true);
        match WorktreeManager::remove(&ctx.policy.canonical_root, id, force) {
            Ok(()) => ToolOutput::ok(format!("Removed harness worktree '{id}'.")),
            Err(e) => ToolOutput::err(format!("worktree_remove failed: {e}")),
        }
    }
}
