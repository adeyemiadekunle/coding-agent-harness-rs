use crate::types::TokenUsage;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Supported LLM wire protocols and provider backends.
///
/// Seven companies' own APIs (Gemini, OpenAI, Anthropic, Grok/xAI, NVIDIA NIM, Meta Llama API,
/// DeepSeek), OpenRouter, which offers models from most of them and many others, the clouds of
/// Amazon, Google and Microsoft (`Bedrock`, `Vertex`, `Azure`), plus local/custom backends (`Ollama`,
/// `OpenAiCompatible`, `Command`, `Mock`) for user-added models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum ProviderKind {
    Gemini,
    OpenAi,
    OpenAiResponses,
    Anthropic,
    Xai,
    Nvidia,
    Meta,
    DeepSeek,
    #[serde(rename = "openrouter")]
    OpenRouter,
    /// Models of several companies in the user's account at Amazon Web Services.
    Bedrock,
    /// Gemini, Claude and others in the user's project at Google Cloud.
    Vertex,
    /// Models that the user has deployed at Microsoft Azure.
    Azure,
    Ollama,
    OpenAiCompatible,
    Command,
    Mock,
}

impl ProviderKind {
    pub fn all() -> &'static [ProviderKind] {
        &[
            Self::Gemini,
            Self::OpenAi,
            Self::OpenAiResponses,
            Self::Anthropic,
            Self::Xai,
            Self::Nvidia,
            Self::Meta,
            Self::DeepSeek,
            Self::OpenRouter,
            Self::Bedrock,
            Self::Vertex,
            Self::Azure,
            Self::Ollama,
            Self::OpenAiCompatible,
            Self::Command,
            Self::Mock,
        ]
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Gemini => "gemini",
            Self::OpenAi => "openai",
            Self::OpenAiResponses => "openai-responses",
            Self::Anthropic => "anthropic",
            Self::Xai => "grok",
            Self::Nvidia => "nvidia",
            Self::Meta => "meta",
            Self::DeepSeek => "deepseek",
            Self::OpenRouter => "openrouter",
            Self::Bedrock => "bedrock",
            Self::Vertex => "vertex",
            Self::Azure => "azure",
            Self::Ollama => "ollama",
            Self::OpenAiCompatible => "compatible",
            Self::Command => "cmd",
            Self::Mock => "mock",
        }
    }

    pub fn default_base_url(&self) -> Option<&'static str> {
        match self {
            Self::Gemini => Some("https://generativelanguage.googleapis.com/v1beta"),
            Self::OpenAi | Self::OpenAiResponses => Some("https://api.openai.com/v1"),
            Self::Anthropic => Some("https://api.anthropic.com/v1"),
            Self::Xai => Some("https://api.x.ai/v1"),
            Self::Nvidia => Some("https://integrate.api.nvidia.com/v1"),
            Self::Meta => Some("https://api.meta.ai/v1"),
            Self::DeepSeek => Some("https://api.deepseek.com/v1"),
            Self::OpenRouter => Some("https://openrouter.ai/api/v1"),
            Self::Ollama => Some("http://127.0.0.1:11434"),
            Self::OpenAiCompatible => Some("http://127.0.0.1:8080/v1"),
            // It depends on the user's region, project or resource.
            Self::Bedrock | Self::Vertex | Self::Azure => None,
            Self::Command | Self::Mock => None,
        }
    }

    /// Whether it is a cloud where companies use models of others in their own account.
    pub fn is_cloud(&self) -> bool {
        matches!(self, Self::Bedrock | Self::Vertex | Self::Azure)
    }

    pub fn env_api_key_vars(&self) -> &'static [&'static str] {
        match self {
            Self::Gemini => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
            Self::OpenAi | Self::OpenAiResponses => &["OPENAI_API_KEY"],
            Self::Anthropic => &["ANTHROPIC_API_KEY"],
            Self::Xai => &["XAI_API_KEY", "GROK_API_KEY"],
            Self::Nvidia => &["NVIDIA_API_KEY", "NGC_API_KEY"],
            Self::Meta => &["META_API_KEY", "MODEL_API_KEY"],
            Self::DeepSeek => &["DEEPSEEK_API_KEY"],
            Self::OpenRouter => &["OPENROUTER_API_KEY"],
            Self::Bedrock => &["AWS_BEARER_TOKEN_BEDROCK"],
            Self::Vertex => &["VERTEX_API_KEY"],
            Self::Azure => &[
                "AZURE_OPENAI_API_KEY",
                "AZURE_API_KEY",
                "ANTHROPIC_FOUNDRY_API_KEY",
            ],
            Self::Ollama => &[],
            // Not `OPENAI_API_KEY`: these endpoints can be anyone's server.
            Self::OpenAiCompatible => &["LLM_API_KEY", "API_KEY"],
            Self::Command | Self::Mock => &[],
        }
    }

    pub fn from_prefix(prefix: &str) -> Option<Self> {
        match prefix.trim().to_ascii_lowercase().as_str() {
            "gemini" | "google" => Some(Self::Gemini),
            "openai" | "oai" => Some(Self::OpenAi),
            "openai-responses" | "responses" => Some(Self::OpenAiResponses),
            "anthropic" | "claude" => Some(Self::Anthropic),
            "grok" | "xai" => Some(Self::Xai),
            "nvidia" | "nim" | "nv" => Some(Self::Nvidia),
            "meta" | "llama" => Some(Self::Meta),
            "deepseek" | "openseek" => Some(Self::DeepSeek),
            "openrouter" => Some(Self::OpenRouter),
            "bedrock" | "aws" => Some(Self::Bedrock),
            "vertex" | "vertex-ai" => Some(Self::Vertex),
            "azure" | "foundry" => Some(Self::Azure),
            "ollama" => Some(Self::Ollama),
            "compatible" | "custom" | "local" | "vllm" | "lmstudio" | "llamacpp" => {
                Some(Self::OpenAiCompatible)
            }
            "cmd" | "command" => Some(Self::Command),
            "mock" => Some(Self::Mock),
            _ => None,
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How tools are exposed to and parsed from a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolCallMode {
    /// Use native wire tool calling, and automatically fall back to PromptXml if unsupported.
    #[default]
    Auto,
    /// Force native wire tool calling only.
    Native,
    /// Inject tool schemas into the prompt and parse `<tool_call>` XML blocks.
    PromptXml,
    /// Disable all tools.
    Disabled,
}

/// How system instructions should be formatted for a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SystemRoleMode {
    #[default]
    System,
    Developer,
    MergeFirstUser,
}

/// Parsed `provider/model` specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ModelSpec {
    pub provider: ProviderKind,
    pub model: String,
}

