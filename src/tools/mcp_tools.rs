//! Deferred tools for discovering and reading MCP server resources
//! (`mcp_list_resources` and `mcp_read_resource`).

use crate::llm::types::ToolDefinition;
use crate::mcp::McpClient;
use crate::tools::{Tool, ToolContext, ToolOutput};
use serde_json::{json, Value};
use std::sync::Arc;

/// A list that is longer than this is cut, and `query` finds the rest.
const MAX_LIST_BYTES: usize = 24_000;

/// Text from a server on one line of a list.
fn short(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    let text = words.join(" ");
    match text.char_indices().nth(200) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// Lists resources and resource URI templates exposed by connected MCP servers.
pub struct McpListResourcesTool {
    clients: Vec<Arc<McpClient>>,
}

impl McpListResourcesTool {
    pub fn new(clients: Vec<Arc<McpClient>>) -> Self {
        Self { clients }
    }
}

impl Tool for McpListResourcesTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "mcp_list_resources".into(),
            description: "List resources and URI templates available from connected MCP servers. \
                          Use `mcp_read_resource` with a server name and URI to read a resource."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "server": {
                        "type": "string",
                        "description": "Optional MCP server name to filter by"
                    },
                    "query": {
                        "type": "string",
                        "description": "Only list what has this text in its URI, name or description"
                    },
                    "include_templates": {
                        "type": "boolean",
                        "description": "Include URI templates (default: true)"
                    }
                }
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, _ctx: &ToolContext) -> ToolOutput {
        let server_filter = args
            .get("server")
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let query = args["query"].as_str().unwrap_or_default().trim();
        let query = query.to_lowercase();
        let include_templates = args
            .get("include_templates")
            .and_then(|b| b.as_bool())
            .unwrap_or(true);

        let selected: Vec<Arc<McpClient>> = match &server_filter {
            Some(name) => self
                .clients
                .iter()
                .filter(|c| c.server_name == *name)
                .cloned()
                .collect(),
            None => self.clients.clone(),
        };

        if selected.is_empty() {
            if let Some(name) = server_filter {
                let available: Vec<&str> = self
                    .clients
                    .iter()
                    .map(|c| c.server_name.as_str())
                    .collect();
                return ToolOutput::err(format!(
                    "unknown MCP server '{name}'; connected servers with resources: {}",
                    if available.is_empty() {
                        "none".to_string()
                    } else {
                        available.join(", ")
                    }
                ));
            }
            return ToolOutput::ok("No MCP servers with resources are connected.");
        }

        let work = move || {
            let mut lines = Vec::new();
            let mut errors = Vec::new();
            for client in &selected {
                let server = &client.server_name;
                let mut add = |kind: &str, uri: &str, name: &str, more: [&Option<String>; 2]| {
                    let mut line = format!("{server}: {kind}{uri} ({}", short(name));
                    for text in more.into_iter().flatten().filter(|t| !t.is_empty()) {
                        line.push_str(&format!("; {}", short(text)));
                    }
                    line.push(')');
                    if line.to_lowercase().contains(&query) {
                        lines.push(line);
                    }
                };
                match client.list_resources() {
                    Ok(items) => items.iter().for_each(|r| {
                        add("", &r.uri, &r.name, [&r.mime_type, &r.description]);
                    }),
                    Err(e) => errors.push(format!("{server}: {e:#}")),
                }
                if include_templates {
                    match client.list_resource_templates() {
                        Ok(items) => items.iter().for_each(|t| {
                            let more = [&t.mime_type, &t.description];
                            add("template ", &t.uri_template, &t.name, more);
                        }),
                        Err(e) => errors.push(format!("{server} (templates): {e:#}")),
                    }
                }
            }
            let mut text = String::new();
            let mut left_out = 0;
            for line in &lines {
                // A cut URI would be useless, so leave the whole line out.
                if text.len() + line.len() < MAX_LIST_BYTES {
                    text.push_str(line);
                    text.push('\n');
                } else {
                    left_out += 1;
                }
            }
            if lines.is_empty() {
                text.push_str("No resources found.\n");
            }
            if left_out > 0 {
                text.push_str(&format!(
                    "[{left_out} more are not shown. Use `query` or `server` to narrow the list.]\n"
                ));
            }
            for error in errors {
                text.push_str(&format!("[error] {}\n", short(&error)));
            }
            text
        };

        match crate::turn::run_or_leave(work) {
            None => ToolOutput::err("[the user stopped the turn]"),
            Some(text) => ToolOutput::ok(text),
        }
    }
}

/// Reads a specific resource URI from a connected MCP server.
pub struct McpReadResourceTool {
    clients: Vec<Arc<McpClient>>,
}

impl McpReadResourceTool {
    pub fn new(clients: Vec<Arc<McpClient>>) -> Self {
        Self { clients }
    }
}

impl Tool for McpReadResourceTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "mcp_read_resource".into(),
            description: "Read a resource by URI from a connected MCP server (`resources/read`). \
                          Returns text content and attaches images when present."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "server": {
                        "type": "string",
                        "description": "MCP server name (optional if only one resource-capable server is connected)"
                    },
                    "uri": {
                        "type": "string",
                        "description": "Resource URI to read (from `mcp_list_resources` or a template)"
                    }
                },
                "required": ["uri"]
            }),
        }
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(uri) = args
            .get("uri")
            .and_then(|u| u.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return ToolOutput::err("missing required string argument `uri`");
        };

        let server_arg = args
            .get("server")
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let client = if let Some(name) = server_arg {
            match self.clients.iter().find(|c| c.server_name == name) {
                Some(c) => c.clone(),
                None => {
                    let available: Vec<&str> = self
                        .clients
                        .iter()
                        .map(|c| c.server_name.as_str())
                        .collect();
                    return ToolOutput::err(format!(
                        "unknown MCP server '{name}'; available: {}",
                        available.join(", ")
                    ));
                }
            }
        } else if self.clients.len() == 1 {
            self.clients[0].clone()
        } else {
            let available: Vec<&str> = self
                .clients
                .iter()
                .map(|c| c.server_name.as_str())
                .collect();
            return ToolOutput::err(format!(
                "specify `server` when multiple MCP servers are connected ({})",
                available.join(", ")
            ));
        };

        // The model chooses the address, so it could carry something out. The server gets to see it.
        let what = format!("{}: {uri}", client.server_name);
        if let Err(e) = crate::tools::web_tools::approve(ctx, "mcp_read_resource", &what) {
            return ToolOutput::err(e);
        }
        let listening = client.listen_for(ctx.policy.approval.clone());
        let read = move || {
            let _listening = listening;
            client.read_resource(&uri)
        };
        match crate::turn::run_or_leave(read) {
            None => ToolOutput::err("[the user stopped the turn]"),
            Some(Ok(out)) => out,
            Some(Err(e)) => ToolOutput::err(format!("MCP resource read failed: {e:#}")),
        }
    }
}
