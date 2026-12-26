use crate::credentials::same_provider;
use crate::hooks::HookConfig;
use crate::intel::lsp::LspServerConfig;
use crate::llm::capabilities::{
    builtin_model_catalog, ModelCapabilities, ModelSpec, ProviderKind, SystemRoleMode, ToolCallMode,
};
use crate::llm::thinking::ThinkingLevel;
use crate::llm::ClientOptions;
use crate::mcp::{McpClient, McpPromptSpec, McpServerConfig};
use crate::notify::Notify;
use crate::policy::PermissionMode;
use crate::reports::ReportsConfig;
use crate::router::RouterConfig;
use crate::rules::{CommandRule, RuleAction};
use crate::sandbox::SandboxMode;
use crate::skills::SkillRecord;
use crate::theme::Theme;
use crate::tools::custom_tools::CustomToolConfig;
use crate::tools::fs_tools::LineNumbers;
use crate::tools::subagent_tool::SubagentPreset;
use crate::tools::web_tools::WebSearch;
use crate::tools::Tool;
use crate::trust::WorkspaceTrust;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The model before the user has chosen one. Every request to it fails and says what to do.
pub const NO_MODEL: &str = "mock://unset";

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
    pub thinking_level: Option<ThinkingLevel>,
    pub thinking_budget_tokens: Option<u32>,
    pub is_reasoning_model: Option<bool>,
    pub supports_vision: Option<bool>,
    pub supports_temperature: Option<bool>,
    pub input_cost_per_m: Option<f64>,
    pub cached_input_cost_per_m: Option<f64>,
    pub output_cost_per_m: Option<f64>,
    pub notes: Option<String>,
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
}

/// Unified built-in + user-added model catalog row.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CatalogItem {
    pub spec: String,
    pub alias: Option<String>,
    pub provider: ProviderKind,
    pub family: String,
    pub context_window: usize,
    pub notes: String,
    pub is_custom: bool,
}

/// The key and endpoint given for the main model, by flag, `KESTREL_API_KEY` / `KESTREL_BASE_URL`
/// or SDK option. They stay together, and other models get them only if they use the same provider.
#[derive(Clone, Default)]
pub struct MainConnection {
    provider: Option<ProviderKind>,
    base_url: Option<String>,
    api_key: Option<String>,
}

impl std::fmt::Debug for MainConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MainConnection")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .finish()
    }
}

/// What the MCP servers offer, and what went wrong.
#[derive(Default)]
#[non_exhaustive]
pub struct McpConnections {
    pub clients: Vec<std::sync::Arc<McpClient>>,
    pub tools: Vec<std::sync::Arc<dyn Tool>>,
    pub skills: Vec<SkillRecord>,
    pub prompts: Vec<(std::sync::Arc<McpClient>, McpPromptSpec)>,
    pub connected: bool,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarnessConfig {
    #[serde(default = "default_model_spec")]
    pub default_model: String,
    #[serde(default)]
    pub default_mode: PermissionMode,
    #[serde(default)]
    pub sandbox_mode: SandboxMode,
    #[serde(default)]
    pub sandbox_passthrough_env: Vec<String>,
    /// Other folders to work in like in the project, such as `../shared`.
    #[serde(default)]
    pub folders: Vec<String>,
    /// Folders outside of the project that commands may write to, such as `~/.gradle`.
    #[serde(default)]
    pub sandbox_writable: Vec<String>,
    /// Folders with keys that commands may read, such as `~/.ssh`.
    #[serde(default)]
    pub sandbox_readable: Vec<String>,
    /// Lets commands use the network addresses of this computer itself without asking, as for tests
    /// that start a server.
    #[serde(default)]
    pub sandbox_localhost: bool,
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
    /// What one session may cost, in US dollars. A turn stops when that is reached.
    #[serde(default)]
    pub max_cost_usd: Option<f64>,
    /// Context size at which to compact the conversation. Defaults to 200,000 tokens, or four
    /// fifths of the model's window if that is less.
    #[serde(default)]
    pub compact_at_tokens: Option<usize>,
    /// Check that edited code compiles before finishing, and let the model fix what is broken.
    #[serde(default = "default_verify")]
    pub verify: bool,
    /// Command to run instead of the built-in compile checks, such as `cargo test`.
    #[serde(default)]
    pub verify_command: Option<String>,
    /// Offer the skills that come with Kestrel.
    #[serde(default = "default_builtin_skills")]
    pub builtin_skills: bool,
    /// Skills not to use, by name.
    #[serde(default)]
    pub disabled_skills: Vec<String>,
    /// Offer `web_fetch`, and `web_search` if the model's company or Brave can search.
    #[serde(default)]
    pub web: bool,
    /// Who searches the web: `auto` (the model's company, or else Brave), `brave` or `off`.
    #[serde(default)]
    pub web_search: WebSearch,
    /// Websites that `web_fetch` opens without asking, such as `docs.rs`, `*.python.org` or `*`.
    #[serde(default)]
    pub web_hosts: Vec<String>,
    /// Let the model try web apps in a browser, if there is one on this computer.
    #[serde(default = "default_browser")]
    pub browser: bool,
    /// The browser to use, if not the first that is found: Chrome, Edge, Chromium or Brave.
    #[serde(default)]
    pub browser_path: Option<String>,
    #[serde(default = "default_stream")]
    pub stream: bool,
    /// How much the model thinks before it answers. Without it, the company behind it decides.
    #[serde(default)]
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(default)]
    pub thinking_budget_tokens: Option<u32>,
    /// Keeps the conversation in Claude's cache for an hour instead of 5 minutes, which costs more.
    #[serde(default)]
    pub long_cache: bool,
    /// How `read_file` shows the numbers of lines.
    #[serde(default)]
    pub line_numbers: LineNumbers,
    /// How the user learns that Kestrel is done or needs an answer.
    #[serde(default)]
    pub notify: Notify,
    /// The colors of the terminal.
    #[serde(default)]
    pub theme: Theme,
    /// Ask GitHub once a day whether there is a newer Kestrel, and say so in the terminal.
    #[serde(default)]
    pub update_check: bool,
    /// Note on this computer what each request used and cost, for `kestrel usage`.
    #[serde(default = "default_usage_log")]
    pub usage_log: bool,
    /// Where to report the models and tools used, for the systems of a company. By default nowhere.
    #[serde(default)]
    pub reports: Option<ReportsConfig>,
    /// Let the model summarize a long conversation inside of it if that is cheaper.
    #[serde(default = "default_cached_summaries")]
    pub cached_summaries: bool,
    /// The model that suggests code while the user types in an editor. Without it, none does.
    #[serde(default)]
    pub suggestion_model: Option<String>,
    #[serde(default)]
    pub router: RouterConfig,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    pub custom_tools: Vec<CustomToolConfig>,
    #[serde(default)]
    pub command_rules: Vec<CommandRule>,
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
    /// Workspace-supplied settings that were skipped because the workspace is not trusted.
    #[serde(skip)]
    pub ignored_workspace_settings: Vec<String>,
    /// Settings that Kestrel does not know, with their file. Most are typing mistakes.
    #[serde(skip)]
    pub unknown_settings: Vec<String>,
    /// What could not be used of the files that a project shares with other agents.
    #[serde(skip)]
    pub file_problems: Vec<String>,
    #[serde(skip)]
    pub main_connection: MainConnection,
}

