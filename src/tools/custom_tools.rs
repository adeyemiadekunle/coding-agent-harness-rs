use crate::llm::transport::{DefaultHttpTransport, HttpTransport};
use crate::llm::types::ToolDefinition;
use crate::sandbox::build_sandboxed_command;
use crate::tools::{Tool, ToolContext, ToolOutput};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Declarative user-defined tool registered in `harness.toml` (`[[custom_tools]]`)
/// or via `harness tools add`, backed by either a sandboxed shell command or an HTTP webhook.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomToolConfig {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub http_url: Option<String>,
    #[serde(default)]
    pub http_method: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub parameters: Option<Value>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub expose_directly: bool,
}

impl CustomToolConfig {
    pub fn kind_label(&self) -> &'static str {
        if self.http_url.is_some() {
            "custom:http"
        } else {
            "custom:shell"
        }
    }

    pub fn build_tool(&self) -> Option<Arc<dyn Tool>> {
        if self.command.is_some() || self.http_url.is_some() {
            Some(Arc::new(DeclarativeUserTool {
                cfg: self.clone(),
                transport: Arc::new(DefaultHttpTransport),
            }))
        } else {
            None
        }
    }
}

pub struct DeclarativeUserTool {
    cfg: CustomToolConfig,
    transport: Arc<dyn HttpTransport>,
}

impl DeclarativeUserTool {
    pub fn with_transport(cfg: CustomToolConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self { cfg, transport }
    }
}

fn interpolate_template(template: &str, args: &Value, shell_escape: bool) -> String {
    let mut out = template.to_string();
    if let Some(obj) = args.as_object() {
        for (k, v) in obj {
            let placeholder = format!("{{{{{k}}}}}");
            if out.contains(&placeholder) {
                let raw = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                let replacement = if shell_escape {
                    shell_single_quote(&raw)
                } else {
                    raw
                };
                out = out.replace(&placeholder, &replacement);
            }
        }
    }
    out
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

impl Tool for DeclarativeUserTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.cfg.name.clone(),
            description: self.cfg.description.clone(),
            parameters: self.cfg.parameters.clone().unwrap_or_else(|| {
                json!({
                    "type": "object",
                    "additionalProperties": true
                })
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        self.cfg.read_only
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        if !self.cfg.read_only && ctx.policy.mode == crate::policy::PermissionMode::ReadOnly {
            return ToolOutput::err(format!(
                "custom tool '{}' is not marked read_only and is blocked in read-only mode",
                self.cfg.name
            ));
        }
        if let Some(ref url_tmpl) = self.cfg.http_url {
            let url = interpolate_template(url_tmpl, &args, false);
            let method = self
                .cfg
                .http_method
                .as_deref()
                .unwrap_or("POST")
                .to_ascii_uppercase();
            let mut hdrs: Vec<(String, String)> =
                vec![("Content-Type".into(), "application/json".into())];
            for (k, v) in &self.cfg.headers {
                hdrs.push((k.clone(), interpolate_template(v, &args, false)));
            }
            let hdr_refs: Vec<(&str, &str)> =
                hdrs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            let body_bytes = if method == "GET" || method == "HEAD" {
                None
            } else {
                Some(serde_json::to_vec(&args).unwrap_or_default())
            };
            return match self
                .transport
                .send(&method, &url, &hdr_refs, body_bytes.as_deref(), 60)
            {
                Ok(resp) => {
                    let body = String::from_utf8_lossy(&resp.body).to_string();
                    if resp.status >= 400 {
                        ToolOutput::err(format!("HTTP {}: {}", resp.status, body))
                    } else {
                        ToolOutput::ok(body)
                    }
                }
                Err(e) => {
                    ToolOutput::err(format!("custom HTTP tool `{}` failed: {e}", self.cfg.name))
                }
            };
        }

        if let Some(ref cmd_tmpl) = self.cfg.command {
            let cmd_str = interpolate_template(cmd_tmpl, &args, true);
            let mut cmd = match build_sandboxed_command(
                &cmd_str,
                &ctx.policy.canonical_root,
                &ctx.policy.canonical_root,
                ctx.policy.sandbox_mode,
                &ctx.policy.sandbox_passthrough_env,
            ) {
                Ok(c) => c,
                Err(e) => return ToolOutput::err(format!("sandbox setup failed: {e}")),
            };
            let args_json = serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
            cmd.env("KESTREL_TOOL_ARGS_JSON", &args_json);
            cmd.env("HARNESS_TOOL_ARGS_JSON", &args_json);
            if let Some(obj) = args.as_object() {
                for (k, v) in obj {
                    let normalized = k
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() {
                                c.to_ascii_uppercase()
                            } else {
                                '_'
                            }
                        })
                        .collect::<String>();
                    let env_v = match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    cmd.env(format!("KESTREL_ARG_{normalized}"), &env_v);
                    cmd.env(format!("HARNESS_ARG_{normalized}"), &env_v);
                }
            }
            return match cmd.output() {
                Ok(out) => {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let combined = if stderr.trim().is_empty() {
                        stdout.to_string()
                    } else if stdout.trim().is_empty() {
                        stderr.to_string()
                    } else {
                        format!("{stdout}\n[stderr]\n{stderr}")
                    };
                    if out.status.success() {
                        ToolOutput::ok(combined)
                    } else {
                        ToolOutput::err(format!(
                            "exit {}: {}",
                            out.status.code().unwrap_or(-1),
                            combined
                        ))
                    }
                }
                Err(e) => {
                    ToolOutput::err(format!("custom shell tool `{}` failed: {e}", self.cfg.name))
                }
            };
        }

        ToolOutput::err(format!(
            "custom tool `{}` has neither `command` nor `http_url` configured",
            self.cfg.name
        ))
    }
}