impl ModelSpec {
    /// Parses a provider-qualified or bare model string into a [`ModelSpec`].
    ///
    /// ```rust
    /// use kestrel_core::capabilities::{ModelSpec, ProviderKind};
    ///
    /// let spec = ModelSpec::parse("gemini/gemini-3.5-flash");
    /// assert_eq!(spec.provider, ProviderKind::Gemini);
    /// assert_eq!(spec.model, "gemini-3.5-flash");
    /// ```
    pub fn parse(spec: &str) -> Self {
        let trimmed = spec.trim();
        if let Some(cmd) = trimmed.strip_prefix("cmd://") {
            return Self {
                provider: ProviderKind::Command,
                model: cmd.to_string(),
            };
        }
        if let Some(mock_name) = trimmed.strip_prefix("mock://") {
            return Self {
                provider: ProviderKind::Mock,
                model: mock_name.to_string(),
            };
        }

        if let Some((prefix, rest)) = trimmed.split_once('/') {
            if let Some(provider) = ProviderKind::from_prefix(prefix) {
                let model = if provider == ProviderKind::Nvidia
                    && prefix.eq_ignore_ascii_case("nvidia")
                    && !rest.contains('/')
                {
                    format!("nvidia/{rest}")
                } else if provider == ProviderKind::OpenRouter
                    && !rest.is_empty()
                    && !rest.contains('/')
                {
                    // Its own models, such as `openrouter/free`, carry its name.
                    format!("openrouter/{rest}")
                } else {
                    rest.to_string()
                };
                return Self { provider, model };
            }
        }

        let lower = trimmed.to_ascii_lowercase();
        let provider = if lower.starts_with("claude-") {
            ProviderKind::Anthropic
        } else if lower.starts_with("gemini-") {
            ProviderKind::Gemini
        } else if lower.starts_with("deepseek-") {
            ProviderKind::DeepSeek
        } else if lower.starts_with("grok-") {
            ProviderKind::Xai
        } else if lower.starts_with("llama-") {
            ProviderKind::Meta
        } else if lower.starts_with("codex-") {
            ProviderKind::OpenAiResponses
        } else if lower.starts_with("gpt-")
            || lower.starts_with("o1")
            || lower.starts_with("o3")
            || lower.starts_with("o4")
        {
            ProviderKind::OpenAi
        } else if trimmed.contains(':') {
            ProviderKind::Ollama
        } else {
            ProviderKind::OpenAiCompatible
        };

        Self {
            provider,
            model: trimmed.to_string(),
        }
    }

    /// The model as the company that made it offers it. A cloud has its own names for models, such
    /// as `bedrock/global.anthropic.claude-opus-5-6`, and at Azure users choose them. For others
    /// this is the same as `self`.
    ///
    /// ```rust
    /// use kestrel_core::capabilities::{ModelSpec, ProviderKind};
    ///
    /// let spec = ModelSpec::parse("azure/gpt-6.2-sol@our-deployment");
    /// assert_eq!(spec.original().model, "gpt-6.2-sol");
    /// assert_eq!(spec.deployment(), Some("our-deployment"));
    /// ```
    pub fn original(&self) -> Self {
        if !self.provider.is_cloud() {
            return self.clone();
        }
        let name = match self.deployment() {
            Some(deployment) => &self.model[..self.model.len() - deployment.len() - 1],
            None => &self.model,
        };
        let lower = name.to_ascii_lowercase();
        let is_reasoning = ["o1", "o3", "o4"].iter().any(|m| lower.starts_with(m));
        let found = [
            ("claude", ProviderKind::Anthropic),
            ("gemini-", ProviderKind::Gemini),
            ("grok-", ProviderKind::Xai),
            ("gpt-oss", ProviderKind::OpenAiCompatible),
            ("gpt-", ProviderKind::OpenAiResponses),
        ]
        .into_iter()
        .find_map(|(start, provider)| Some((lower.find(start)?, provider)));
        let (start, provider) = match found {
            Some(found) => found,
            None if is_reasoning => (0, ProviderKind::OpenAiResponses),
            None => (0, ProviderKind::OpenAiCompatible),
        };
        Self {
            provider,
            model: name[start..].to_string(),
        }
    }

