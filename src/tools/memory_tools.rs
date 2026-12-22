use crate::llm::types::ToolDefinition;
use crate::memory::MemoryScope;
use crate::tools::{Tool, ToolContext, ToolOutput};
use serde_json::{json, Value};

pub struct MemorySaveTool;

impl Tool for MemorySaveTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory_save".into(),
            description: "Save or update a durable cross-session memory entry (stored in .harness/memory.json or global config) so future sessions automatically recall it.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "content": { "type": "string", "description": "Fact, decision, convention, or preference to remember durably" },
                    "key": { "type": "string", "description": "Optional unique key to upsert an existing memory (e.g. 'build_cmd', 'architecture_note')" },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "Optional search tags" },
                    "scope": { "type": "string", "enum": ["workspace", "global"], "description": "Storage scope (default 'workspace')" },
                    "importance": { "type": "integer", "description": "Priority 1..5 (4-5 are always prioritized in recall; default 3)" }
                },
                "required": ["content"]
            }),
        }
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(content) = args.get("content").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: content");
        };
        let key = args.get("key").and_then(|v| v.as_str()).map(ToString::to_string);
        let tags: Vec<String> = args
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let scope = args
            .get("scope")
            .and_then(|v| v.as_str())
            .and_then(MemoryScope::parse)
            .unwrap_or(MemoryScope::Workspace);
        let importance = args
            .get("importance")
            .and_then(|v| v.as_u64())
            .unwrap_or(3) as u8;

        match ctx.memory.save(content, key, tags, scope, importance) {
            Ok(entry) => ToolOutput::ok(
                serde_json::to_string_pretty(&entry).unwrap_or(entry.id),
            ),
            Err(e) => ToolOutput::err(format!("memory_save failed: {e}")),
        }
    }
}

pub struct MemorySearchTool;

impl Tool for MemorySearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory_search".into(),
            description: "Search durable cross-session memory entries using BM25 keyword search and optional tag/scope filters.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Keyword query (leave empty to list top memories)" },
                    "scope": { "type": "string", "enum": ["workspace", "global"], "description": "Optional scope filter" },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "Optional required tags" },
                    "limit": { "type": "integer", "description": "Max entries to return (default 8)" }
                },
                "required": ["query"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
        let scope = args
            .get("scope")
            .and_then(|v| v.as_str())
            .and_then(MemoryScope::parse);
        let tags: Vec<String> = args
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(8) as usize;

        let hits = ctx.memory.search(query, scope, &tags, limit);
        let out: Vec<Value> = hits
            .into_iter()
            .map(|(entry, score)| {
                json!({
                    "score": (score * 100.0).round() / 100.0,
                    "entry": entry,
                })
            })
            .collect();
        ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_else(|_| "[]".into()))
    }
}

pub struct MemoryDeleteTool;

impl Tool for MemoryDeleteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory_delete".into(),
            description: "Delete a durable memory entry by ID or key.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id_or_key": { "type": "string", "description": "Memory ID (e.g. mem-...) or upsert key" },
                    "scope": { "type": "string", "enum": ["workspace", "global"], "description": "Optional scope filter" }
                },
                "required": ["id_or_key"]
            }),
        }
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(id_or_key) = args.get("id_or_key").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: id_or_key");
        };
        let scope = args
            .get("scope")
            .and_then(|v| v.as_str())
            .and_then(MemoryScope::parse);
        match ctx.memory.delete(id_or_key, scope) {
            Ok(true) => ToolOutput::ok(format!("Deleted memory `{id_or_key}`.")),
            Ok(false) => ToolOutput::ok(format!("No memory found matching `{id_or_key}`.")),
            Err(e) => ToolOutput::err(format!("memory_delete failed: {e}")),
        }
    }
}