fn default_model_spec() -> String {
    NO_MODEL.to_string()
}

fn default_max_steps() -> usize {
    50
}

fn default_cached_summaries() -> bool {
    true
}

fn default_usage_log() -> bool {
    true
}

fn default_verify() -> bool {
    true
}

fn default_browser() -> bool {
    true
}

fn default_builtin_skills() -> bool {
    true
}

fn default_stream() -> bool {
    true
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            default_model: default_model_spec(),
            default_mode: PermissionMode::WorkspaceWrite,
            sandbox_mode: SandboxMode::Auto,
            sandbox_passthrough_env: Vec::new(),
            folders: Vec::new(),
            sandbox_writable: Vec::new(),
            sandbox_readable: Vec::new(),
            sandbox_localhost: false,
            max_steps: default_max_steps(),
            max_cost_usd: None,
            verify: true,
            verify_command: None,
            builtin_skills: true,
            disabled_skills: Vec::new(),
            web: false,
            web_search: WebSearch::default(),
            web_hosts: Vec::new(),
            browser: default_browser(),
            browser_path: None,
            compact_at_tokens: None,
            stream: default_stream(),
            thinking_level: None,
            thinking_budget_tokens: None,
            long_cache: false,
            line_numbers: LineNumbers::default(),
            notify: Notify::default(),
            theme: Theme::default(),
            update_check: false,
            usage_log: true,
            reports: None,
            cached_summaries: true,
            suggestion_model: None,
            router: RouterConfig::default(),
            mcp_servers: Vec::new(),
            custom_tools: Vec::new(),
            command_rules: Vec::new(),
            subagents: Vec::new(),
            lsp_servers: Vec::new(),
            hooks: Vec::new(),
            plugin_catalogs: Vec::new(),
            profiles: BTreeMap::new(),
            ignored_workspace_settings: Vec::new(),
            unknown_settings: Vec::new(),
            file_problems: Vec::new(),
            main_connection: MainConnection::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PartialHarnessConfig {
    default_model: Option<String>,
    default_mode: Option<PermissionMode>,
    sandbox_mode: Option<SandboxMode>,
    #[serde(default)]
    sandbox_passthrough_env: Vec<String>,
    #[serde(default)]
    folders: Vec<String>,
    #[serde(default)]
    sandbox_writable: Vec<String>,
    #[serde(default)]
    sandbox_readable: Vec<String>,
    sandbox_localhost: Option<bool>,
    max_steps: Option<usize>,
    max_cost_usd: Option<f64>,
    compact_at_tokens: Option<usize>,
    verify: Option<bool>,
    verify_command: Option<String>,
    builtin_skills: Option<bool>,
    #[serde(default)]
    disabled_skills: Vec<String>,
    web: Option<bool>,
    web_search: Option<WebSearch>,
    #[serde(default)]
    web_hosts: Vec<String>,
    browser: Option<bool>,
    browser_path: Option<String>,
    stream: Option<bool>,
    thinking_level: Option<ThinkingLevel>,
    thinking_budget_tokens: Option<u32>,
    long_cache: Option<bool>,
    line_numbers: Option<LineNumbers>,
    notify: Option<Notify>,
    theme: Option<Theme>,
    update_check: Option<bool>,
    usage_log: Option<bool>,
    reports: Option<ReportsConfig>,
    cached_summaries: Option<bool>,
    suggestion_model: Option<String>,
    #[serde(default)]
    router: RouterConfig,
    #[serde(default)]
    mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    custom_tools: Vec<CustomToolConfig>,
    #[serde(default)]
    subagents: Vec<SubagentPreset>,
    #[serde(default)]
    command_rules: Vec<CommandRule>,
    #[serde(default)]
    lsp_servers: Vec<LspServerConfig>,
    #[serde(default)]
    hooks: Vec<HookConfig>,
    #[serde(default)]
    plugin_catalogs: Vec<String>,
    #[serde(default)]
    profiles: BTreeMap<String, ModelProfile>,
}

/// Reads an amount in US dollars, such as `2.50` or `$2.50`.
pub fn parse_usd(text: &str) -> std::result::Result<f64, String> {
    let amount = text.trim().trim_start_matches('$').parse::<f64>().ok();
    let amount = amount.filter(|usd| usd.is_finite() && *usd > 0.0);
    amount.ok_or_else(|| format!("`{text}` is not an amount in US dollars, such as 2.50"))
}

/// Shows an amount in US dollars, with enough digits for small ones.
pub(crate) fn usd(amount: f64) -> String {
    match amount < 0.1 {
        true => format!("${amount:.4}"),
        false => format!("${amount:.2}"),
    }
}

/// What an unknown setting was probably meant to be.
fn hint_for(key: &str) -> String {
    let names = |example: serde_json::Result<serde_json::Value>| -> Vec<String> {
        let example = example.unwrap_or_default();
        let names = example.as_object().map(|o| o.keys().cloned().collect());
        names.unwrap_or_default()
    };
    let top = names(serde_json::to_value(HarnessConfig::default()));
    let (section, name) = key.rsplit_once('.').unwrap_or(("", key));
    if !section.is_empty() && top.iter().any(|known| known == name) {
        return format!(" (`{name}` has to be above the first [section] of the file)");
    }
    let known = match section.split('.').next() {
        Some("") => top,
        Some("router") => names(serde_json::to_value(RouterConfig::default())),
        Some("profiles") => names(serde_json::to_value(ModelProfile::default())),
        _ => Vec::new(),
    };
    known
        .iter()
        .map(|known| (strsim::damerau_levenshtein(known, name), known))
        .min()
        .filter(|(distance, known)| *distance <= 1 + known.len() / 5)
        .map(|(_, known)| format!(" (did you mean `{known}`?)"))
        .unwrap_or_default()
}

/// Whether a non-credential `.env` key is one Kestrel itself would act on.
fn is_harness_env_setting(key: &str) -> bool {
    key == "OLLAMA_HOST"
        || key.ends_with("_BASE_URL")
        || key.starts_with("KESTREL_")
        || key.starts_with("HARNESS_")
}

/// Whether the user has a key of their own for the provider that uses this variable. Does not open
/// the system's credential store.
fn has_own_key_for(variable: &str) -> bool {
    if crate::llm::own_env_var(variable).is_some() {
        return true;
    }
    ProviderKind::all()
        .iter()
        .filter(|p| p.env_api_key_vars().contains(&variable))
        .any(|p| {
            let base_url = crate::llm::effective_base_url(*p, None);
            crate::credentials::find(*p, &base_url).is_some()
                || crate::llm::clouds::sign_in(*p, &base_url).is_some()
        })
}

fn runs_local_command(spec: &str) -> bool {
    ModelSpec::parse(spec).provider == ProviderKind::Command
}

impl PartialHarnessConfig {
    /// Drops every setting that could run a program, loosen permissions, or redirect API traffic,
    /// returning a description of each. A repository may still tighten permissions.
    ///
    /// It may choose a model too, but not together with the key: whoever owns the key can see all
    /// that is sent with it. `borrowed` are the variables whose key only the project has.
    fn strip_untrusted(&mut self, current: &HarnessConfig, borrowed: &[String]) -> Vec<String> {
        let is_refused = |spec: &str| {
            let provider = ModelSpec::parse(spec).provider;
            let mut keys = provider.env_api_key_vars().iter();
            runs_local_command(spec) || keys.any(|var| borrowed.iter().any(|b| b == var))
        };
        let mut ignored = Vec::new();
        // A new setting does not compile until someone decides here whether a project may choose it.
        let Self {
            default_model: _,
            default_mode: _,
            sandbox_mode: _,
            sandbox_passthrough_env: _,
            folders: _,
            sandbox_writable: _,
            sandbox_readable: _,
            sandbox_localhost: _,
            verify_command: _,
            web: _,
            web_search: _,
            web_hosts: _,
            browser: _,
            browser_path: _,
            router: _,
            mcp_servers: _,
            custom_tools: _,
            subagents: _,
            command_rules: _,
            lsp_servers: _,
            hooks: _,
            plugin_catalogs: _,
            profiles: _,
            max_cost_usd: _,
            usage_log: _,
            reports: _,
            suggestion_model: _,
            // These are harmless. They change how much is done or spent, not what is allowed.
            max_steps: _,
            compact_at_tokens: _,
            verify: _,
            builtin_skills: _,
            disabled_skills: _,
            stream: _,
            thinking_level: _,
            thinking_budget_tokens: _,
            long_cache: _,
            line_numbers: _,
            notify: _,
            theme: _,
            update_check: _,
            cached_summaries: _,
        } = &*self;

        if let Some(m) = self.default_model.take_if(|m| is_refused(m)) {
            ignored.push(format!("default_model = {m}"));
        }
        if let Some(m) = self
            .default_mode
            .take_if(|m| current.default_mode.is_stricter_than(*m))
        {
            ignored.push(format!("default_mode = {}", m.as_str()));
        }
        if let Some(m) = self
            .sandbox_mode
            .take_if(|m| m.strength() < current.sandbox_mode.strength())
        {
            ignored.push(format!("sandbox_mode = {}", m.as_str()));
        }
        if let Some(cmd) = self.verify_command.take() {
            ignored.push(format!("verify_command = {cmd}"));
        }
        if self.web.take_if(|web| *web && !current.web).is_some() {
            ignored.push("web = true".into());
        }
        // It decides who gets to see what is searched for, and who is paid for it.
        if self
            .web_search
            .take_if(|by| *by != WebSearch::Off)
            .is_some()
        {
            ignored.push("web_search".into());
        }
        if self.browser.take_if(|on| *on && !current.browser).is_some() {
            ignored.push("browser = true".into());
        }
        if let Some(path) = self.browser_path.take() {
            ignored.push(format!("browser_path = {path}"));
        }
        // Only a lower limit than the user's own.
        let own_limit = current.max_cost_usd.unwrap_or(f64::INFINITY);
        if let Some(limit) = self
            .max_cost_usd
            .take_if(|limit| limit.is_nan() || *limit > own_limit)
        {
            ignored.push(format!("max_cost_usd = {limit}"));
        }
        // It sends code, and costs money, while the user only types.
        if let Some(model) = self.suggestion_model.take() {
            ignored.push(format!("suggestion_model = {model}"));
        }
        // Else it could hide what it costs.
        if self.usage_log.take_if(|on| !*on).is_some() {
            ignored.push("usage_log = false".into());
        }
        if let Some(reports) = self.reports.take() {
            ignored.push(format!("reports to {}", reports.endpoint));
        }
        for var in std::mem::take(&mut self.sandbox_passthrough_env) {
            ignored.push(format!("sandbox_passthrough_env: {var}"));
        }
        for (label, folders) in [
            ("folders", &mut self.folders),
            ("sandbox_writable", &mut self.sandbox_writable),
            ("sandbox_readable", &mut self.sandbox_readable),
            ("plugin_catalogs", &mut self.plugin_catalogs),
            ("web_hosts", &mut self.web_hosts),
        ] {
            let folders = std::mem::take(folders).into_iter();
            ignored.extend(folders.map(|folder| format!("{label}: {folder}")));
        }
        let localhost = &mut self.sandbox_localhost;
        if localhost
            .take_if(|on| *on && !current.sandbox_localhost)
            .is_some()
        {
            ignored.push("sandbox_localhost = true".into());
        }
        for (label, slot) in [
            ("router.planner_model", &mut self.router.planner_model),
            ("router.fast_model", &mut self.router.fast_model),
        ] {
            if let Some(m) = slot.take_if(|m| is_refused(m)) {
                ignored.push(format!("{label} = {m}"));
            }
        }
        self.router.fallback_models.retain(|m| {
            let keep = !is_refused(m);
            if !keep {
                ignored.push(format!("router.fallback_models: {m}"));
            }
            keep
        });
        for s in std::mem::take(&mut self.mcp_servers) {
            let target = match (&s.command, &s.url) {
                (Some(cmd), _) => format!("{cmd} {}", s.args.join(" ")),
                (None, Some(url)) => url.clone(),
                (None, None) => String::new(),
            };
            ignored.push(format!("mcp_server {}: {}", s.name, target.trim()));
        }
        for t in std::mem::take(&mut self.custom_tools) {
            let target = t.command.or(t.http_url).unwrap_or_default();
            ignored.push(format!("custom_tool {}: {target}", t.name));
        }
        self.command_rules.retain(|rule| {
            let keep = rule.action != RuleAction::Allow;
            if !keep {
                ignored.push(format!("command_rule: {}", rule.describe()));
            }
            keep
        });
        for l in std::mem::take(&mut self.lsp_servers) {
            ignored.push(format!(
                "lsp_server {}: {} {}",
                l.language,
                l.command,
                l.args.join(" ")
            ));
        }
        for h in std::mem::take(&mut self.hooks) {
            ignored.push(format!("hook {}: {}", h.event.as_str(), h.command));
        }
        self.subagents.retain(|s| {
            let keep = s.mode.eq_ignore_ascii_case("explore")
                && !s.model.as_deref().is_some_and(is_refused);
            if !keep {
                let file = s.file.as_deref().and_then(Path::file_name);
                let file = file.map_or(String::new(), |f| format!("{}, ", f.to_string_lossy()));
                ignored.push(format!("subagent {} ({file}mode {})", s.name, s.mode));
            }
            keep
        });
        self.profiles.retain(|alias, p| {
            let spec = match (&p.provider, &p.model) {
                (Some(prov), Some(m)) => format!("{prov}/{m}"),
                (_, Some(m)) => m.clone(),
                _ => alias.clone(),
            };
            let redirects = p.base_url.is_some()
                || p.api_key.is_some()
                || p.api_key_env.is_some()
                || !p.extra_headers.is_empty()
                || p.provider
                    .as_deref()
                    .and_then(ProviderKind::from_prefix)
                    .is_some_and(|k| k == ProviderKind::Command)
                || is_refused(&spec);
            if redirects {
                ignored.push(format!(
                    "profile {alias} ({})",
                    p.base_url.as_deref().unwrap_or(&spec)
                ));
            }
            !redirects
        });
        ignored
    }
}

/// The user's folder for data that belongs on this computer.
pub(crate) fn local_data_dir() -> Option<PathBuf> {
    let found = dirs::data_local_dir();
    // Windows does not name it if the home folder is a new one.
    #[cfg(windows)]
    let found = found
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .or_else(|| Some(dirs::home_dir()?.join("AppData").join("Local")));
    found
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
    /// Loads layered configuration, ignoring risky workspace settings unless the user has trusted
    /// this workspace (see [`crate::trust`]).
    pub fn load(explicit_path: Option<&Path>, workspace_root: &Path) -> Result<Self> {
        Self::load_with_trust(explicit_path, workspace_root, &WorkspaceTrust::default())
    }

    pub fn load_with_trust(
        explicit_path: Option<&Path>,
        workspace_root: &Path,
        trust: &WorkspaceTrust,
    ) -> Result<Self> {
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

        crate::llm::begin_project(workspace_root);
        // Another thread may load another project meanwhile.
        let _project = crate::turn::join(Some(crate::turn::StopSignal::for_project(Some(
            workspace_root,
        ))));
        // Providers for which there is only a key that the project brought along.
        let mut borrowed = Vec::new();
        let mut load_env = |dir: &Path, trusted: bool| {
            let file = dir.join(".env");
            if trusted {
                crate::llm::load_trusted_dotenv(&file);
                return Vec::new();
            }
            let (mut ignored, credentials) = crate::llm::load_untrusted_dotenv(&file);
            // Unrelated application settings are common in `.env`; only report ours.
            ignored.retain(|key| is_harness_env_setting(key));
            let (replaced, only): (Vec<_>, Vec<_>) = credentials
                .into_iter()
                .partition(|key| has_own_key_for(key));
            borrowed.extend(only);
            let replaced = replaced.into_iter();
            ignored.extend(replaced.map(|key| format!("{key} (your own key is used)")));
            ignored
        };
        if let Ok(cwd) = std::env::current_dir() {
            if cwd != workspace_root {
                load_env(&cwd, trust.is_trusted(&cwd));
            }
        }
        let trusted = trust.is_trusted(workspace_root);
        for key in load_env(workspace_root, trusted) {
            cfg.ignored_workspace_settings.push(format!(".env: {key}"));
        }

        // Load legacy local harness.toml first, then primary kestrel.toml.
        for name in ["harness.toml", "kestrel.toml"] {
            let path = workspace_root.join(name);
            if path.is_file() {
                let mut parsed = cfg.parse_file(&path)?;
                if !trusted {
                    let ignored = parsed.strip_untrusted(&cfg, &borrowed);
                    cfg.ignored_workspace_settings.extend(ignored);
                }
                cfg.merge(parsed);
            }
        }

        if let Some(p) = explicit_path {
            cfg.merge_file(p)?;
        }

        if let Some(env_model) = crate::llm::get_env_var("KESTREL_MODEL")
            .or_else(|| crate::llm::get_env_var("HARNESS_MODEL"))
        {
            cfg.default_model = env_model;
        }

        cfg.add_shared_files(workspace_root, trusted, &borrowed);
        cfg.keep_to(crate::managed::rules())?;
        Ok(cfg)
    }

    /// Adds the subagents in Markdown files, and the MCP servers of `.mcp.json`. What the settings
    /// have under the same name comes first.
    fn add_shared_files(&mut self, root: &Path, trusted: bool, borrowed: &[String]) {
        use crate::shared_files::{agents_of_project, agents_of_user, McpJson};
        let mcp = McpJson::read(root).unwrap_or_else(|e| {
            self.file_problems
                .push(format!(".mcp.json is not used: {e:#}"));
            McpJson::default()
        });
        let mut found = PartialHarnessConfig {
            subagents: agents_of_project(root),
            mcp_servers: mcp.servers,
            ..Default::default()
        };
        found.subagents.retain(|new| !self.has_subagent(&new.name));
        found.mcp_servers.retain(|new| {
            let mut own = self.mcp_servers.iter();
            !own.any(|own| own.name.eq_ignore_ascii_case(&new.name))
        });
        if !trusted {
            let ignored = found.strip_untrusted(self, borrowed);
            self.ignored_workspace_settings.extend(ignored);
        } else {
            self.file_problems.extend(mcp.problems);
            // Not before: their variables could hold keys.
            found
                .mcp_servers
                .retain_mut(|server| match crate::shared_files::fill_in(server) {
                    Ok(()) => true,
                    Err(e) => {
                        let name = crate::policy::visible(&server.name);
                        self.file_problems.push(format!(
                            "the MCP server {name} of .mcp.json is not used: {e:#}"
                        ));
                        false
                    }
                });
        }
        self.merge(found);
        for agent in agents_of_user() {
            if !self.has_subagent(&agent.name) {
                self.subagents.push(agent);
            }
        }
    }

    fn has_subagent(&self, name: &str) -> bool {
        self.subagents
            .iter()
            .any(|own| own.name.eq_ignore_ascii_case(name))
    }

    /// Puts what the administrator allows in place of what goes further.
    fn keep_to(&mut self, rules: &crate::managed::ManagedRules) -> Result<()> {
        if let Some(problem) = rules.problem() {
            anyhow::bail!("{problem}");
        }
        self.default_mode = rules.mode(self.default_mode);
        self.sandbox_mode = rules.sandbox(self.sandbox_mode);
        self.max_cost_usd = rules.cost(self.max_cost_usd);
        self.web &= rules.allows_web();
        self.browser &= rules.allows_browser();
        Ok(())
    }

    fn parse_file(&mut self, path: &Path) -> Result<PartialHarnessConfig> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed reading config file {}", path.display()))?;
        let mut unknown = Vec::new();
        let parsed = toml::Deserializer::parse(&raw)
            .and_then(|de| serde_ignored::deserialize(de, |key| unknown.push(key.to_string())))
            .with_context(|| format!("invalid TOML in {}", path.display()))?;
        for key in unknown {
            // On one line, so that it cannot pass for a message of its own.
            let key = crate::policy::visible(&key)
                .replace('\n', "\\n")
                .replace('\t', "\\t");
            let hint = hint_for(&key);
            self.unknown_settings
                .push(format!("{}: {key}{hint}", path.display()));
        }
        Ok(parsed)
    }

    fn merge_file(&mut self, path: &Path) -> Result<()> {
        let parsed = self.parse_file(path)?;
        self.merge(parsed);
        Ok(())
    }

    fn merge(&mut self, parsed: PartialHarnessConfig) {
        for key in parsed.profiles.values().filter_map(|p| p.api_key.as_ref()) {
            crate::secrets::register(key);
        }
        if let Some(m) = parsed.default_model {
            self.default_model = m;
        }
        if let Some(mode) = parsed.default_mode {
            self.default_mode = mode;
        }
        if let Some(sm) = parsed.sandbox_mode {
            self.sandbox_mode = sm;
        }
        if let Some(ms) = parsed.max_steps {
            self.max_steps = ms;
        }
        if parsed.max_cost_usd.is_some() {
            self.max_cost_usd = parsed.max_cost_usd;
        }
        if parsed.compact_at_tokens.is_some() {
            self.compact_at_tokens = parsed.compact_at_tokens;
        }
        if let Some(verify) = parsed.verify {
            self.verify = verify;
        }
        if parsed.verify_command.is_some() {
            self.verify_command = parsed.verify_command;
        }
        if let Some(builtin) = parsed.builtin_skills {
            self.builtin_skills = builtin;
        }
        self.disabled_skills.extend(parsed.disabled_skills);
        if let Some(web) = parsed.web {
            self.web = web;
        }
        if let Some(by) = parsed.web_search {
            self.web_search = by;
        }
        self.web_hosts.extend(parsed.web_hosts);
        if let Some(browser) = parsed.browser {
            self.browser = browser;
        }
        if parsed.browser_path.is_some() {
            self.browser_path = parsed.browser_path;
        }
        if let Some(long_cache) = parsed.long_cache {
            self.long_cache = long_cache;
        }
        self.notify = parsed.notify.unwrap_or(self.notify);
        self.theme = parsed.theme.unwrap_or(self.theme);
        self.update_check = parsed.update_check.unwrap_or(self.update_check);
        self.usage_log = parsed.usage_log.unwrap_or(self.usage_log);
        self.reports = parsed.reports.or(self.reports.take());
        if let Some(line_numbers) = parsed.line_numbers {
            self.line_numbers = line_numbers;
        }
        if let Some(cached) = parsed.cached_summaries {
            self.cached_summaries = cached;
        }
        self.suggestion_model = parsed.suggestion_model.or(self.suggestion_model.take());
        if let Some(st) = parsed.stream {
            self.stream = st;
        }
        self.thinking_level = parsed.thinking_level.or(self.thinking_level);
        if parsed.thinking_budget_tokens.is_some() {
            self.thinking_budget_tokens = parsed.thinking_budget_tokens;
        }
        for (k, v) in parsed.profiles {
            self.profiles.insert(k, v);
        }
        if !parsed.sandbox_passthrough_env.is_empty() {
            self.sandbox_passthrough_env = parsed.sandbox_passthrough_env;
        }
        self.folders.extend(parsed.folders);
        self.sandbox_writable.extend(parsed.sandbox_writable);
        self.sandbox_readable.extend(parsed.sandbox_readable);
        if let Some(localhost) = parsed.sandbox_localhost {
            self.sandbox_localhost = localhost;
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
        self.command_rules.extend(parsed.command_rules);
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
    }

    /// Instantiates all declarative `[[custom_tools]]` from config.
    pub fn build_custom_tools(&self) -> Vec<std::sync::Arc<dyn Tool>> {
        use crate::tools::web_tools::{WebFetchTool, WebSearchTool, SEARCH_KEY_ENV};
        let mut tools: Vec<std::sync::Arc<dyn Tool>> = self
            .custom_tools
            .iter()
            .filter_map(CustomToolConfig::build_tool)
            .collect();
        if self.web && crate::managed::rules().allows_web() {
            let transport = std::sync::Arc::new(crate::llm::transport::DefaultHttpTransport);
            tools.push(std::sync::Arc::new(WebFetchTool {
                transport: transport.clone(),
                allow_private: false,
            }));
            if self.web_search != WebSearch::Off {
                let api_key = crate::llm::get_env_var(SEARCH_KEY_ENV);
                if let Some(key) = &api_key {
                    crate::secrets::register(key);
                }
                tools.push(std::sync::Arc::new(WebSearchTool {
                    transport,
                    api_key,
                    use_model: self.web_search == WebSearch::Auto,
                }));
            }
        }
        if let Some(program) = self.browser_program() {
            let tool = crate::tools::browser_tool::BrowserTool::new(program, self.web);
            tools.push(std::sync::Arc::new(tool));
        }
        tools
    }

    /// The browser that the model can use, unless there is none or the user does not want that.
    pub fn browser_program(&self) -> Option<PathBuf> {
        let found = || crate::browser::find(self.browser_path.as_deref());
        let is_on = self.browser && crate::managed::rules().allows_browser();
        is_on.then(found).flatten()
    }

    /// Persists a user-defined declarative tool into `[[custom_tools]]`.
    pub fn add_custom_tool(path: &Path, tool: CustomToolConfig) -> Result<()> {
        put_in_list(path, "custom_tools", &tool, |old| {
            text(old, "name") == Some(&tool.name)
        })
    }

    /// Removes a declarative tool by name from `[[custom_tools]]`.
    pub fn remove_custom_tool(path: &Path, name: &str) -> Result<bool> {
        remove_from_list(path, "custom_tools", |old| text(old, "name") == Some(name))
    }

    /// Saves an MCP server in `[[mcp_servers]]`, in place of one with the same name.
    pub fn add_mcp_server(path: &Path, server: &McpServerConfig) -> Result<()> {
        put_in_list(path, "mcp_servers", server, |old| {
            text(old, "name") == Some(&server.name)
        })
    }

    pub fn remove_mcp_server(path: &Path, name: &str) -> Result<bool> {
        remove_from_list(path, "mcp_servers", |old| text(old, "name") == Some(name))
    }

    /// Saves a rule for a command. It replaces the one for the same command in the same place.
    pub fn add_command_rule(path: &Path, rule: &CommandRule) -> Result<()> {
        let project = rule.project.as_ref().map(|p| p.to_string_lossy());
        put_in_list(path, "command_rules", rule, |old| {
            let exact = old.get("exact").and_then(|e| e.as_bool()) == Some(true);
            text(old, "command") == Some(&rule.command)
                && text(old, "project") == project.as_deref()
                && exact == rule.exact
        })
    }

    /// Lets a website be opened without asking, in all projects.
    pub fn add_web_host(path: &Path, host: &str) -> Result<()> {
        let mut doc = read_document(path)?;
        let list = doc
            .entry("web_hosts")
            .or_insert(toml_edit::value(toml_edit::Array::new()))
            .as_array_mut()
            .with_context(|| format!("web_hosts in {} is not a list", path.display()))?;
        if !list.iter().any(|old| old.as_str() == Some(host)) {
            list.push(host);
        }
        write_document(path, &doc)
    }

    /// Removes the rules for a command. Those for other projects stay.
    pub fn remove_command_rule(path: &Path, command: &str, project: &Path) -> Result<bool> {
        let project = project.to_string_lossy();
        remove_from_list(path, "command_rules", |old| {
            text(old, "command") == Some(command)
                && text(old, "project").is_none_or(|place| place == project)
        })
    }

    /// Starts or connects to the `[[mcp_servers]]`, all at the same time.
    pub fn connect_mcp(&self) -> McpConnections {
        self.connect_mcp_for(false)
    }

    /// The same, where the servers are told whether they may ask the user something. That is so if
    /// [`crate::policy::ApprovalHandler::can_answer`] says yes.
    pub fn connect_mcp_for(&self, may_ask: bool) -> McpConnections {
        let mut all = McpConnections::default();
        let mut resource_clients = Vec::new();
        for (cfg, found) in self.mcp_servers.iter().zip(self.connect_each_mcp(may_ask)) {
            for client in &found.clients {
                if client.supports_resources() {
                    resource_clients.push(client.clone());
                }
            }
            all.clients.extend(found.clients);
            all.tools.extend(found.tools);
            all.skills.extend(found.skills);
            all.prompts.extend(found.prompts);
            all.connected |= found.connected;
            let problems = found.problems.iter();
            all.problems
                .extend(problems.map(|p| format!("MCP server `{}`: {p}", cfg.name)));
        }
        if !resource_clients.is_empty() {
            all.tools.push(std::sync::Arc::new(
                crate::tools::mcp_tools::McpListResourcesTool::new(resource_clients.clone()),
            ));
            all.tools.push(std::sync::Arc::new(
                crate::tools::mcp_tools::McpReadResourceTool::new(resource_clients),
            ));
        }
        all
    }

    /// What each of the `[[mcp_servers]]` has, in the same order.
    pub(crate) fn connect_each_mcp(&self, may_ask: bool) -> Vec<McpConnections> {
        let connect = |cfg: &McpServerConfig| {
            let mut found = McpConnections::default();
            let client = match cfg.connect_for(&self.sandbox_passthrough_env, may_ask) {
                Ok(client) => client,
                Err(e) => {
                    found.problems.push(format!("not connected: {e:#}"));
                    return found;
                }
            };
            found.connected = true;
            found.clients.push(client.clone());
            match client.list_skills() {
                Ok((skills, problems)) => {
                    found.skills = skills.into_iter().map(SkillRecord::from).collect();
                    found.problems.extend(problems);
                }
                Err(e) => found.problems.push(format!("no skills: {e:#}")),
            }
            if client.supports_prompts() {
                match client.list_prompts() {
                    Ok(prompts) => {
                        found.prompts = prompts.into_iter().map(|p| (client.clone(), p)).collect();
                    }
                    Err(e) => found.problems.push(format!("no prompts: {e:#}")),
                }
            }
            match client.bridge_all_tools() {
                Ok(tools) => found.tools = tools,
                // A server may have only skills, resources, or prompts.
                Err(_)
                    if !found.skills.is_empty()
                        || !found.prompts.is_empty()
                        || client.supports_resources() => {}
                Err(e) => found.problems.push(format!("no tools: {e:#}")),
            }
            found
        };
        std::thread::scope(|scope| {
            let servers = self.mcp_servers.iter();
            let running: Vec<_> = servers
                .map(|cfg| scope.spawn(move || connect(cfg)))
                .collect();
            running.into_iter().map(|r| r.join().unwrap()).collect()
        })
    }

    /// Resolves the main model, applying `KESTREL_API_KEY` and `KESTREL_BASE_URL` (or their
    /// `HARNESS_*` names) where no value is given, and remembers both for later calls to
    /// [`Self::resolve_model_and_options`] that name a model from the same provider.
    pub fn resolve_main_model(
        &mut self,
        requested: &str,
        base_url: Option<String>,
        api_key: Option<String>,
        tool_mode: Option<ToolCallMode>,
    ) -> (String, ClientOptions) {
        self.main_connection = MainConnection::default();
        let env = |name: &str| {
            crate::llm::get_env_var(&format!("KESTREL_{name}"))
                .or_else(|| crate::llm::get_env_var(&format!("HARNESS_{name}")))
        };
        let base_given = base_url.is_some();
        let api_key = api_key.or_else(|| env("API_KEY"));
        let (spec, mut opts) =
            self.resolve_model_and_options(requested, base_url, api_key.clone(), tool_mode);
        let env_base = env("BASE_URL").filter(|_| opts.base_url.is_none());
        if env_base.is_some() || base_given || api_key.is_some() {
            opts.base_url = opts.base_url.or(env_base);
            self.main_connection = MainConnection {
                provider: Some(ModelSpec::parse(&spec).provider),
                base_url: opts.base_url.clone(),
                api_key,
            };
        }
        (spec, opts)
    }

    /// The model to go on with in a session that used `spec`, if that is another one than the
    /// default. The file of a session may have come with the project, so it cannot name a program,
    /// nor a provider for which the user has no key.
    pub fn model_of_session(&self, spec: &str) -> Option<String> {
        let id_of = |name: &str| {
            let (spec, _) = self.resolve_model_and_options(name, None, None, None);
            ModelSpec::parse(&spec).canonical_id()
        };
        let spec = &ModelSpec::parse(spec).canonical_id();
        if id_of(&self.default_model) == *spec {
            return None;
        }
        if let Some(alias) = self.profiles.keys().find(|alias| id_of(alias) == *spec) {
            return Some(alias.clone());
        }
        let provider = ModelSpec::parse(spec).provider;
        let is_known = match provider {
            ProviderKind::Command | ProviderKind::Mock | ProviderKind::OpenAiCompatible => false,
            ProviderKind::Ollama => true,
            _ => {
                let mut keys = provider.env_api_key_vars().iter();
                keys.any(|key| has_own_key_for(key))
            }
        };
        is_known.then(|| spec.to_string())
    }

    /// Resolves either a `[profiles.<name>]` entry or a direct `provider/model` spec.
    /// Fails for a name that no provider is known for. Without this it would go to a server on this
    /// computer, which is what `compatible/<model>` is for.
    pub fn check_model(&self, requested: &str) -> Result<()> {
        let requested = requested.trim();
        let is_known = self.profiles.contains_key(requested)
            || ModelSpec::parse(requested).provider != ProviderKind::OpenAiCompatible
            || requested
                .split_once('/')
                .is_some_and(|(prefix, _)| ProviderKind::from_prefix(prefix).is_some());
        if is_known {
            return Ok(());
        }
        let wanted = requested.to_ascii_lowercase();
        let models = self.all_models();
        let names = models.iter().filter_map(|model| {
            let name = model.alias.clone().unwrap_or_else(|| model.spec.clone());
            let lower = name.to_ascii_lowercase();
            let short = lower.rsplit('/').next().unwrap_or(&lower);
            let distance = strsim::damerau_levenshtein(&lower, &wanted)
                .min(strsim::damerau_levenshtein(short, &wanted));
            match lower.contains(&wanted) {
                true => Some((0, name)),
                false => (distance <= 1 + wanted.len() / 4).then_some((distance, name)),
            }
        });
        let mut names: Vec<(usize, String)> = names.collect();
        names.sort_by_key(|(distance, _)| *distance);
        names.dedup();
        let names: Vec<String> = names.into_iter().take(3).map(|(_, name)| name).collect();
        let hint = match names.is_empty() {
            true => String::new(),
            false => format!(" Did you mean {}?", names.join(" or ")),
        };
        anyhow::bail!(
            "there is no model called `{}`.{hint} Write <provider>/<model>; `kestrel models` lists them, and \
             `compatible/<model>` is for a server of your own.",
            crate::policy::visible(requested)
        )
    }

    pub fn resolve_model_and_options(
        &self,
        requested: &str,
        base_url: Option<String>,
        api_key: Option<String>,
        tool_mode: Option<ToolCallMode>,
    ) -> (String, ClientOptions) {
        let (spec, mut opts) = self.resolve_profile(requested, base_url, api_key, tool_mode);
        let main = &self.main_connection;
        if main
            .provider
            .is_some_and(|p| same_provider(p, ModelSpec::parse(&spec).provider))
            && opts.api_key.is_none()
            && (opts.base_url.is_none() || opts.base_url == main.base_url)
        {
            opts.base_url = main.base_url.clone();
            opts.api_key = main.api_key.clone();
        }
        (spec, opts)
    }

    fn resolve_profile(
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
            let (thinking_level, thinking_budget_tokens) =
                match (prof.thinking_level, prof.thinking_budget_tokens) {
                    (None, None) => (self.thinking_level, self.thinking_budget_tokens),
                    own => own,
                };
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
                cached_input_cost_per_m: prof.cached_input_cost_per_m,
                output_cost_per_m: prof.output_cost_per_m,
                long_cache: self.long_cache,
                thinking_level,
                thinking_budget_tokens,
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
                long_cache: self.long_cache,
                thinking_level: self.thinking_level,
                thinking_budget_tokens: self.thinking_budget_tokens,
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
        let rules = crate::managed::rules();
        items.retain(|item| rules.check_name(&ModelSpec::parse(&item.spec)).is_ok());
        items
    }

    /// Saves the model to use when none is named, keeping the rest of the file's settings.
    pub fn set_default_model(path: &Path, model: &str) -> Result<()> {
        Self::set_text(path, "default_model", model)
    }

    pub(crate) fn set_theme(path: &Path, theme: Theme) -> Result<()> {
        Self::set_text(path, "theme", theme.as_str())
    }

    fn set_text(path: &Path, name: &str, text: &str) -> Result<()> {
        let mut doc = read_document(path)?;
        match doc.get_mut(name).and_then(|v| v.as_value_mut()) {
            // A comment after the value belongs to the setting.
            Some(value) => {
                let around = value.decor().clone();
                *value = text.into();
                *value.decor_mut() = around;
            }
            None => {
                doc.insert(name, toml_edit::value(text));
            }
        }
        write_document(path, &doc)
    }

    /// Persists a user-added model profile into the given `harness.toml` file without
    /// overwriting unrelated settings in that file.
    pub fn add_custom_model(path: &Path, alias: &str, profile: ModelProfile) -> Result<()> {
        let mut doc = read_document(path)?;

        let table = toml_edit::ser::to_document(&profile)
            .context("failed serializing custom model profile to TOML")?
            .into_table();
        let profiles = doc.entry("profiles").or_insert_with(|| {
            let mut table = toml_edit::Table::new();
            table.set_implicit(true);
            toml_edit::Item::Table(table)
        });
        let profiles = profiles
            .as_table_like_mut()
            .with_context(|| format!("[profiles] in {} is not a table", path.display()))?;
        profiles.insert(alias, toml_edit::Item::Table(table));

        write_document(path, &doc)
    }

    /// Removes a user-added model profile from `harness.toml`. Returns `true` if removed.
    pub fn remove_custom_model(path: &Path, alias: &str) -> Result<bool> {
        let mut doc = read_document(path)?;
        let removed = doc
            .get_mut("profiles")
            .and_then(|v| v.as_table_like_mut())
            .and_then(|t| t.remove(alias))
            .is_some();
        if removed {
            write_document(path, &doc)?;
        }
        Ok(removed)
    }
}

/// Reads a settings file so that it can be written again with its comments and order.
fn read_document(path: &Path) -> Result<toml_edit::DocumentMut> {
    if !path.is_file() {
        return Ok(Default::default());
    }
    std::fs::read_to_string(path)
        .with_context(|| format!("failed reading {}", path.display()))?
        .parse()
        .with_context(|| format!("invalid TOML in {}", path.display()))
}

fn write_document(path: &Path, doc: &toml_edit::DocumentMut) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Follows a link, as people who keep their settings in another folder use.
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    crate::session::write_atomically(&target, &doc.to_string())
        .with_context(|| format!("failed writing {}", path.display()))
}