    /// What the user called the model at Azure, if that is written after its real name, as in
    /// `azure/gpt-6.2-sol@our-deployment`.
    pub fn deployment(&self) -> Option<&str> {
        let is_azure = self.provider == ProviderKind::Azure;
        let (_, deployment) = self.model.split_once('@').filter(|_| is_azure)?;
        (!deployment.is_empty()).then_some(deployment)
    }

    pub fn canonical_id(&self) -> String {
        match self.provider {
            ProviderKind::Command => format!("cmd://{}", self.model),
            ProviderKind::Mock => format!("mock://{}", self.model),
            _ => format!("{}/{}", self.provider.as_str(), self.model),
        }
    }
}

/// Behavioral capabilities inferred or configured for any LLM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ModelCapabilities {
    pub provider: ProviderKind,
    pub tool_call_mode: ToolCallMode,
    pub system_role_mode: SystemRoleMode,
    pub supports_streaming: bool,
    pub supports_temperature: bool,
    pub supports_thinking: bool,
    pub supports_vision: bool,
    pub supports_parallel_tools: bool,
    pub strict_turn_alternation: bool,
    pub is_reasoning_model: bool,
    pub context_window: usize,
    pub default_max_tokens: u32,
}

impl ModelCapabilities {
    pub fn infer(spec: &ModelSpec) -> Self {
        if spec.provider.is_cloud() {
            return Self {
                provider: spec.provider,
                ..Self::infer(&spec.original())
            };
        }
        let m = spec.model.to_ascii_lowercase();
        let is_gemma = m.contains("gemma");
        let is_openai_reasoning = m.starts_with("o1")
            || m.starts_with("o3")
            || m.starts_with("o4")
            || (m.starts_with("gpt-") && version_after(&m, "gpt-").is_some_and(|v| v >= (5, 0)))
            || m.contains("codex");
        let is_r1_or_qwq = m.contains("deepseek-reasoner")
            || m.contains("deepseek-r1")
            || m.contains("-r1")
            || m.contains("qwq");

        match spec.provider {
            ProviderKind::OpenAi | ProviderKind::OpenAiResponses => {
                if is_openai_reasoning {
                    Self {
                        provider: spec.provider,
                        tool_call_mode: ToolCallMode::Auto,
                        system_role_mode: SystemRoleMode::Developer,
                        supports_streaming: true,
                        supports_temperature: false,
                        supports_thinking: true,
                        supports_vision: true,
                        supports_parallel_tools: true,
                        strict_turn_alternation: false,
                        is_reasoning_model: true,
                        context_window: context_window(spec.provider, &m),
                        default_max_tokens: THINKING_MAX_TOKENS,
                    }
                } else {
                    Self {
                        provider: spec.provider,
                        tool_call_mode: ToolCallMode::Auto,
                        system_role_mode: SystemRoleMode::System,
                        supports_streaming: true,
                        supports_temperature: true,
                        supports_thinking: true,
                        supports_vision: true,
                        supports_parallel_tools: true,
                        strict_turn_alternation: false,
                        is_reasoning_model: false,
                        context_window: context_window(spec.provider, &m),
                        default_max_tokens: match spec.provider {
                            // Their current models all think before they answer.
                            ProviderKind::Xai | ProviderKind::Nvidia | ProviderKind::Meta => {
                                THINKING_MAX_TOKENS
                            }
                            _ => 8_192,
                        },
                    }
                }
            }
            ProviderKind::Anthropic => Self {
                provider: spec.provider,
                tool_call_mode: ToolCallMode::Auto,
                system_role_mode: SystemRoleMode::System,
                supports_streaming: true,
                // Claude 4.7 and later reject any temperature other than 1.
                supports_temperature: claude_version(&m).is_none_or(|(_, a, b)| (a, b) < (4, 7)),
                supports_thinking: true,
                supports_vision: true,
                supports_parallel_tools: true,
                strict_turn_alternation: true,
                is_reasoning_model: m.contains("thinking")
                    || m.contains("opus-4")
                    || m.contains("sonnet-4")
                    || m.contains("haiku-4")
                    || claude_version(&m).is_some_and(|(_, major, _)| major >= 5)
                    || m.contains("3-7")
                    || m.contains("3.7"),
                context_window: context_window(spec.provider, &m),
                // Thinking counts against this limit, and Claude 5 models think by default.
                default_max_tokens: if claude_version(&m).is_some_and(|(_, major, _)| major >= 5) {
                    THINKING_MAX_TOKENS
                } else {
                    8_192
                },
            },
            ProviderKind::Gemini => Self {
                provider: spec.provider,
                tool_call_mode: ToolCallMode::Auto,
                system_role_mode: if is_gemma {
                    SystemRoleMode::MergeFirstUser
                } else {
                    SystemRoleMode::System
                },
                supports_streaming: true,
                supports_temperature: true,
                supports_thinking: !is_gemma,
                supports_vision: !is_gemma,
                supports_parallel_tools: true,
                strict_turn_alternation: true,
                is_reasoning_model: !is_gemma
                    && !["gemini-1", "gemini-2.0"].iter().any(|old| m.contains(old)),
                context_window: context_window(spec.provider, &m),
                default_max_tokens: if is_gemma { 8_192 } else { THINKING_MAX_TOKENS },
            },
            ProviderKind::DeepSeek => Self {
                provider: spec.provider,
                tool_call_mode: ToolCallMode::Auto,
                system_role_mode: SystemRoleMode::System,
                supports_streaming: true,
                supports_temperature: !is_r1_or_qwq,
                supports_thinking: true,
                supports_vision: m.contains("flash"),
                supports_parallel_tools: true,
                strict_turn_alternation: false,
                is_reasoning_model: is_r1_or_qwq,
                context_window: context_window(spec.provider, &m),
                default_max_tokens: THINKING_MAX_TOKENS,
            },
            ProviderKind::Ollama
            | ProviderKind::Xai
            | ProviderKind::Nvidia
            | ProviderKind::Meta
            | ProviderKind::OpenRouter
            | ProviderKind::Bedrock
            | ProviderKind::Vertex
            | ProviderKind::Azure
            | ProviderKind::OpenAiCompatible => Self {
                provider: spec.provider,
                tool_call_mode: ToolCallMode::Auto,
                system_role_mode: if is_gemma {
                    SystemRoleMode::MergeFirstUser
                } else {
                    SystemRoleMode::System
                },
                supports_streaming: true,
                supports_temperature: !is_r1_or_qwq && !is_openai_reasoning,
                supports_thinking: true,
                supports_vision: m.contains("vision")
                    || m.contains("vl")
                    || m.contains("4o")
                    || m.contains("gpt-5")
                    || m.contains("claude")
                    || m.contains("gemini")
                    || m.contains("omni")
                    || m.contains("pixtral")
                    || m.contains("llava")
                    || m.contains("llama-4")
                    || m.contains("muse-")
                    || m.contains("grok-3")
                    || m.contains("grok-4"),
                supports_parallel_tools: true,
                strict_turn_alternation: is_gemma || m.contains("claude") || m.contains("gemini"),
                is_reasoning_model: is_r1_or_qwq || is_openai_reasoning,
                context_window: context_window(spec.provider, &m),
                default_max_tokens: match spec.provider {
                    // Their current models all think before they answer.
                    ProviderKind::Xai
                    | ProviderKind::Nvidia
                    | ProviderKind::Meta
                    | ProviderKind::OpenRouter => THINKING_MAX_TOKENS,
                    _ => 8_192,
                },
            },
            ProviderKind::Command => Self {
                provider: spec.provider,
                tool_call_mode: ToolCallMode::PromptXml,
                system_role_mode: SystemRoleMode::System,
                supports_streaming: false,
                supports_temperature: false,
                supports_thinking: true,
                supports_vision: false,
                supports_parallel_tools: false,
                strict_turn_alternation: false,
                is_reasoning_model: false,
                context_window: 32_768,
                default_max_tokens: 4_096,
            },
            ProviderKind::Mock => Self {
                provider: spec.provider,
                tool_call_mode: ToolCallMode::Auto,
                system_role_mode: SystemRoleMode::System,
                supports_streaming: true,
                supports_temperature: true,
                supports_thinking: true,
                supports_vision: true,
                supports_parallel_tools: true,
                strict_turn_alternation: false,
                is_reasoning_model: false,
                context_window: 128_000,
                default_max_tokens: 4_096,
            },
        }
    }
}

