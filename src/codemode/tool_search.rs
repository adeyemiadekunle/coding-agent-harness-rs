use crate::llm::types::ToolDefinition;
use crate::tools::{Tool, ToolContext, ToolOutput};
pub use kestrel_core::tool_search::signature_for_tool;
use kestrel_core::tool_search::PortableToolCatalog;
/// A tool that a search found.
pub use kestrel_core::vm::VmToolSearchHit as ToolSearchHit;
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Clone)]
#[non_exhaustive]
pub struct CatalogToolEntry {
    pub tool: Arc<dyn Tool>,
    pub definition: ToolDefinition,
    pub defer_loading: bool,
    pub ts_signature: String,
}

/// All tools of this computer, those that the model has from the start and those it has to look for.
pub struct ToolCatalog {
    entries: Vec<CatalogToolEntry>,
    /// Has the same tools in the same order.
    index: PortableToolCatalog,
}

impl ToolCatalog {
    pub fn build(tools: Vec<(Arc<dyn Tool>, bool)>) -> Self {
        let entries: Vec<CatalogToolEntry> = tools
            .into_iter()
            .map(|(tool, defer_loading)| {
                let definition = tool.definition();
                CatalogToolEntry {
                    ts_signature: signature_for_tool(&definition),
                    tool,
                    definition,
                    defer_loading,
                }
            })
            .collect();
        let definitions = entries.iter().map(|e| e.definition.clone()).collect();
        Self {
            index: PortableToolCatalog::build(definitions),
            entries,
        }
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.index.position(name).map(|at| &self.entries[at].tool)
    }

    pub fn entries(&self) -> &[CatalogToolEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Finds tools by exact names, a regular expression, or keywords.
    pub fn search(&self, query: &str, limit: usize) -> Vec<ToolSearchHit> {
        self.index.search(query, limit)
    }
}

pub struct ToolSearchTool;

impl Tool for ToolSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "tool_search".into(),
            description: "Load more tools, so that you can call them. Give the names you know, such as `task_plan, subagent`, or keywords to search for.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Tool names separated by commas, keywords, or regex:<pattern>" },
                    "limit": { "type": "integer", "description": "Most tools to load in a keyword search (default 5)" },
                    "include_schema": { "type": "boolean", "description": "Include full JSON Schema parameters (default false)" }
                },
                "required": ["query"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(query) = args.get("query").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: query");
        };
        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(5) as usize;
        let include_schema = args
            .get("include_schema")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let Some(ref catalog) = ctx.catalog else {
            return ToolOutput::err("tool catalog is not initialized");
        };

        let hits = catalog.search(query, limit);
        if hits.is_empty() {
            return ToolOutput::ok(format!("No tools matched '{query}'."));
        }

        let mut lines = Vec::with_capacity(hits.len());
        for h in hits {
            if include_schema {
                lines.push(format!(
                    "- {} (score {:.2}): {}\n  schema: {}",
                    h.signature, h.score, h.description, h.parameters
                ));
            } else {
                lines.push(format!("- tools.{}: {}", h.signature, h.description));
            }
        }
        ToolOutput::ok(lines.join("\n"))
    }
}
