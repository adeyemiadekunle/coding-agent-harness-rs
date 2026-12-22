use crate::codemode::ExecutionMode;
use crate::hooks::HookConfig;
use crate::intel::lsp::LspServerConfig;
use crate::llm::capabilities::{
    builtin_model_catalog, ModelCapabilities, ModelSpec, ProviderKind, SystemRoleMode, ToolCallMode,
};
use crate::llm::ClientOptions;
use crate::mcp::{McpClient, McpServerConfig};
use crate::policy::PermissionMode;
use crate::router::RouterConfig;
use crate::sandbox::SandboxMode;
use crate::tools::custom_tools::CustomToolConfig;
use crate::tools::subagent_tool::SubagentPreset;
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
    pub notes: Option<String>,
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
}

/// Unified built-in + user-added model catalog row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogItem {
    pub spec: String,
    pub alias: Option<String>,
    pub provider: ProviderKind,
    pub family: String,
    pub context_window: usize,
    pub notes: String,
    pub is_custom: bool,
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
    pub custom_tools: Vec<CustomToolConfig>,
    #[serde(default)]
    pub subagents: Vec<SubagentPreset>,
    #[serde(default)]
    pub lsp_servers: Vec<LspServerConfig>,
    #[serde(default)]
    pub hooks: Vec<HookConfig>,
    #[serde(default)]
    pub plugin_catalogs: Vec<String>,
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
            custom_tools: Vec::new(),
            subagents: Vec::new(),
            lsp_servers: Vec::new(),
            hooks: Vec::new(),
            plugin_catalogs: Vec::new(),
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
    custom_tools: Vec<CustomToolConfig>,
    #[serde(default)]
    subagents: Vec<SubagentPreset>,
    #[serde(default)]
    lsp_servers: Vec<LspServerConfig>,
    #[serde(default)]
    hooks: Vec<HookConfig>,
    #[serde(default)]
    plugin_catalogs: Vec<String>,
    #[serde(default)]
    profiles: BTreeMap<String, ModelProfile>,
}

/// Returns the active Kestrel workspace data directory (`.kestrel`),
/// automatically falling back to legacy `.harness` if `.kestrel` does not
/// exist yet and `.harness` is already present.
pub fn workspace_data_dir(workspace_root: &Path) -> PathBuf {
    let primary = workspace_root.join(".kestrel");
    if primary.exists() {
        return primary;
    }
    let legacy = workspace_root.join(".harness");
    if legacy.exists() {
        return legacy;
    }
    primary
}

impl HarnessConfig {
    pub fn load(explicit_path: Option<&Path>, workspace_root: &Path) -> Result<Self> {
        let mut cfg = Self::default();

        if let Some(conf_dir) = dirs::config_dir() {
            // Load legacy global config first, then primary Kestrel config so Kestrel overrides legacy.
            let legacy_global_dir = conf_dir.join("coding-agent-harness");
            crate::llm::load_dotenv_path(&legacy_global_dir.join(".env"));
            let legacy_global_path = legacy_global_dir.join("harness.toml");
            if legacy_global_path.is_file() {
                cfg.merge_file(&legacy_global_path)?;
            }

            let global_dir = conf_dir.join("kestrel");
            crate::llm::load_dotenv_path(&global_dir.join(".env"));
            let global_path = global_dir.join("kestrel.toml");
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

        // Load legacy local harness.toml first, then primary kestrel.toml.
        let legacy_local_path = workspace_root.join("harness.toml");
        if legacy_local_path.is_file() {
            cfg.merge_file(&legacy_local_path)?;
        }
        let local_path = workspace_root.join("kestrel.toml");
        if local_path.is_file() {
            cfg.merge_file(&local_path)?;
        }

        if let Some(p) = explicit_path {
            cfg.merge_file(p)?;
        }

        if let Some(env_model) = crate::llm::get_env_var("KESTREL_MODEL")
            .or_else(|| crate::llm::get_env_var("HARNESS_MODEL"))
        {
            cfg.default_model = env_model;
        }

        Ok(cfg)
    }

    fn merge_file(&mut self, path: &Path) -> Result<()> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed reading config file {}", path.display()))?;
        let parsed: PartialHarnessConfig =
            toml::from_str(&raw).with_context(|| format!("invalid TOML in {}", path.display()))?;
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
        for ct in parsed.custom_tools {
            self.custom_tools
                .retain(|existing| existing.name != ct.name);
            self.custom_tools.push(ct);
        }
        for sa in parsed.subagents {
            self.subagents.retain(|existing| existing.name != sa.name);
            self.subagents.push(sa);
        }
        for ls in parsed.lsp_servers {
            self.lsp_servers
                .retain(|existing| !existing.language.eq_ignore_ascii_case(&ls.language));
            self.lsp_servers.push(ls);
        }
        self.hooks.extend(parsed.hooks);
        for cat in parsed.plugin_catalogs {
            if !self.plugin_catalogs.contains(&cat) {
                self.plugin_catalogs.push(cat);
            }
        }
        Ok(())
    }