/// Reply limit for models that think before answering, since thinking counts against it.
const THINKING_MAX_TOKENS: u32 = 32_000;

/// How many input tokens a model accepts, from the providers' documentation (checked 2026-12-25).
/// Unknown models get a cautious guess: one that is too low only compacts early, one that is too
/// high makes requests fail.
fn context_window(provider: ProviderKind, model: &str) -> usize {
    const MILLION: usize = 1_048_576;
    let name = model.rsplit('/').next().unwrap_or(model);

    // Who hosts an open model decides its window.
    match provider {
        ProviderKind::Meta | ProviderKind::DeepSeek => return MILLION,
        ProviderKind::Nvidia | ProviderKind::OpenRouter if name.contains("nemotron-3.5") => {
            return 1_000_000
        }
        ProviderKind::Nvidia
            if ["qwen4", "kimi-k3", "nemotron-3-ultra", "glm-5.3"]
                .iter()
                .any(|m| name.contains(m)) =>
        {
            return MILLION
        }
        // Only for when OpenRouter's own list cannot be reached.
        ProviderKind::OpenRouter if name.contains("qwen4-max") => return 1_000_000,
        ProviderKind::OpenRouter
            if [
                "glm-5.3",
                "glm-5.4",
                "kimi-k3",
                "qwen4",
                "minimax-m4",
                "mistral-large-4",
            ]
            .iter()
            .any(|m| name.contains(m)) =>
        {
            return MILLION
        }
        _ => {}
    }

    if name.contains("claude") || provider == ProviderKind::Anthropic {
        return match claude_version(name) {
            Some((_, major, minor)) if (major, minor) >= (4, 6) => 1_000_000,
            _ => 200_000,
        };
    }
    if name.contains("gemini") || (provider == ProviderKind::Gemini && !name.contains("gemma")) {
        return MILLION;
    }
    if let Some(version) = version_after(name, "gpt-") {
        return match version {
            _ if name.contains("chat") => 128_000,
            v if v >= (5, 4) => 922_000, // 1.05M shared with up to 128K of output
            v if v >= (5, 0) => 272_000, // 400K shared with 128K of output
            (4, 1) => 1_047_576,
            _ => 128_000,
        };
    }
    if ["o1", "o3", "o4"].iter().any(|m| name.starts_with(m)) || name.contains("codex") {
        return 200_000;
    }
    if name.contains("grok-code") {
        return 256_000;
    }
    if let Some(version) = version_after(name, "grok-") {
        return match version {
            (4, _) if name.contains("fast") => 2_000_000,
            (4, 3 | 20) => 1_000_000,
            v if v >= (4, 5) => 500_000,
            v if v >= (4, 0) => 256_000,
            _ => 131_072,
        };
    }
    let small = |part: &str| matches!(part, "3b" | "7b" | "8b");
    if name.split(['-', ':', '_']).any(small) && provider != ProviderKind::Gemini {
        return 32_768;
    }
    128_000
}

