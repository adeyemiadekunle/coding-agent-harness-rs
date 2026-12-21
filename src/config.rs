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
    pub is_reasoning_model: Option<bool>,
    pub supports_vision: Option<bool>,
    pub supports_temperature: Option<bool>,
    pub input_cost_per_m: Option<f64>,
    pub output_cost_per_m: Option<f64>,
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

#[derive(Debug, Clone, Default, Deserialize)]
struct PartialHarnessConfig {
    default_model: Option<String>,
    default_mode: Option<PermissionMode>,
    default_execution_mode: Option<ExecutionMode>,
    sandbox_mode: Option<SandboxMode>,
    #[serde(default)]
    sandbox_passthrough_env: Vec<String>,
    max_steps: Option<usize>,
    stream: Option<bool>,
    thinking_budget_tokens: Option<u32>,
    #[serde(default)]
    router: RouterConfig,
    #[serde(default)]
    mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    profiles: BTreeMap<String, ModelProfile>,
}

impl HarnessConfig {
    pub fn load(explicit_path: Option<&Path>, workspace_root: &Path) -> Result<Self> {
        let mut cfg = Self::default();

        if let Some(conf_dir) = dirs::config_dir() {
            let global_dir = conf_dir.join("coding-agent-harness");
            crate::llm::load_dotenv_path(&global_dir.join(".env"));
            let global_path = global_dir.join("harness.toml");
            if global_path.is_file() {
                cfg.merge_file(&global_path)?;
            }
        }

        if let Ok(cwd) = std::env::current_dir() {
            if cwd != workspace_root {
                crate::llm::load_dotenv_path(&cwd.join(".env"));
            }
        }
        crate::llm::load_dotenv_path(&workspace_root.join(".env"));

        let local_path = workspace_root.join("harness.toml");
        if local_path.is_file() {
            cfg.merge_file(&local_path)?;
        }

        if let Some(p) = explicit_path {
            cfg.merge_file(p)?;
        }

        if let Some(env_model) = crate::llm::get_env_var("HARNESS_MODEL") {
            cfg.default_model = env_model;
        }

        Ok(cfg)
    }

    fn merge_file(&mut self, path: &Path) -> Result<()> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed reading config file {}", path.display()))?;
        let parsed: PartialHarnessConfig = toml::from_str(&raw)
            .with_context(|| format!("invalid TOML in {}", path.display()))?;
        if let Some(m) = parsed.default_model {
            self.default_model = m;
        }
        if let Some(mode) = parsed.default_mode {
            self.default_mode = mode;
        }
        if let Some(em) = parsed.default_execution_mode {
            self.default_execution_mode = em;
        }
        if let Some(sm) = parsed.sandbox_mode {
            self.sandbox_mode = sm;
        }
        if let Some(ms) = parsed.max_steps {
            self.max_steps = ms;
        }
        if let Some(st) = parsed.stream {
            self.stream = st;
        }
        if parsed.thinking_budget_tokens.is_some() {
            self.thinking_budget_tokens = parsed.thinking_budget_tokens;
        }
        for (k, v) in parsed.profiles {
            self.profiles.insert(k, v);
        }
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
                .or_else(|| prof.api_key_env.as_deref().and_then(crate::llm::get_env_var));
            let opts = ClientOptions {
                base_url: cli_base_url.or_else(|| prof.base_url.clone()),
                api_key,
                tool_mode_override: cli_tool_mode.or(prof.tool_mode),
                system_role_override: prof.system_role_mode,
                context_window_override: prof.context_window,
                is_reasoning_model: prof.is_reasoning_model,
                supports_vision: prof.supports_vision,
                supports_temperature: prof.supports_temperature,
                input_cost_per_m: prof.input_cost_per_m,
                output_cost_per_m: prof.output_cost_per_m,
                extra_headers: prof.extra_headers.clone(),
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
                ..Default::default()
            },
        )
    }

    pub fn config_search_paths(workspace_root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Some(conf_dir) = dirs::config_dir() {
            out.push(conf_dir.join("coding-agent-harness").join("harness.toml"));
        }
        out.push(workspace_root.join("harness.toml"));
        out.push(workspace_root.join(".env"));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layered_merge_preserves_unspecified_defaults_and_propagates_headers() {
        let dir = std::env::temp_dir().join(format!("harness-cfg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let base_toml = dir.join("base.toml");
        let overlay_toml = dir.join("overlay.toml");
        std::fs::write(
            &base_toml,
            "default_model = \"anthropic/claude-sonnet-4-20250514\"\ndefault_mode = \"read-only\"\n",
        )
        .unwrap();
        std::fs::write(
            &overlay_toml,
            "[profiles.corp]\nprovider = \"compatible\"\nmodel = \"llama-3\"\nextra_headers = { \"X-Org\" = \"acme\" }\n",
        )
        .unwrap();

        let mut cfg = HarnessConfig::default();
        cfg.merge_file(&base_toml).unwrap();
        cfg.merge_file(&overlay_toml).unwrap();

        assert_eq!(cfg.default_model, "anthropic/claude-sonnet-4-20250514");
        assert_eq!(cfg.default_mode, PermissionMode::ReadOnly);

        let (_, opts) = cfg.resolve_model_and_options("corp", None, None, None);
        assert_eq!(opts.extra_headers.get("X-Org").map(String::as_str), Some("acme"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dotenv_parser_handles_quotes_exports_comments_and_env_precedence() {
        let raw = r#"
# Comment line
export NVIDIA_API_KEY="nvapi-abc123"
SINGLE='hello world # not a comment'
UNQUOTED=plain_val # inline comment
EMPTY=
"#;
        let parsed = crate::llm::parse_dotenv(raw);
        assert_eq!(parsed.get("NVIDIA_API_KEY").map(String::as_str), Some("nvapi-abc123"));
        assert_eq!(parsed.get("SINGLE").map(String::as_str), Some("hello world # not a comment"));
        assert_eq!(parsed.get("UNQUOTED").map(String::as_str), Some("plain_val"));
        assert!(!parsed.contains_key("EMPTY"));
    }
}
