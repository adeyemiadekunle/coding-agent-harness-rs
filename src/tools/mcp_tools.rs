//! Deferred read-only tools for discovering and reading MCP server resources
//! (`mcp_list_resources` and `mcp_read_resource`).

use crate::llm::types::ToolDefinition;
use crate::mcp::McpClient;
use crate::tools::{Tool, ToolContext, ToolOutput};
use serde_json::{json, Value};
use std::sync::Arc;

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
            let mut resources_json = Vec::new();
            let mut templates_json = Vec::new();
            let mut errors = Vec::new();
            for client in &selected {
                match client.list_resources() {
                    Ok(items) => {
                        for r in items {
                            resources_json.push(json!({
                                "server": client.server_name,
                                "uri": r.uri,
                                "name": r.name,
                                "description": r.description,
                                "mimeType": r.mime_type,
                            }));
                        }
                    }
                    Err(e) => errors.push(format!("{}: {e:#}", client.server_name)),
                }
                if include_templates {
                    match client.list_resource_templates() {
                        Ok(items) => {
                            for t in items {
                                templates_json.push(json!({
                                    "server": client.server_name,
                                    "uriTemplate": t.uri_template,
                                    "name": t.name,
                                    "description": t.description,
                                    "mimeType": t.mime_type,
                                }));
                            }
                        }
                        Err(e) => errors.push(format!("{} (templates): {e:#}", client.server_name)),
                    }
                }
            }
            json!({
                "resources": resources_json,
                "templates": templates_json,
                "errors": errors,
            })
        };

        match crate::turn::run_or_leave(work) {
            None => ToolOutput::err("[the user stopped the turn]"),
            Some(payload) => {
                ToolOutput::ok(serde_json::to_string_pretty(&payload).unwrap_or_default())
            }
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

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, _ctx: &ToolContext) -> ToolOutput {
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

        match crate::turn::run_or_leave(move || client.read_resource(&uri)) {
            None => ToolOutput::err("[the user stopped the turn]"),
            Some(Ok(out)) => out,
            Some(Err(e)) => ToolOutput::err(format!("MCP resource read failed: {e:#}")),
        }
    }
}