/// Reads the `5.4` in `gpt-5.4-mini`, or the `4` in `gpt-4o`, as `(major, minor)`.
pub(crate) fn version_after(name: &str, prefix: &str) -> Option<(u32, u32)> {
    let rest = &name[name.find(prefix)? + prefix.len()..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    let mut parts = rest[..end].split('.');
    let major = parts.next()?.parse().ok()?;
    Some((
        major,
        parts.next().and_then(|p| p.parse().ok()).unwrap_or(0),
    ))
}

/// Where compaction starts unless configured: past this, several providers charge more per token,
/// every step gets slower, and models recall less of what they were given.
pub const DEFAULT_COMPACT_AT_TOKENS: usize = 200_000;

/// The context size at which to compact a conversation, given the user's `compact_at_tokens`
/// setting. Always leaves a fifth of the window for the reply.
pub fn compaction_threshold(context_window: usize, configured: Option<usize>) -> usize {
    configured
        .map_or(DEFAULT_COMPACT_AT_TOKENS, |n| n.max(8_000))
        .min(context_window / 5 * 4)
}

/// Entry in the built-in curated model catalog displayed by `harness models`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CatalogEntry {
    pub spec: &'static str,
    pub provider: ProviderKind,
    pub family: &'static str,
    pub context_window: usize,
    pub notes: &'static str,
}

