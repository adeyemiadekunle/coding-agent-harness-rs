use crate::types::TokenUsage;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Supported LLM wire protocols and provider backends.
///
/// Streamlined around 7 core providers (Gemini, OpenAI, Anthropic, Grok/xAI,
/// NVIDIA NIM, Meta Llama API, DeepSeek) plus local/custom backends (`Ollama`,
/// `OpenAiCompatible`, `Command`, `Mock`) for user-added models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    Gemini,
    OpenAi,
    OpenAiResponses,
    Anthropic,
    Xai,
    Nvidia,
    Meta,
    DeepSeek,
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
            Self::Meta => Some("https://api.llama.com/compat/v1"),
            Self::DeepSeek => Some("https://api.deepseek.com/v1"),
            Self::Ollama => Some("http://127.0.0.1:11434"),
            Self::OpenAiCompatible => Some("http://127.0.0.1:8080/v1"),
            Self::Command | Self::Mock => None,
        }
    }

    pub fn env_api_key_vars(&self) -> &'static [&'static str] {
        match self {
            Self::Gemini => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
            Self::OpenAi | Self::OpenAiResponses => &["OPENAI_API_KEY"],
            Self::Anthropic => &["ANTHROPIC_API_KEY"],
            Self::Xai => &["XAI_API_KEY", "GROK_API_KEY"],
            Self::Nvidia => &["NVIDIA_API_KEY", "NGC_API_KEY"],
            Self::Meta => &["META_API_KEY", "LLAMA_API_KEY"],
            Self::DeepSeek => &["DEEPSEEK_API_KEY"],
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
pub enum SystemRoleMode {
    #[default]
    System,
    Developer,
    MergeFirstUser,
}

/// Parsed `provider/model` specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        let m = spec.model.to_ascii_lowercase();
        let is_gemma = m.contains("gemma");
        let is_openai_reasoning = m.starts_with("o1")
            || m.starts_with("o3")
            || m.starts_with("o4")
            || m.starts_with("gpt-5")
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
                        default_max_tokens: 16_384,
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
                        default_max_tokens: 8_192,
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
                    32_000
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
                    && (m.contains("2.5") || m.contains("gemini-3") || m.contains("thinking")),
                context_window: context_window(spec.provider, &m),
                default_max_tokens: 8_192,
            },
            ProviderKind::DeepSeek => Self {
                provider: spec.provider,
                tool_call_mode: ToolCallMode::Auto,
                system_role_mode: SystemRoleMode::System,
                supports_streaming: true,
                supports_temperature: !is_r1_or_qwq,
                supports_thinking: is_r1_or_qwq,
                supports_vision: false,
                supports_parallel_tools: true,
                strict_turn_alternation: false,
                is_reasoning_model: is_r1_or_qwq,
                context_window: context_window(spec.provider, &m),
                default_max_tokens: 8_192,
            },
            ProviderKind::Ollama
            | ProviderKind::Xai
            | ProviderKind::Nvidia
            | ProviderKind::Meta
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
                    || m.contains("grok-3")
                    || m.contains("grok-4"),
                supports_parallel_tools: true,
                strict_turn_alternation: is_gemma || m.contains("claude") || m.contains("gemini"),
                is_reasoning_model: is_r1_or_qwq || is_openai_reasoning,
                context_window: context_window(spec.provider, &m),
                default_max_tokens: 8_192,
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

/// How many input tokens a model accepts, from the providers' documentation (checked 2026-12-23).
/// Unknown models get a cautious guess: one that is too low only compacts early, one that is too
/// high makes requests fail.
fn context_window(provider: ProviderKind, model: &str) -> usize {
    const MILLION: usize = 1_048_576;
    let name = model.rsplit('/').next().unwrap_or(model);

    // Who hosts an open model decides its window.
    match provider {
        // The hosted Llama API allows 128K, though Llama 4 itself supports more.
        ProviderKind::Meta => return 128_000,
        // `deepseek-chat` and `deepseek-reasoner` are now names for DeepSeek V4 Flash.
        ProviderKind::DeepSeek => return MILLION,
        ProviderKind::Nvidia
            if [
                "qwen4",
                "kimi-k3",
                "nemotron-3-ultra",
                "nemotron-3.5",
                "glm-5.3",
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
            v if v >= (4, 7) => 500_000,
            v if v >= (4, 0) => 256_000,
            _ => 131_072,
        };
    }
    if ["7b", "8b", "3b"].iter().any(|m| name.contains(m)) && provider != ProviderKind::Gemini {
        return 32_768;
    }
    128_000
}

/// Reads the `5.4` in `gpt-5.4-mini`, or the `4` in `gpt-4o`, as `(major, minor)`.
fn version_after(name: &str, prefix: &str) -> Option<(u32, u32)> {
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
pub struct CatalogEntry {
    pub spec: &'static str,
    pub provider: ProviderKind,
    pub family: &'static str,
    pub context_window: usize,
    pub notes: &'static str,
}

/// Curated coding-ready model catalog across the 7 core providers
/// (Gemini, OpenAI, Anthropic, Grok/xAI, NVIDIA NIM, Meta Llama API, DeepSeek)
/// plus local/offline presets. Users can register additional models with `harness models add`.
pub fn builtin_model_catalog() -> Vec<CatalogEntry> {
    vec![
        // Google Gemini
        CatalogEntry {
            spec: "gemini/gemini-3.5-flash",
            provider: ProviderKind::Gemini,
            family: "Google Gemini",
            context_window: 1_048_576,
            notes: "Fast 1M-context coding & Code Mode flagship",
        },
        CatalogEntry {
            spec: "gemini/gemini-3.5-flash-lite",
            provider: ProviderKind::Gemini,
            family: "Google Gemini",
            context_window: 1_048_576,
            notes: "Ultra-fast low-cost 1M-context coding model (6/6 eval verified)",
        },
        CatalogEntry {
            spec: "gemini/gemini-3.1-pro-preview",
            provider: ProviderKind::Gemini,
            family: "Google Gemini",
            context_window: 1_048_576,
            notes: "Deep reasoning & complex multi-file engineering",
        },
        CatalogEntry {
            spec: "gemini/gemini-4-neon",
            provider: ProviderKind::Gemini,
            family: "Google Gemini",
            context_window: 1_048_576,
            notes: "Next-gen Gemini 4 coding & reasoning",
        },
        CatalogEntry {
            spec: "gemini/gemini-flash-latest",
            provider: ProviderKind::Gemini,
            family: "Google Gemini",
            context_window: 1_048_576,
            notes: "Rolling alias for latest Gemini Flash",
        },
        CatalogEntry {
            spec: "gemini/gemini-pro-latest",
            provider: ProviderKind::Gemini,
            family: "Google Gemini",
            context_window: 1_048_576,
            notes: "Rolling alias for latest Gemini Pro",
        },
        // OpenAI
        CatalogEntry {
            spec: "openai/gpt-5",
            provider: ProviderKind::OpenAi,
            family: "OpenAI",
            context_window: 272_000,
            notes: "Flagship reasoning & coding (developer role + reasoning_effort)",
        },
        CatalogEntry {
            spec: "openai/gpt-5-mini",
            provider: ProviderKind::OpenAi,
            family: "OpenAI",
            context_window: 272_000,
            notes: "Fast low-cost reasoning & tool execution",
        },
        CatalogEntry {
            spec: "openai-responses/gpt-5-codex",
            provider: ProviderKind::OpenAiResponses,
            family: "OpenAI Responses",
            context_window: 272_000,
            notes: "Dedicated Codex model via /v1/responses API",
        },
        CatalogEntry {
            spec: "openai/o3",
            provider: ProviderKind::OpenAi,
            family: "OpenAI",
            context_window: 200_000,
            notes: "High-depth planning & debugging reasoning model",
        },
        CatalogEntry {
            spec: "openai/o4-mini",
            provider: ProviderKind::OpenAi,
            family: "OpenAI",
            context_window: 200_000,
            notes: "Fast reasoning model for CI and iteration",
        },
        CatalogEntry {
            spec: "openai/gpt-4.1",
            provider: ProviderKind::OpenAi,
            family: "OpenAI",
            context_window: 1_047_576,
            notes: "1M-context coding & instruction following",
        },
        // Anthropic
        CatalogEntry {
            spec: "anthropic/claude-opus-5-6",
            provider: ProviderKind::Anthropic,
            family: "Anthropic Claude",
            context_window: 1_000_000,
            notes: "Most capable Opus, adaptive thinking & ephemeral prompt caching",
        },
        CatalogEntry {
            spec: "anthropic/claude-sonnet-5-6",
            provider: ProviderKind::Anthropic,
            family: "Anthropic Claude",
            context_window: 1_000_000,
            notes: "Primary coding agent workhorse with prompt caching",
        },
        CatalogEntry {
            spec: "anthropic/claude-haiku-5-5",
            provider: ProviderKind::Anthropic,
            family: "Anthropic Claude",
            context_window: 1_000_000,
            notes: "Fast subagent & context-compaction tier",
        },
        CatalogEntry {
            spec: "anthropic/claude-sonnet-4-6",
            provider: ProviderKind::Anthropic,
            family: "Anthropic Claude",
            context_window: 1_000_000,
            notes: "Previous-generation Sonnet with extended thinking",
        },
        // Grok (xAI)
        CatalogEntry {
            spec: "grok/grok-4",
            provider: ProviderKind::Xai,
            family: "Grok (xAI)",
            context_window: 256_000,
            notes: "Flagship xAI reasoning & coding model",
        },
        CatalogEntry {
            spec: "grok/grok-code-fast-1",
            provider: ProviderKind::Xai,
            family: "Grok (xAI)",
            context_window: 256_000,
            notes: "Low-latency agentic coding model",
        },
        CatalogEntry {
            spec: "grok/grok-3",
            provider: ProviderKind::Xai,
            family: "Grok (xAI)",
            context_window: 131_072,
            notes: "General engineering & tool calling",
        },
        CatalogEntry {
            spec: "grok/grok-3-mini",
            provider: ProviderKind::Xai,
            family: "Grok (xAI)",
            context_window: 131_072,
            notes: "Fast reasoning model",
        },
        // NVIDIA NIM
        CatalogEntry {
            spec: "nvidia/qwen/qwen4-35b-a3b",
            provider: ProviderKind::Nvidia,
            family: "NVIDIA NIM",
            context_window: 1_048_576,
            notes: "1M-context Qwen4 MoE on NVIDIA NIM (live verified)",
        },
        CatalogEntry {
            spec: "nvidia/moonshotai/kimi-k3.1-pro",
            provider: ProviderKind::Nvidia,
            family: "NVIDIA NIM",
            context_window: 1_048_576,
            notes: "1M-context Kimi K3.1 Pro on NVIDIA NIM",
        },
        CatalogEntry {
            spec: "nvidia/nemotron-3.5-lightning-30b-a3b",
            provider: ProviderKind::Nvidia,
            family: "NVIDIA NIM",
            context_window: 1_048_576,
            notes: "Fast NVIDIA Nemotron 3.5 MoE",
        },
        CatalogEntry {
            spec: "nvidia/nemotron-3-ultra-550b-a55b",
            provider: ProviderKind::Nvidia,
            family: "NVIDIA NIM",
            context_window: 1_048_576,
            notes: "Flagship NVIDIA Nemotron Ultra reasoning model",
        },
        CatalogEntry {
            spec: "nvidia/z-ai/glm-5.3-flash",
            provider: ProviderKind::Nvidia,
            family: "NVIDIA NIM",
            context_window: 1_048_576,
            notes: "Fast GLM-5.3 Flash hosted on NVIDIA NIM",
        },
        // Meta (Llama API)
        CatalogEntry {
            spec: "meta/Llama-4-Maverick-17B-128E-Instruct-FP8",
            provider: ProviderKind::Meta,
            family: "Meta Llama API",
            context_window: 128_000,
            notes: "Llama 4 Maverick MoE multimodal & coding via api.llama.com",
        },
        CatalogEntry {
            spec: "meta/Llama-4-Scout-17B-16E-Instruct-FP8",
            provider: ProviderKind::Meta,
            family: "Meta Llama API",
            context_window: 128_000,
            notes: "Fast Llama 4 Scout via api.llama.com",
        },
        CatalogEntry {
            spec: "meta/Llama-3.3-70B-Instruct",
            provider: ProviderKind::Meta,
            family: "Meta Llama API",
            context_window: 128_000,
            notes: "Reliable 70B Llama 3.3 coding model",
        },
        // DeepSeek
        CatalogEntry {
            spec: "deepseek/deepseek-chat",
            provider: ProviderKind::DeepSeek,
            family: "DeepSeek",
            context_window: 1_048_576,
            notes: "DeepSeek V3 fast coding & tool calling",
        },
        CatalogEntry {
            spec: "deepseek/deepseek-reasoner",
            provider: ProviderKind::DeepSeek,
            family: "DeepSeek",
            context_window: 1_048_576,
            notes: "DeepSeek R1 with reasoning_content round-tripping",
        },
        // Local & Offline
        CatalogEntry {
            spec: "ollama/qwen2.5-coder:32b",
            provider: ProviderKind::Ollama,
            family: "Ollama Local",
            context_window: 128_000,
            notes: "Local NDJSON streaming, object tool arguments, auto XML fallback",
        },
        CatalogEntry {
            spec: "mock://demo",
            provider: ProviderKind::Mock,
            family: "Offline Mock",
            context_window: 128_000,
            notes: "Built-in offline coding agent demo & test model",
        },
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
/// Source: https://platform.claude.com/docs/en/about-claude/pricing (checked 2026-12-23).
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

/// Estimates USD cost from `ModelSpec` and `TokenUsage` using published list rates
/// ($ per 1M input / output tokens). Returns `0.0` for local/offline models.
/// Cache reads are discounted for Claude; for other providers they are counted at the full input
/// rate, so the estimate is an upper bound.
pub fn estimate_cost_usd(spec: &ModelSpec, usage: &TokenUsage) -> f64 {
    let m = spec.model.to_ascii_lowercase();
    let (in_per_m, out_per_m) = match spec.provider {
        ProviderKind::Ollama | ProviderKind::Command | ProviderKind::Mock => (0.0, 0.0),
        ProviderKind::Anthropic => {
            let (input, output, cache_mult) = claude_rates(&m, usage.input_tokens);
            let cached = usage.cached_tokens.min(usage.input_tokens);
            let billed_input = (usage.input_tokens - cached) as f64 + cached as f64 * cache_mult;
            return (billed_input * input + usage.output_tokens as f64 * output) / 1_000_000.0;
        }
        ProviderKind::Gemini => {
            if m.contains("flash") {
                (0.15, 0.60)
            } else {
                (1.25, 10.0)
            }
        }
        ProviderKind::DeepSeek => (0.55, 2.19),
        ProviderKind::OpenAi | ProviderKind::OpenAiResponses => {
            if m.starts_with("o3") || m.starts_with("o1") {
                (10.0, 40.0)
            } else if m.contains("mini") || m.contains("nano") {
                (0.15, 0.60)
            } else {
                (2.50, 10.0)
            }
        }
        ProviderKind::Xai => {
            if m.contains("mini") || m.contains("fast") {
                (0.30, 0.50)
            } else {
                (3.0, 15.0)
            }
        }
        ProviderKind::Meta | ProviderKind::Nvidia => (0.40, 1.20),
        _ => (1.0, 3.0),
    };
    (usage.input_tokens as f64 / 1_000_000.0) * in_per_m
        + (usage.output_tokens as f64 / 1_000_000.0) * out_per_m
}
