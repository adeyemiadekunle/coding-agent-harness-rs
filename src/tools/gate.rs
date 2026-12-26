use crate::hooks::{AuditLogger, HookEvent, HookRunner};
use crate::llm::types::malformed_arguments;
use crate::policy::PermissionMode;
use crate::tools::{Tool, ToolContext, ToolOutput};
use serde_json::Value;
use std::sync::Arc;
use std::time::Instant;

/// Single choke point for tool execution. Every path that runs a tool on behalf of a model or a
/// remote client (agent loop, Code Mode scripts, MCP, JSON-RPC, HTTP) goes through here so
/// lifecycle hooks and the audit log cannot be bypassed by choosing a different path.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct ToolGate {
    pub hooks: Arc<HookRunner>,
    pub audit: Option<Arc<AuditLogger>>,
    pub session_id: String,
    /// The user's own command to check edits with.
    pub verify_command: Option<String>,
}

#[non_exhaustive]
pub struct GatedOutput {
    pub output: ToolOutput,
    /// Context emitted by hooks, kept apart from `output` so Code Mode scripts still receive the
    /// tool's exact result.
    pub hook_context: Vec<String>,
}

impl GatedOutput {
    /// Appends hook context to the tool output for callers that hand it straight to a model.
    pub fn into_output_with_context(self) -> ToolOutput {
        let mut out = self.output;
        for ctx in self.hook_context {
            out.content.push_str("\n\n");
            out.content.push_str(&ctx);
        }
        out
    }
}

/// Says why a tool is missing when the permission mode is the reason.
pub fn unknown_tool(name: &str, ctx: &ToolContext) -> String {
    let mut text = format!("unknown tool: {name}");
    if ctx.policy.mode == PermissionMode::ReadOnly {
        text.push_str(
            ". This session is read-only, so tools that change files or run commands are not available",
        );
    }
    text
}

/// Turns text such as `"true"`, `"5"` or `"[1, 2]"` into the type the tool declares. Models send such
/// text, and tools would ignore it and quietly use their default, or call the argument missing.
pub(crate) fn fix_types(schema: &Value, value: &mut Value) {
    if let Some(text) = value.as_str().map(str::trim) {
        let word = || serde_json::from_str::<Value>(&text.to_ascii_lowercase()).ok();
        let json = || serde_json::from_str::<Value>(text).ok();
        let fixed = match schema["type"].as_str() {
            Some("boolean") => word().filter(Value::is_boolean),
            Some("integer") => word().filter(|v| v.is_i64() || v.is_u64()),
            Some("number") => word().filter(Value::is_number),
            Some("array") => json().filter(Value::is_array),
            Some("object") => json().filter(Value::is_object),
            _ => None,
        };
        if let Some(fixed) = fixed {
            *value = fixed;
        }
    }
    match value {
        Value::Object(fields) => {
            for (name, field) in fields {
                fix_types(&schema["properties"][name.as_str()], field);
            }
        }
        Value::Array(items) => {
            for item in items {
                fix_types(&schema["items"], item);
            }
        }
        _ => {}
    }
}

/// The error for `write_file("a.txt", "x")` and the like.
fn takes_an_object(name: &str, schema: &Value) -> String {
    let fields: Vec<String> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|field| format!("{field}: ..."))
        .collect();
    format!(
        "{name} takes one object with named fields, so it was not run. Write {name}({{{}}})",
        fields.join(", ")
    )
}

impl ToolGate {
    /// Runs the hooks for the end of a background command, if there are any.
    pub(crate) fn when_task_ends(&self, root: &std::path::Path) -> Option<crate::tasks::OnEnd> {
        let event = HookEvent::TaskFinished;
        if !self.hooks.has(event) {
            return None;
        }
        let (hooks, session) = (self.hooks.clone(), self.session_id.clone());
        let root = root.to_path_buf();
        Some(Arc::new(move |task| {
            let about = serde_json::json!({
                "tool": "task_start",
                "args": { "command": task.command, "label": task.label },
                "exit_code": task.exit_code,
                "is_error": task.exit_code != Some(0),
                "log": task.log_path,
            });
            hooks.run(event, &root, &session, about);
        }))
    }

    pub fn execute(
        &self,
        name: &str,
        tool: Option<Arc<dyn Tool>>,
        args: Value,
        ctx: &ToolContext,
    ) -> GatedOutput {
        let Some(mut span) = crate::reports::Span::tool(name, tool.is_some()) else {
            return self.execute_unreported(name, tool, args, ctx);
        };
        let signal = crate::turn::current().map(|signal| signal.within(span.place()));
        let _within = crate::turn::join(signal);
        let done = self.execute_unreported(name, tool, args, ctx);
        if done.output.is_error {
            span.fail(match crate::turn::stopped() {
                true => "stopped",
                false => "tool_error",
            });
        }
        done
    }

