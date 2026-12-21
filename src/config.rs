use crate::codemode::ExecutionMode;
use crate::llm::capabilities::{SystemRoleMode, ToolCallMode};
use crate::llm::ClientOptions;
use crate::mcp::{McpClient, McpServerConfig};
use crate::policy::PermissionMode;
use crate::router::RouterConfig;
use crate::sandbox::SandboxMode;
use crate::tools::Tool;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelProfile {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub api_key: Option<String>,
    pub tool_mode: Option<ToolCallMode>,
    pub system_role_mode: Option<SystemRoleMode>,
    pub context_window: Option<usize>,
    pub thinking_budget_tokens: Option<u32>,
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarnessConfig {
    #[serde(default = "default_model_spec")]
    pub default_model: String,
    #[serde(default)]
    pub default_mode: PermissionMode,
    #[serde(default)]
    pub default_execution_mode: ExecutionMode,
    #[serde(default)]
    pub sandbox_mode: SandboxMode,
    #[serde(default)]
    pub sandbox_passthrough_env: Vec<String>,
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
    #[serde(default = "default_stream")]
    pub stream: bool,
    #[serde(default)]
    pub thinking_budget_tokens: Option<u32>,
    #[serde(default)]
    pub router: RouterConfig,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    pub profiles: BTreeMap<String, ModelProfile>,
}

fn default_model_spec() -> String {
    "mock://demo".to_string()
}

fn default_max_steps() -> usize {
    24
}

fn default_stream() -> bool {
    true
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            default_model: default_model_spec(),
            default_mode: PermissionMode::WorkspaceWrite,
            default_execution_mode: ExecutionMode::Code,
            sandbox_mode: SandboxMode::Auto,
            sandbox_passthrough_env: Vec::new(),
            max_steps: default_max_steps(),
            stream: default_stream(),
            thinking_budget_tokens: None,
            router: RouterConfig::default(),
            mcp_servers: Vec::new(),
            profiles: BTreeMap::new(),
        }
    }
}

impl HarnessConfig {
    pub fn load(explicit_path: Option<&Path>, workspace_root: &Path) -> Result<Self> {
        let mut cfg = Self::default();

        if let Some(conf_dir) = dirs::config_dir() {
            let global_path = conf_dir.join("coding-agent-harness").join("harness.toml");
            if global_path.is_file() {
                cfg.merge_file(&global_path)?;
            }
        }

        let local_path = workspace_root.join("harness.toml");
        if local_path.is_file() {
            cfg.merge_file(&local_path)?;
        }

        if let Some(p) = explicit_path {
            cfg.merge_file(p)?;
        }

        if let Ok(env_model) = std::env::var("HARNESS_MODEL") {
            if !env_model.trim().is_empty() {
                cfg.default_model = env_model;
            }
        }

        Ok(cfg)
    }

    fn merge_file(&mut self, path: &Path) -> Result<()> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed reading config file {}", path.display()))?;
        let parsed: HarnessConfig = toml::from_str(&raw)
            .with_context(|| format!("invalid TOML in {}", path.display()))?;
        self.default_model = parsed.default_model;
        self.default_mode = parsed.default_mode;
        self.max_steps = parsed.max_steps;
        self.stream = parsed.stream;
        if parsed.thinking_budget_tokens.is_some() {
            self.thinking_budget_tokens = parsed.thinking_budget_tokens;
        }
        for (k, v) in parsed.profiles {
            self.profiles.insert(k, v);
        }
        self.sandbox_mode = parsed.sandbox_mode;
        if !parsed.sandbox_passthrough_env.is_empty() {
            self.sandbox_passthrough_env = parsed.sandbox_passthrough_env;
        }
        if parsed.router.planner_model.is_some() {
            self.router.planner_model = parsed.router.planner_model;
        }
        if parsed.router.fast_model.is_some() {
            self.router.fast_model = parsed.router.fast_model;
        }
        if !parsed.router.fallback_models.is_empty() {
            self.router.fallback_models = parsed.router.fallback_models;
        }
        self.mcp_servers.extend(parsed.mcp_servers);
        Ok(())
    }

    pub fn connect_configured_mcp_tools(&self) -> Vec<std::sync::Arc<dyn Tool>> {
        let mut tools = Vec::new();
        for cfg in &self.mcp_servers {
            let client_res = if let Some(ref cmd) = cfg.command {
                McpClient::connect_stdio(
                    &cfg.name,
                    cmd,
                    &cfg.args,
                    &cfg.env,
                    &self.sandbox_passthrough_env,
                )
            } else if let Some(ref url) = cfg.url {
                McpClient::connect_http(&cfg.name, url, None)
            } else {
                continue;
            };
            if let Ok(client) = client_res {
                if let Ok(bridged) = client.bridge_all_tools() {
                    tools.extend(bridged);
                }
            }
        }
        tools
    }

    /// Resolves either a `[profiles.<name>]` entry or a direct `provider/model` spec.
    pub fn resolve_model_and_options(
        &self,
        requested: &str,
        cli_base_url: Option<String>,
        cli_api_key: Option<String>,
        cli_tool_mode: Option<ToolCallMode>,
    ) -> (String, ClientOptions) {
        if let Some(prof) = self.profiles.get(requested) {
            let model_spec = match (&prof.provider, &prof.model) {
                (Some(p), Some(m)) => format!("{p}/{m}"),
                (None, Some(m)) => m.clone(),
                _ => requested.to_string(),
            };
            let api_key = cli_api_key
                .or_else(|| prof.api_key.clone())
                .or_else(|| prof.api_key_env.as_deref().and_then(|v| std::env::var(v).ok()));
            let opts = ClientOptions {
                base_url: cli_base_url.or_else(|| prof.base_url.clone()),
                api_key,
                tool_mode_override: cli_tool_mode.or(prof.tool_mode),
                system_role_override: prof.system_role_mode,
                context_window_override: prof.context_window,
                transport: None,
            };
            return (model_spec, opts);
        }

        (
            requested.to_string(),
            ClientOptions {
                base_url: cli_base_url,
                api_key: cli_api_key,
                tool_mode_override: cli_tool_mode,
                system_role_override: None,
                context_window_override: None,
                transport: None,
            },
        )
    }

    pub fn config_search_paths(workspace_root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Some(conf_dir) = dirs::config_dir() {
            out.push(conf_dir.join("coding-agent-harness").join("harness.toml"));
        }
        out.push(workspace_root.join("harness.toml"));
        out
    }
}
