use crate::llm::types::ToolDefinition;
use crate::tools::{Tool, ToolContext, ToolOutput};
use serde_json::{json, Value};

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

pub struct SkillListTool;

impl Tool for SkillListTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "skill_list".into(),
            description: "List or search discovered SKILL.md agent skills (built-in, workspace, user, plugin, MCP server, and read-only .agents/.claude roots).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Optional search query to filter skills by name, description, or tags" },
                    "limit": { "type": "integer", "description": "Maximum number of results (default 20)" }
                }
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(20)
            .clamp(1, 100) as usize;
        let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
        let matches = if query.trim().is_empty() {
            ctx.skills
                .list()
                .into_iter()
                .take(limit)
                .collect::<Vec<_>>()
        } else {
            ctx.skills.search(query, limit)
        };
        let items: Vec<Value> = matches
            .into_iter()
            .map(|r| {
                let resources = ctx.skills.list_resources(&r.meta.name).unwrap_or_default();
                let res_preview: Vec<String> = resources.into_iter().take(20).collect();
                json!({
                    "name": truncate_chars(&r.meta.name, 64),
                    "description": truncate_chars(&r.meta.description, 240),
                    "source": r.source.label(),
                    "globs": r.meta.globs.iter().take(16).map(|g| truncate_chars(g, 128)).collect::<Vec<_>>(),
                    "triggers": r.meta.triggers.iter().take(16).map(|t| truncate_chars(t, 64)).collect::<Vec<_>>(),
                    "tags": r.meta.tags.iter().take(16).map(|t| truncate_chars(t, 64)).collect::<Vec<_>>(),
                    "resources": res_preview,
                })
            })
            .collect();
        ToolOutput::ok(
            serde_json::to_string_pretty(&json!({
                "count": items.len(),
                "skills": items
            }))
            .unwrap_or_else(|_| "[]".into()),
        )
    }
}

pub struct SkillLoadTool;

const DEFAULT_SKILL_LOAD_CHARS: usize = 16_000;
const MAX_SKILL_LOAD_CHARS: usize = 24_000;

impl Tool for SkillLoadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "skill_load".into(),
            description: "Load a skill: instructions for a kind of task, from the user, their team, Kestrel, a plugin or an MCP server. With `path`, read a file that comes with the skill.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Skill name (from <available_skills> or skill_list)" },
                    "path": { "type": "string", "description": "A file of the skill to read instead, such as references/checklist.md" },
                    "offset": { "type": "integer", "description": "Optional character offset into the skill body (default: 0)" },
                    "max_chars": { "type": "integer", "description": "Maximum body characters to return (default: 16000, max: 24000)" }
                },
                "required": ["name"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(name) = args
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return ToolOutput::err("missing required argument: name");
        };
        if args["path"].as_str().is_some_and(|p| !p.trim().is_empty()) {
            return SkillReadResourceTool.execute(args, ctx);
        }
        let Some(rec) = ctx.skills.get(name) else {
            return ToolOutput::err(format!(
                "skill '{name}' not found (see <available_skills>, or search with `skill_list`)"
            ));
        };
        if let Err(e) = ctx.skills.approve(rec, &ctx.policy) {
            return ToolOutput::err(e.to_string());
        }
        let body = match ctx.skills.body(rec) {
            Ok(body) => body,
            Err(e) => return ToolOutput::err(format!("loading the skill failed: {e:#}")),
        };
        let mut out = format!(
            "# Skill: {}\nSource: {}\nDescription: {}\n",
            truncate_chars(&rec.meta.name, 64),
            rec.source.label(),
            truncate_chars(&rec.meta.description, 240)
        );
        out.push_str(&ctx.skills.details(rec));
        out.push_str("\n---\n\n");
        let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let max_chars = args
            .get("max_chars")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).clamp(512, MAX_SKILL_LOAD_CHARS))
            .unwrap_or(DEFAULT_SKILL_LOAD_CHARS);
        let total_chars = body.chars().count();
        let start = offset.min(total_chars);
        let chunk: String = body.chars().skip(start).take(max_chars).collect();
        let end = start + chunk.chars().count();
        out.push_str(&chunk);
        if end < total_chars {
            out.push_str(&format!(
                "\n\n...[truncated: showing chars {start}..{end} of {total_chars}; call `skill_load({{ name: \"{}\", offset: {end} }})` to read more]",
                rec.meta.name
            ));
        }
        ToolOutput::ok(out)
    }
}

pub struct SkillReadResourceTool;

impl Tool for SkillReadResourceTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "skill_read_resource".into(),
            description:
                "Read a bundled reference or script file confined inside a skill's root directory."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Skill name" },
                    "path": { "type": "string", "description": "Relative path inside the skill directory (e.g. references/checklist.md)" }
                },
                "required": ["name", "path"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(name) = args
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return ToolOutput::err("missing required argument: name");
        };
        let Some(path) = args
            .get("path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return ToolOutput::err("missing required argument: path");
        };
        if let Some(Err(e)) = ctx
            .skills
            .get(name)
            .map(|s| ctx.skills.approve(s, &ctx.policy))
        {
            return ToolOutput::err(e.to_string());
        }
        match ctx.skills.read_resource(name, path) {
            Ok(content) => ToolOutput::ok(content),
            Err(e) => ToolOutput::err(format!("reading a file of the skill failed: {e}")),
        }
    }
}