    fn execute_unreported(
        &self,
        name: &str,
        tool: Option<Arc<dyn Tool>>,
        mut args: Value,
        ctx: &ToolContext,
    ) -> GatedOutput {
        let start = Instant::now();
        let root = &ctx.policy.canonical_root;
        if crate::turn::stopped() {
            return GatedOutput {
                output: ToolOutput::err("not run: the user stopped the turn"),
                hook_context: Vec::new(),
            };
        }
        if let Some(raw) = malformed_arguments(&args) {
            let shown: String = raw.chars().take(300).collect();
            let msg = format!(
                "arguments for '{name}' were not valid JSON, so the tool was not run. They may have \
                 been cut off by the output limit: retry with smaller arguments. Received: {shown}"
            );
            self.record("tool_call", name, &args, false, true, start, &msg, root);
            return GatedOutput {
                output: ToolOutput::err(msg),
                hook_context: Vec::new(),
            };
        }
        if let Some(tool) = &tool {
            let schema = tool.definition().parameters;
            if args.is_null() {
                args = serde_json::json!({});
            }
            fix_types(&schema, &mut args);
            if !args.is_object() {
                let msg = takes_an_object(name, &schema);
                self.record("tool_call", name, &args, false, true, start, &msg, root);
                return GatedOutput {
                    output: ToolOutput::err(msg),
                    hook_context: Vec::new(),
                };
            }
        }
        let pre = self.hooks.run_event(
            HookEvent::PreToolUse,
            root,
            &self.session_id,
            Some(name),
            Some(args.clone()),
            None,
            None,
            None,
        );
        if !pre.allow {
            let reason = pre
                .block_reason
                .unwrap_or_else(|| "blocked by PreToolUse hook".into());
            self.record("hook_block", name, &args, false, true, start, &reason, root);
            return GatedOutput {
                output: ToolOutput::err(format!("Blocked by PreToolUse hook: {reason}")),
                hook_context: Vec::new(),
            };
        }

        let mut hook_context = Vec::new();
        if let Some(extra) = pre.additional_context {
            hook_context.push(format!("[hook context]\n{extra}"));
        }
        let args = pre.modified_args.unwrap_or(args);
        let _asked_by = crate::hooks::AskedBy::tool(name);
        let mut output = match tool {
            // A bug in one tool must not take down the session (or a daemon) with it.
            Some(t) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                t.execute(args.clone(), ctx)
            }))
            .unwrap_or_else(|_| ToolOutput::err(format!("internal error: tool '{name}' panicked"))),
            None => ToolOutput::err(unknown_tool(name, ctx)),
        };
        if let Some(why) = crate::hooks::take_refusal().filter(|_| output.is_error) {
            output.content = format!("The PermissionRequest hook refused this: {why}");
        }
        if !output.is_error {
            let text = |key: &str| args.get(key).and_then(Value::as_str);
            let command = text("command");
            let dir = text("working_dir").filter(|_| name == "bash");
            let dir = dir.map_or_else(|| root.to_path_buf(), |dir| root.join(dir));
            let own = self.verify_command.as_deref().map(str::trim);
            match (name, command) {
                // It covers what the user wants covered, so it need not run twice.
                ("bash", Some(command)) if own == Some(command.trim()) && dir == *root => {
                    ctx.checkpoints.mark_checked();
                }
                ("bash" | "diagnostics", Some(command)) => ctx
                    .checkpoints
                    .mark_checked_if(|file| crate::verify::covers(command, &dir, file)),
                // These are the checks that Kestrel would run for the project at the top.
                ("diagnostics", None) => ctx.checkpoints.mark_checked_if(|file| {
                    [crate::verify::CARGO_CHECK, "tsc", "go vet ./..."]
                        .iter()
                        .any(|command| crate::verify::covers(command, &dir, file))
                }),
                _ => {}
            }
        }
        // Not after a tool that only looks, as the search takes a while in a large project.
        let wrote_env = |key: &str| {
            let path = args.get(key).and_then(Value::as_str);
            path.is_some_and(|path| crate::secrets::is_env_file(std::path::Path::new(path)))
        };
        if matches!(name, "bash" | "code_execute" | "apply_patch") || wrote_env("path") {
            crate::secrets::look_again();
        }
        if let Some(safe) = crate::secrets::redact(&output.content, root) {
            output.content = safe;
        }

        let run_post = || {
            self.hooks.run_event(
                HookEvent::PostToolUse,
                root,
                &self.session_id,
                Some(name),
                Some(args.clone()),
                Some(&output.content.chars().take(500).collect::<String>()),
                Some(output.is_error),
                None,
            )
        };
        let post = match self.hooks.is_empty() {
            true => run_post(),
            false => ctx.checkpoints.along_with_turn(run_post),
        };
        if let Some(extra) = post.additional_context {
            hook_context.push(format!("[post-hook context]\n{extra}"));
        }
        if let Some(reason) = post.block_reason {
            hook_context.push(format!("[post-hook feedback]\n{reason}"));
        }
        self.record(
            "tool_call",
            name,
            &args,
            true,
            output.is_error,
            start,
            &output.content,
            root,
        );
        GatedOutput {
            output,
            hook_context,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        kind: &str,
        name: &str,
        args: &Value,
        allowed: bool,
        is_error: bool,
        start: Instant,
        detail: &str,
        root: &std::path::Path,
    ) {
        if let Some(audit) = &self.audit {
            // The model may have been given a key by the user, or found it in some other way.
            let safe = |text: String| crate::secrets::redact(&text, root).unwrap_or(text);
            audit.log(
                &self.session_id,
                kind,
                Some(name),
                Some(safe(args.to_string())),
                allowed,
                is_error,
                Some(start.elapsed().as_millis() as u64),
                Some(safe(detail.to_string()).chars().take(180).collect()),
            );
        }
    }
}