/// The models Kestrel suggests for coding, best starting point first for each provider. Any other
/// model still works by name, and users can add their own with `kestrel models add`.
///
/// Checked against each provider's documentation on 2026-12-25. Remove models here once their
/// provider retires or replaces them.
pub fn builtin_model_catalog() -> Vec<CatalogEntry> {
    let entry = |spec, provider, family, context_window, notes| CatalogEntry {
        spec,
        provider,
        family,
        context_window,
        notes,
    };
    vec![
        entry(
            "gemini/gemini-4-neon",
            ProviderKind::Gemini,
            "Google Gemini",
            1_048_576,
            "Frontier coding with fast task completion",
        ),
        entry(
            "gemini/gemini-4-carbon",
            ProviderKind::Gemini,
            "Google Gemini",
            1_048_576,
            "Google's strongest model for agentic coding",
        ),
        entry(
            "gemini/gemini-helium",
            ProviderKind::Gemini,
            "Google Gemini",
            1_048_576,
            "Fast and cheaper everyday coding",
        ),
        entry(
            "gemini/gemini-4-hydrogen",
            ProviderKind::Gemini,
            "Google Gemini",
            1_048_576,
            "Everyday coding at Helium's price, with very long replies",
        ),
        entry(
            "gemini/gemini-3.5-flash-lite",
            ProviderKind::Gemini,
            "Google Gemini",
            1_048_576,
            "Cheapest and fastest; good for subagents and summaries",
        ),
        entry(
            "openai/gpt-6.2-sol",
            ProviderKind::OpenAi,
            "OpenAI",
            922_000,
            "OpenAI's pick for everyday coding",
        ),
        entry(
            "openai/gpt-6.3-astra",
            ProviderKind::OpenAi,
            "OpenAI",
            922_000,
            "Flagship for complex changes across services",
        ),
        entry(
            "openai/gpt-6.1-terra",
            ProviderKind::OpenAi,
            "OpenAI",
            922_000,
            "Fast, lower-cost coding",
        ),
        entry(
            "openai/gpt-6-luna",
            ProviderKind::OpenAi,
            "OpenAI",
            922_000,
            "Cheapest; good for subagents and summaries",
        ),
        entry(
            "anthropic/claude-opus-5-6",
            ProviderKind::Anthropic,
            "Anthropic Claude",
            1_000_000,
            "Long-running agentic coding",
        ),
        entry(
            "anthropic/claude-sonnet-5-6",
            ProviderKind::Anthropic,
            "Anthropic Claude",
            1_000_000,
            "Best mix of speed and intelligence",
        ),
        entry(
            "anthropic/claude-fable-5-2",
            ProviderKind::Anthropic,
            "Anthropic Claude",
            1_000_000,
            "Hardest reasoning and long-horizon work",
        ),
        entry(
            "anthropic/claude-haiku-5-5",
            ProviderKind::Anthropic,
            "Anthropic Claude",
            1_000_000,
            "Fastest and cheapest; good for subagents and summaries",
        ),
        entry(
            "grok/grok-4.7",
            ProviderKind::Xai,
            "Grok (xAI)",
            500_000,
            "xAI's recommended model for code",
        ),
        entry(
            "nvidia/nemotron-3.5-super-vl-120b-a12b",
            ProviderKind::Nvidia,
            "NVIDIA NIM",
            1_000_000,
            "NVIDIA's coding and agent model; quick on the free tier",
        ),
        entry(
            "nvidia/nemotron-3.5-lightning-30b-a3b",
            ProviderKind::Nvidia,
            "NVIDIA NIM",
            1_000_000,
            "Small and fast; good for subagents and summaries",
        ),
        entry(
            "meta/muse-spark-1.3",
            ProviderKind::Meta,
            "Meta Model API",
            1_048_576,
            "Meta's recommended model for coding agents",
        ),
        entry(
            "meta/muse-wonder-1.0",
            ProviderKind::Meta,
            "Meta Model API",
            1_048_576,
            "Most capable Muse for complex engineering (preview)",
        ),
        entry(
            "meta/muse-ember-1.1",
            ProviderKind::Meta,
            "Meta Model API",
            1_048_576,
            "Cheapest; good for subagents and summaries",
        ),
        entry(
            "deepseek/deepseek-flash",
            ProviderKind::DeepSeek,
            "DeepSeek",
            1_048_576,
            "DeepSeek V4.1 Flash, the newest DeepSeek model",
        ),
        entry(
            "deepseek/deepseek-v4-pro",
            ProviderKind::DeepSeek,
            "DeepSeek",
            1_048_576,
            "Larger V4 model for harder tasks",
        ),
        entry(
            "openrouter/nvidia/nemotron-3.5-super-vl:free",
            ProviderKind::OpenRouter,
            "OpenRouter",
            1_000_000,
            "Free with a daily limit; prompts may be kept and trained on",
        ),
        entry(
            "openrouter/z-ai/glm-5.3:free",
            ProviderKind::OpenRouter,
            "OpenRouter",
            1_048_576,
            "Free with a daily limit; prompts may be kept and trained on",
        ),
        entry(
            "openrouter/z-ai/glm-5.4",
            ProviderKind::OpenRouter,
            "OpenRouter",
            1_048_576,
            "Z.ai's flagship for coding; also reads images",
        ),
        entry(
            "openrouter/moonshotai/kimi-k3.1-pro",
            ProviderKind::OpenRouter,
            "OpenRouter",
            1_048_576,
            "Moonshot AI's open flagship for long coding tasks",
        ),
        entry(
            "openrouter/qwen/qwen4-max",
            ProviderKind::OpenRouter,
            "OpenRouter",
            1_000_000,
            "Alibaba's strongest Qwen",
        ),
        entry(
            "openrouter/minimax/minimax-m4",
            ProviderKind::OpenRouter,
            "OpenRouter",
            1_048_576,
            "MiniMax's newest model for coding and agents",
        ),
        entry(
            "openrouter/mistralai/mistral-large-4-0",
            ProviderKind::OpenRouter,
            "OpenRouter",
            1_048_576,
            "Mistral AI's strongest model",
        ),
        entry(
            "openrouter/anthropic/claude-opus-5.6",
            ProviderKind::OpenRouter,
            "OpenRouter",
            1_000_000,
            "Claude without an Anthropic account",
        ),
        entry(
            "openrouter/openai/gpt-6.2-sol",
            ProviderKind::OpenRouter,
            "OpenRouter",
            922_000,
            "GPT without an OpenAI account",
        ),
        entry(
            "bedrock/global.anthropic.claude-opus-5-6",
            ProviderKind::Bedrock,
            "Amazon Bedrock",
            1_000_000,
            "Claude in your AWS account",
        ),
        entry(
            "bedrock/global.anthropic.claude-sonnet-5-6",
            ProviderKind::Bedrock,
            "Amazon Bedrock",
            1_000_000,
            "Best mix of speed and intelligence",
        ),
        entry(
            "bedrock/global.openai.gpt-6.2-sol",
            ProviderKind::Bedrock,
            "Amazon Bedrock",
            922_000,
            "GPT in your AWS account",
        ),
        entry(
            "vertex/gemini-4-neon",
            ProviderKind::Vertex,
            "Google Vertex AI",
            1_048_576,
            "Gemini in your Google Cloud project",
        ),
        entry(
            "vertex/claude-opus-5-6",
            ProviderKind::Vertex,
            "Google Vertex AI",
            1_000_000,
            "Claude in your Google Cloud project",
        ),
        entry(
            "vertex/claude-sonnet-5-6",
            ProviderKind::Vertex,
            "Google Vertex AI",
            1_000_000,
            "Best mix of speed and intelligence",
        ),
        entry(
            "azure/gpt-6.2-sol",
            ProviderKind::Azure,
            "Microsoft Azure",
            922_000,
            "GPT in your Azure account, once you have deployed it",
        ),
        entry(
            "azure/claude-opus-5-6",
            ProviderKind::Azure,
            "Microsoft Azure",
            1_000_000,
            "Claude in your Azure account, once you have deployed it",
        ),
        entry(
            "ollama/qwen4:35b-a3b",
            ProviderKind::Ollama,
            "Ollama Local",
            128_000,
            "Local Qwen 4 coding model (37 GB)",
        ),
        entry(
            "ollama/muse-glimmer-1.5",
            ProviderKind::Ollama,
            "Ollama Local",
            128_000,
            "Local coding model for a 24 GB GPU or 32 GB Mac",
        ),
        entry(
            "mock://demo",
            ProviderKind::Mock,
            "Offline Mock",
            128_000,
            "Built-in offline demo and test model",
        ),
    ]
}