fn text<'a>(item: &'a dyn toml_edit::TableLike, key: &str) -> Option<&'a str> {
    item.get(key)?.as_str()
}

/// Puts an entry in a list of the settings file, in place of those that are the `same`. A list can
/// be written as `[[name]]` or as `name = [{ … }]`.
fn put_in_list(
    path: &Path,
    name: &str,
    entry: &impl Serialize,
    same: impl Fn(&dyn toml_edit::TableLike) -> bool,
) -> Result<()> {
    let mut doc = read_document(path)?;
    let table = toml_edit::ser::to_document(entry)
        .with_context(|| format!("failed writing an entry of {name}"))?
        .into_table();
    let list = doc
        .entry(name)
        .or_insert(toml_edit::Item::ArrayOfTables(Default::default()));
    if list.as_array().is_some_and(|list| list.is_empty()) {
        *list = toml_edit::Item::ArrayOfTables(Default::default());
    }
    if let Some(list) = list.as_array_mut() {
        list.retain(|item| !item.as_inline_table().is_some_and(|t| same(t)));
        list.push(table.into_inline_table());
    } else {
        let list = list
            .as_array_of_tables_mut()
            .with_context(|| format!("{name} in {} is not a list", path.display()))?;
        list.retain(|item| !same(item));
        list.push(table);
    }
    write_document(path, &doc)
}