    /// Instantiates all declarative `[[custom_tools]]` from config.
    pub fn build_custom_tools(&self) -> Vec<std::sync::Arc<dyn Tool>> {
        self.custom_tools
            .iter()
            .filter_map(CustomToolConfig::build_tool)
            .collect()
    }

    /// Persists a user-defined declarative tool into `[[custom_tools]]` in `harness.toml`.
    pub fn add_custom_tool(path: &Path, tool: CustomToolConfig) -> Result<()> {
        let mut doc: toml::Table = if path.is_file() {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("failed reading {}", path.display()))?;
            toml::from_str(&raw).with_context(|| format!("invalid TOML in {}", path.display()))?
        } else {
            toml::Table::new()
        };

        let arr_val = doc
            .entry("custom_tools".to_string())
            .or_insert_with(|| toml::Value::Array(Vec::new()));
        let arr = arr_val
            .as_array_mut()
            .ok_or_else(|| anyhow::anyhow!("custom_tools in {} is not an array", path.display()))?;
        arr.retain(|item| item.get("name").and_then(|v| v.as_str()) != Some(tool.name.as_str()));
        let serialized =
            toml::Value::try_from(tool).context("failed serializing custom tool to TOML")?;
        arr.push(serialized);

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, toml::to_string_pretty(&doc)?)
            .with_context(|| format!("failed writing {}", path.display()))?;
        Ok(())
    }

    /// Removes a declarative tool by name from `[[custom_tools]]` in `harness.toml`.
    pub fn remove_custom_tool(path: &Path, name: &str) -> Result<bool> {
        if !path.is_file() {
            return Ok(false);
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed reading {}", path.display()))?;
        let mut doc: toml::Table =
            toml::from_str(&raw).with_context(|| format!("invalid TOML in {}", path.display()))?;
        let removed = if let Some(arr) = doc.get_mut("custom_tools").and_then(|v| v.as_array_mut())
        {
            let before = arr.len();
            arr.retain(|item| item.get("name").and_then(|v| v.as_str()) != Some(name));
            arr.len() != before
        } else {
            false
        };
        if removed {
            std::fs::write(path, toml::to_string_pretty(&doc)?)
                .with_context(|| format!("failed writing {}", path.display()))?;
        }
        Ok(removed)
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
            let api_key = cli_api_key.or_else(|| prof.api_key.clone()).or_else(|| {
                prof.api_key_env
                    .as_deref()
                    .and_then(crate::llm::get_env_var)
            });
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
            out.push(conf_dir.join("kestrel").join("kestrel.toml"));
            let legacy_global = conf_dir.join("coding-agent-harness").join("harness.toml");
            if legacy_global.is_file() {
                out.push(legacy_global);
            }
        }
        out.push(workspace_root.join("kestrel.toml"));
        let legacy_local = workspace_root.join("harness.toml");
        if legacy_local.is_file() {
            out.push(legacy_local);
        }
        out.push(workspace_root.join(".env"));
        out
    }

    /// Returns the default user-level `kestrel.toml` path for saving custom models and tools.
    pub fn default_user_config_path(workspace_root: &Path, local: bool) -> PathBuf {
        if local {
            return workspace_root.join("kestrel.toml");
        }
        if let Some(conf_dir) = dirs::config_dir() {
            conf_dir.join("kestrel").join("kestrel.toml")
        } else {
            workspace_root.join("kestrel.toml")
        }
    }

    /// Returns both primary (`kestrel.toml`) and legacy (`harness.toml`) config paths for
    /// removing custom model aliases or tools so entries in loaded legacy files are cleaned up.
    pub fn user_config_removal_paths(workspace_root: &Path, local: bool) -> Vec<PathBuf> {
        if local {
            return vec![
                workspace_root.join("kestrel.toml"),
                workspace_root.join("harness.toml"),
            ];
        }
        if let Some(conf_dir) = dirs::config_dir() {
            vec![
                conf_dir.join("kestrel").join("kestrel.toml"),
                conf_dir.join("coding-agent-harness").join("harness.toml"),
            ]
        } else {
            vec![
                workspace_root.join("kestrel.toml"),
                workspace_root.join("harness.toml"),
            ]
        }
    }

    /// Returns all curated built-in models merged with user-added `[profiles.*]` models.
    pub fn all_models(&self) -> Vec<CatalogItem> {
        let mut items: Vec<CatalogItem> = builtin_model_catalog()
            .into_iter()
            .map(|e| CatalogItem {
                spec: e.spec.to_string(),
                alias: None,
                provider: e.provider,
                family: e.family.to_string(),
                context_window: e.context_window,
                notes: e.notes.to_string(),
                is_custom: false,
            })
            .collect();

        for (alias, prof) in &self.profiles {
            let full_spec = match (&prof.provider, &prof.model) {
                (Some(p), Some(m)) => format!("{p}/{m}"),
                (None, Some(m)) => m.clone(),
                _ => alias.clone(),
            };
            let parsed = ModelSpec::parse(&full_spec);
            let caps = ModelCapabilities::infer(&parsed);
            let ctx = prof.context_window.unwrap_or(caps.context_window);
            let notes = prof.notes.clone().unwrap_or_else(|| {
                if let Some(ref url) = prof.base_url {
                    format!("Custom model ({url})")
                } else {
                    "User-added custom model".to_string()
                }
            });
            items.push(CatalogItem {
                spec: full_spec,
                alias: Some(alias.clone()),
                provider: parsed.provider,
                family: format!("Custom ({})", parsed.provider),
                context_window: ctx,
                notes,
                is_custom: true,
            });
        }
        items
    }

    /// Persists a user-added model profile into the given `harness.toml` file without
    /// overwriting unrelated settings in that file.
    pub fn add_custom_model(path: &Path, alias: &str, profile: ModelProfile) -> Result<()> {
        let mut doc: toml::Table = if path.is_file() {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("failed reading {}", path.display()))?;
            toml::from_str(&raw).with_context(|| format!("invalid TOML in {}", path.display()))?
        } else {
            toml::Table::new()
        };

        let profiles_val = doc
            .entry("profiles".to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let profiles_tbl = profiles_val
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("[profiles] in {} is not a table", path.display()))?;
        let serialized = toml::Value::try_from(profile)
            .context("failed serializing custom model profile to TOML")?;
        profiles_tbl.insert(alias.to_string(), serialized);

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let rendered = toml::to_string_pretty(&doc)?;
        std::fs::write(path, rendered)
            .with_context(|| format!("failed writing {}", path.display()))?;
        Ok(())
    }

    /// Removes a user-added model profile from `harness.toml`. Returns `true` if removed.
    pub fn remove_custom_model(path: &Path, alias: &str) -> Result<bool> {
        if !path.is_file() {
            return Ok(false);
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed reading {}", path.display()))?;
        let mut doc: toml::Table =
            toml::from_str(&raw).with_context(|| format!("invalid TOML in {}", path.display()))?;
        let removed = doc
            .get_mut("profiles")
            .and_then(|v| v.as_table_mut())
            .and_then(|t| t.remove(alias))
            .is_some();
        if removed {
            let rendered = toml::to_string_pretty(&doc)?;
            std::fs::write(path, rendered)
                .with_context(|| format!("failed writing {}", path.display()))?;
        }
        Ok(removed)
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
        assert_eq!(
            opts.extra_headers.get("X-Org").map(String::as_str),
            Some("acme")
        );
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
        assert_eq!(
            parsed.get("NVIDIA_API_KEY").map(String::as_str),
            Some("nvapi-abc123")
        );
        assert_eq!(
            parsed.get("SINGLE").map(String::as_str),
            Some("hello world # not a comment")
        );
        assert_eq!(
            parsed.get("UNQUOTED").map(String::as_str),
            Some("plain_val")
        );
        assert!(!parsed.contains_key("EMPTY"));
    }
}