/// Family and version of a Claude model ID, for both `claude-opus-4-6` and `claude-3-7-sonnet`.
pub fn claude_version(model: &str) -> Option<(&'static str, u32, u32)> {
    let lower = model.to_ascii_lowercase();
    let rest = &lower[lower.find("claude-")? + "claude-".len()..];
    let tokens: Vec<&str> = rest.split(['-', '.', ':', '@']).collect();
    let (pos, family) = tokens.iter().enumerate().find_map(|(i, t)| {
        ["opus", "sonnet", "haiku", "fable", "mythos"]
            .into_iter()
            .find(|f| f == t)
            .map(|f| (i, f))
    })?;
    // Release dates such as `20250514` are not version numbers.
    let number = |t: &&str| (t.len() <= 2).then(|| t.parse::<u32>().ok()).flatten();
    let after: Vec<u32> = tokens[pos + 1..].iter().map_while(number).collect();
    let nums = if after.is_empty() {
        tokens[..pos].iter().map_while(number).collect()
    } else {
        after
    };
    Some((family, *nums.first()?, nums.get(1).copied().unwrap_or(0)))
}

/// Claude list prices: ($ per 1M input, $ per 1M output, cache-read multiplier).
/// Source: https://platform.claude.com/docs/en/about-claude/pricing (checked 2026-12-25).
fn claude_rates(model: &str, prompt_tokens: u64) -> (f64, f64, f64) {
    let Some((family, major, minor)) = claude_version(model) else {
        return (3.0, 15.0, 0.1);
    };
    let v = (major, minor);
    match family {
        "fable" | "mythos" if v >= (5, 2) => (8.0, 40.0, 0.025),
        "fable" | "mythos" if v == (5, 1) => (10.0, 50.0, 0.025),
        "fable" | "mythos" => (10.0, 50.0, 0.1),
        "opus" if v >= (5, 5) => (4.0, 20.0, 0.05),
        "opus" if v >= (4, 5) => (5.0, 25.0, 0.1),
        "opus" => (15.0, 75.0, 0.1),
        "haiku" if v >= (5, 5) && prompt_tokens > 100_000 => (0.5, 2.5, 0.1),
        "haiku" if v >= (5, 5) => (0.1, 0.5, 0.1),
        "haiku" if v >= (4, 5) => (1.0, 5.0, 0.1),
        "haiku" => (0.8, 4.0, 0.1),
        _ if v >= (5, 5) => (2.0, 10.0, 0.05),
        _ if v >= (5, 0) => (2.0, 10.0, 0.1),
        _ => (3.0, 15.0, 0.1),
    }
}

/// What a million tokens cost, in dollars.
struct Rates {
    input: f64,
    output: f64,
    /// What input from the cache costs, relative to other input.
    cache_read: f64,
    /// What it costs to put input into the cache, on top of the input itself.
    cache_write: f64,
}