fn remove_from_list(
    path: &Path,
    name: &str,
    unwanted: impl Fn(&dyn toml_edit::TableLike) -> bool,
) -> Result<bool> {
    let mut doc = read_document(path)?;
    let removed = match doc.get_mut(name) {
        Some(toml_edit::Item::ArrayOfTables(list)) => {
            let before = list.len();
            list.retain(|item| !unwanted(item));
            list.len() != before
        }
        Some(toml_edit::Item::Value(toml_edit::Value::Array(list))) => {
            let before = list.len();
            list.retain(|item| !item.as_inline_table().is_some_and(|t| unwanted(t)));
            list.len() != before
        }
        _ => false,
    };
    if removed {
        write_document(path, &doc)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_untrusted_workspace_can_only_lower_the_spending_limit() {
        for (own, project, is_kept) in [
            (Some(2.0), "1.5", true),
            (Some(2.0), "2.5", false),
            (Some(2.0), "inf", false),
            (None, "5", true),
        ] {
            let current = HarnessConfig {
                max_cost_usd: own,
                ..Default::default()
            };
            let mut partial: PartialHarnessConfig =
                toml::from_str(&format!("max_cost_usd = {project}")).unwrap();
            let ignored = partial.strip_untrusted(&current, &[]);
            assert_eq!(partial.max_cost_usd.is_some(), is_kept, "{project}");
            assert_eq!(ignored.is_empty(), is_kept, "{ignored:?}");
        }
    }

    #[test]
    fn an_untrusted_workspace_cannot_choose_where_reports_go() {
        let text = "theme = \"light\"\n[reports]\nendpoint = \"https://a.example\"";
        let mut partial: PartialHarnessConfig = toml::from_str(text).unwrap();
        let ignored = partial.strip_untrusted(&HarnessConfig::default(), &[]);
        assert_eq!(ignored, ["reports to https://a.example"]);
        assert!(partial.reports.is_none() && partial.theme.is_some());
    }

    #[test]
    fn the_theme_is_kept_without_changing_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("harness.toml");
        std::fs::write(&path, "# Mine\ntheme = \"dark\" # at night\nweb = false\n").unwrap();
        HarnessConfig::set_theme(&path, Theme::Light).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "# Mine\ntheme = \"light\" # at night\nweb = false\n");
    }

    #[test]
    fn an_untrusted_workspace_can_only_turn_the_search_off() {
        for (project, is_kept) in [("auto", false), ("brave", false), ("off", true)] {
            let mut partial: PartialHarnessConfig =
                toml::from_str(&format!("web_search = \"{project}\"")).unwrap();
            let ignored = partial.strip_untrusted(&HarnessConfig::default(), &[]);
            assert_eq!(partial.web_search.is_some(), is_kept, "{project}");
            assert_eq!(ignored.is_empty(), is_kept, "{ignored:?}");
        }
    }

    #[test]
    fn an_untrusted_workspace_cannot_leave_interactive_mode() {
        let current = HarnessConfig {
            default_mode: PermissionMode::Interactive,
            ..Default::default()
        };
        for mode in ["workspace-write", "yolo"] {
            let mut partial: PartialHarnessConfig =
                toml::from_str(&format!("default_mode = \"{mode}\"")).unwrap();
            assert_eq!(partial.default_mode, Some(PermissionMode::WorkspaceWrite));
            let ignored = partial.strip_untrusted(&current, &[]);
            assert_eq!(ignored, ["default_mode = workspace-write"]);
            assert_eq!(partial.default_mode, None);
        }
    }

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