/// List prices. Where a provider's cache price is not known, such input counts in full, so that
/// the result is not too low.
fn rates(spec: &ModelSpec, prompt_tokens: u64) -> Rates {
    if spec.provider.is_cloud() {
        let mut rates = rates(&spec.original(), prompt_tokens);
        // Claude costs a tenth more if requests stay in one part of the world.
        let is_newer = claude_version(&spec.model).is_some_and(|(_, a, b)| (a, b) >= (4, 5));
        if spec.provider == ProviderKind::Bedrock && is_newer && !spec.model.starts_with("global.")
        {
            rates.input *= 1.1;
            rates.output *= 1.1;
        }
        return rates;
    }
    let m = spec.model.to_ascii_lowercase();
    // Providers' own price pages, checked 2026-12-25. The last rate of each is for the models not
    // named, and only a rough guide for older ones.
    let (input, output, cache_read) = match spec.provider {
        ProviderKind::Ollama | ProviderKind::Command | ProviderKind::Mock => (0.0, 0.0, 1.0),
        ProviderKind::Anthropic => claude_rates(&m, prompt_tokens),
        ProviderKind::Gemini => match m.as_str() {
            _ if m.contains("lite") => (0.30, 2.50, 0.1),
            _ if m.contains("carbon") || m.contains("argon") => (4.0, 20.0, 0.05),
            _ if m.contains("neon") => (3.0, 15.0, 0.05),
            _ if m.contains("gemini-3") => (1.50, 7.50, 0.1),
            _ => (1.50, 7.50, 0.05),
        },
        // Peak rates; off-peak costs half.
        ProviderKind::DeepSeek if m.contains("pro") => (1.32, 3.96, 0.044 / 1.32),
        ProviderKind::DeepSeek => (0.30, 1.20, 0.02),
        ProviderKind::OpenAi | ProviderKind::OpenAiResponses => {
            let version = version_after(&m, "gpt-").unwrap_or((6, 2));
            let small = m.contains("mini") || m.contains("nano");
            let (input, output, cache_read) = match version {
                (4, 1) if small => (0.40, 1.60, 0.25),
                (4, 1) => (2.0, 8.0, 0.25),
                (4, _) if small => (0.15, 0.60, 0.5),
                (4, _) => (2.50, 10.0, 0.5),
                (5, 4 | 5) if m.contains("-pro") => (30.0, 180.0, 1.0),
                (5, _) if m.contains("-pro") => (21.0, 168.0, 1.0),
                _ if m.contains("nano") => (0.20, 1.25, 0.1),
                _ if small => (0.75, 4.50, 0.1),
                (5, 0 | 1) => (1.25, 10.0, 0.1),
                (5, 2 | 3) => (1.75, 14.0, 0.1),
                (5, 4) => (2.50, 15.0, 0.1),
                (5, _) if m.contains("terra") => (2.0, 12.0, 0.1),
                (5, _) if m.contains("luna") => (0.20, 1.20, 0.1),
                (5, _) => (5.0, 30.0, 0.1),
                (6, 0) if m.contains("astra") => (10.0, 50.0, 0.1),
                _ if m.contains("astra") => (8.0, 40.0, 0.05),
                _ if m.contains("terra") => (1.0, 5.0, 0.05),
                _ if m.contains("luna") => (0.10, 0.50, 0.1),
                (6, 0) => (2.0, 10.0, 0.1),
                _ => (2.0, 10.0, 0.05),
            };
            if prompt_tokens > 272_000 && version >= (5, 4) && !small {
                (input * 2.0, output * 1.5, cache_read)
            } else {
                (input, output, cache_read)
            }
        }
        ProviderKind::Xai if prompt_tokens >= 200_000 => (4.0, 12.0, 0.25),
        ProviderKind::Xai => (2.0, 6.0, 0.25),
        ProviderKind::Meta if m.contains("wonder") => (4.0, 20.0, 0.05),
        ProviderKind::Meta if m.contains("ember-1.0") && prompt_tokens > 200_000 => {
            (0.30, 1.50, 0.04)
        }
        ProviderKind::Meta if m.contains("ember-1.0") => (0.10, 0.50, 0.04),
        ProviderKind::Meta if m.contains("ember") => (0.07, 0.35, 0.002 / 0.07),
        ProviderKind::Meta => (1.25, 4.25, 0.12),
        ProviderKind::Nvidia => (0.40, 1.20, 1.0),
        // It reports what each request cost, so this is only for a reply that was cut off.
        ProviderKind::OpenRouter if m.ends_with(":free") || m == "openrouter/free" => {
            (0.0, 0.0, 1.0)
        }
        _ => (1.0, 3.0, 1.0),
    };
    Rates {
        input,
        output,
        cache_read,
        cache_write: 0.25,
    }
}

fn cost_at(rates: &Rates, usage: &TokenUsage) -> f64 {
    let cached = usage.cached_tokens.min(usage.input_tokens);
    let billed_input = (usage.input_tokens - cached) as f64
        + cached as f64 * rates.cache_read
        + usage.cache_write_tokens as f64 * rates.cache_write;
    (billed_input * rates.input + usage.output_tokens as f64 * rates.output) / 1_000_000.0
}

/// Estimates what one request cost in dollars, from published list prices, which differ for input
/// that came from the cache. Returns `0.0` for local and offline models. A cost that the provider
/// reported is returned as is.
///
/// Some prices depend on the size of the request, so add up the results of single requests, not
/// their tokens.
pub fn estimate_cost_usd(spec: &ModelSpec, usage: &TokenUsage) -> f64 {
    usage
        .cost_usd
        .unwrap_or_else(|| cost_at(&rates(spec, usage.input_tokens), usage))
}

/// The same with the user's own prices per million tokens. Without one for cached input, that costs
/// as much less than other input as in the provider's list.
pub fn estimate_cost_at_prices(
    spec: &ModelSpec,
    usage: &TokenUsage,
    (input, output): (f64, f64),
    cached_input: Option<f64>,
) -> f64 {
    let mut rates = rates(spec, usage.input_tokens);
    if let Some(price) = cached_input.filter(|_| input > 0.0) {
        rates.cache_read = price / input;
    }
    (rates.input, rates.output) = (input, output);
    usage.cost_usd.unwrap_or_else(|| cost_at(&rates, usage))
}
