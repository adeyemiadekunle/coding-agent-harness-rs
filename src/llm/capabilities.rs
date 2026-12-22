use crate::llm::types::TokenUsage;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Supported LLM wire protocols and provider backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    OpenAi,
    OpenAiResponses,
    Anthropic,
    Gemini,
    Ollama,
    OpenRouter,
    DeepSeek,
    Groq,
    Together,
    Mistral,
    Xai,
    AzureOpenAi,
    Bedrock,
    Fireworks,
    Cerebras,
    SambaNova,
    Perplexity,
    Cohere,
    HuggingFace,
    OpenAiCompatible,
    Nvidia,
    Command,
    Mock,
}

impl ProviderKind {
    pub fn all() -> &'static [ProviderKind] {
        &[
            Self::OpenAi,
            Self::OpenAiResponses,
            Self::Anthropic,
            Self::Gemini,
            Self::Nvidia,
            Self::Ollama,
            Self::OpenRouter,
            Self::DeepSeek,
            Self::Groq,
            Self::Together,
            Self::Mistral,
            Self::Xai,
            Self::AzureOpenAi,
            Self::Bedrock,
            Self::Fireworks,
            Self::Cerebras,
            Self::SambaNova,
            Self::Perplexity,
            Self::Cohere,
            Self::HuggingFace,
            Self::OpenAiCompatible,
            Self::Command,
            Self::Mock,
        ]
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenAiResponses => "openai-responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::Ollama => "ollama",
            Self::OpenRouter => "openrouter",
            Self::DeepSeek => "deepseek",
            Self::Groq => "groq",
            Self::Together => "together",
            Self::Mistral => "mistral",
            Self::Xai => "xai",
            Self::AzureOpenAi => "azure",
            Self::Bedrock => "bedrock",
            Self::Fireworks => "fireworks",
            Self::Cerebras => "cerebras",
            Self::SambaNova => "sambanova",
            Self::Perplexity => "perplexity",
            Self::Cohere => "cohere",
            Self::HuggingFace => "huggingface",
            Self::Nvidia => "nvidia",
            Self::OpenAiCompatible => "compatible",
            Self::Command => "cmd",
            Self::Mock => "mock",
        }
    }

    pub fn default_base_url(&self) -> Option<&'static str> {
        match self {
            Self::OpenAi | Self::OpenAiResponses => Some("https://api.openai.com/v1"),
            Self::Anthropic => Some("https://api.anthropic.com/v1"),
            Self::Gemini => Some("https://generativelanguage.googleapis.com/v1beta"),
            Self::Ollama => Some("http://127.0.0.1:11434"),
            Self::OpenRouter => Some("https://openrouter.ai/api/v1"),
            Self::DeepSeek => Some("https://api.deepseek.com/v1"),
            Self::Groq => Some("https://api.groq.com/openai/v1"),
            Self::Together => Some("https://api.together.xyz/v1"),
            Self::Mistral => Some("https://api.mistral.ai/v1"),
            Self::Xai => Some("https://api.x.ai/v1"),
            Self::AzureOpenAi => None,
            Self::Bedrock => Some("http://127.0.0.1:8080/v1"),
            Self::Fireworks => Some("https://api.fireworks.ai/inference/v1"),
            Self::Cerebras => Some("https://api.cerebras.ai/v1"),
            Self::SambaNova => Some("https://api.sambanova.ai/v1"),
            Self::Perplexity => Some("https://api.perplexity.ai"),
            Self::Cohere => Some("https://api.cohere.com/compatibility/v1"),
            Self::HuggingFace => Some("https://router.huggingface.co/v1"),
            Self::Nvidia => Some("https://integrate.api.nvidia.com/v1"),
            Self::OpenAiCompatible => Some("http://127.0.0.1:8080/v1"),
            Self::Command | Self::Mock => None,
        }
    }

    pub fn env_api_key_vars(&self) -> &'static [&'static str] {
        match self {
            Self::OpenAi | Self::OpenAiResponses => &["OPENAI_API_KEY"],
            Self::Anthropic => &["ANTHROPIC_API_KEY"],
            Self::Gemini => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
            Self::Ollama => &[],
            Self::OpenRouter => &["OPENROUTER_API_KEY"],
            Self::DeepSeek => &["DEEPSEEK_API_KEY"],
            Self::Groq => &["GROQ_API_KEY"],
            Self::Together => &["TOGETHER_API_KEY"],
            Self::Mistral => &["MISTRAL_API_KEY"],
            Self::Xai => &["XAI_API_KEY"],
            Self::AzureOpenAi => &["AZURE_OPENAI_API_KEY", "OPENAI_API_KEY"],
            Self::Bedrock => &["AWS_BEARER_TOKEN_BEDROCK", "BEDROCK_API_KEY"],
            Self::Fireworks => &["FIREWORKS_API_KEY"],
            Self::Cerebras => &["CEREBRAS_API_KEY"],
            Self::SambaNova => &["SAMBANOVA_API_KEY"],
            Self::Perplexity => &["PERPLEXITY_API_KEY"],
            Self::Cohere => &["COHERE_API_KEY"],
            Self::HuggingFace => &["HF_TOKEN", "HUGGINGFACE_API_KEY"],
            Self::Nvidia => &["NVIDIA_API_KEY", "NGC_API_KEY"],
            Self::OpenAiCompatible => &["OPENAI_API_KEY", "LLM_API_KEY", "API_KEY"],
            Self::Command | Self::Mock => &[],
        }
    }

    pub fn from_prefix(prefix: &str) -> Option<Self> {
        match prefix.trim().to_ascii_lowercase().as_str() {
            "openai" | "oai" => Some(Self::OpenAi),
            "openai-responses" | "responses" => Some(Self::OpenAiResponses),
            "anthropic" | "claude" => Some(Self::Anthropic),
            "gemini" | "google" => Some(Self::Gemini),
            "ollama" => Some(Self::Ollama),
            "openrouter" => Some(Self::OpenRouter),
            "deepseek" => Some(Self::DeepSeek),
            "groq" => Some(Self::Groq),
            "together" => Some(Self::Together),
            "mistral" => Some(Self::Mistral),
            "xai" | "grok" => Some(Self::Xai),
            "azure" | "azure-openai" => Some(Self::AzureOpenAi),
            "bedrock" | "aws-bedrock" => Some(Self::Bedrock),
            "fireworks" => Some(Self::Fireworks),
            "cerebras" => Some(Self::Cerebras),
            "sambanova" => Some(Self::SambaNova),
            "perplexity" | "pplx" => Some(Self::Perplexity),
            "cohere" => Some(Self::Cohere),
            "hf" | "huggingface" => Some(Self::HuggingFace),
            "nvidia" | "nim" | "nv" => Some(Self::Nvidia),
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
        } else if lower.starts_with("mistral-") || lower.starts_with("codestral") {
            ProviderKind::Mistral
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
            ProviderKind::OpenAi | ProviderKind::OpenAiResponses | ProviderKind::AzureOpenAi => {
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
                        context_window: 200_000,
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
                        context_window: 128_000,
                        default_max_tokens: 8_192,
                    }
                }
            }
            ProviderKind::Anthropic => Self {
                provider: spec.provider,
                tool_call_mode: ToolCallMode::Auto,
                system_role_mode: SystemRoleMode::System,
                supports_streaming: true,
                supports_temperature: true,
                supports_thinking: true,
                supports_vision: true,
                supports_parallel_tools: true,
                strict_turn_alternation: true,
                is_reasoning_model: m.contains("thinking")
                    || m.contains("opus-4")
                    || m.contains("sonnet-4")
                    || m.contains("haiku-4")
                    || m.contains("3-7")
                    || m.contains("3.7"),
                context_window: 200_000,
                default_max_tokens: 8_192,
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
                context_window: if is_gemma { 128_000 } else { 1_000_000 },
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
                context_window: 128_000,
                default_max_tokens: 8_192,
            },
            ProviderKind::Ollama
            | ProviderKind::OpenRouter
            | ProviderKind::Groq
            | ProviderKind::Together
            | ProviderKind::Mistral
            | ProviderKind::Xai
            | ProviderKind::Bedrock
            | ProviderKind::Fireworks
            | ProviderKind::Cerebras
            | ProviderKind::SambaNova
            | ProviderKind::Perplexity
            | ProviderKind::Cohere
            | ProviderKind::HuggingFace
            | ProviderKind::Nvidia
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
                context_window: if m.contains("gemini") {
                    1_000_000
                } else if m.contains("claude") || m.contains("o3") || m.contains("gpt-5") {
                    200_000
                } else if m.contains("7b") || m.contains("8b") || m.contains("3b") {
                    32_768
                } else {
                    128_000
                },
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

/// Entry in the built-in model catalog displayed by `harness models`.
pub struct CatalogEntry {
    pub spec: &'static str,
    pub family: &'static str,
    pub notes: &'static str,
}

pub fn builtin_model_catalog() -> Vec<CatalogEntry> {
    vec![
        CatalogEntry {
            spec: "openai/<model>",
            family: "OpenAI Chat",
            notes: "Any OpenAI Chat/Reasoning model; auto-adapts max_completion_tokens & reasoning_effort",
        },
        CatalogEntry {
            spec: "openai-responses/<model>",
            family: "OpenAI Responses",
            notes: "Responses API (/v1/responses), reasoning summaries, coding",
        },
        CatalogEntry {
            spec: "anthropic/<model>",
            family: "Anthropic Claude",
            notes: "Ephemeral prompt caching, extended thinking + signatures, strict alternation",
        },
        CatalogEntry {
            spec: "gemini/<model>",
            family: "Google Gemini",
            notes: "1M context, thought signatures, schema sanitizer, auto thinkingBudget/Level",
        },
        CatalogEntry {
            spec: "nvidia/<org>/<model>",
            family: "NVIDIA NIM",
            notes: "integrate.api.nvidia.com/v1, NVIDIA_API_KEY, preserves org/model IDs",
        },
        CatalogEntry {
            spec: "deepseek/<model>",
            family: "DeepSeek",
            notes: "Reasoning content round-trip, auto XML fallback if needed",
        },
        CatalogEntry {
            spec: "openrouter/<org>/<model>",
            family: "OpenRouter",
            notes: "Multi-slash model ID routing via OpenRouter",
        },
        CatalogEntry {
            spec: "groq/<model>",
            family: "Groq",
            notes: "Fast OpenAI-compatible inference",
        },
        CatalogEntry {
            spec: "together/<org>/<model>",
            family: "Together AI",
            notes: "Open-weight models via Together OpenAI-compatible endpoint",
        },
        CatalogEntry {
            spec: "mistral/<model>",
            family: "Mistral AI",
            notes: "Mistral Chat & Codestral models",
        },
        CatalogEntry {
            spec: "xai/<model>",
            family: "xAI Grok",
            notes: "xAI OpenAI-compatible endpoint",
        },
        CatalogEntry {
            spec: "azure/<deployment>",
            family: "Azure OpenAI",
            notes: "Deployment URL + api-key header + reasoning_effort",
        },
        CatalogEntry {
            spec: "bedrock/<model>",
            family: "AWS Bedrock",
            notes: "Gateway OpenAI-compatible endpoint (BEDROCK_BASE_URL)",
        },
        CatalogEntry {
            spec: "fireworks/<model>",
            family: "Fireworks AI",
            notes: "Fast open-weight inference, multi-slash IDs",
        },
        CatalogEntry {
            spec: "cerebras/<model>",
            family: "Cerebras",
            notes: "Ultra-low-latency wafer-scale inference",
        },
        CatalogEntry {
            spec: "sambanova/<model>",
            family: "SambaNova",
            notes: "SambaNova Cloud OpenAI-compatible endpoint",
        },
        CatalogEntry {
            spec: "perplexity/<model>",
            family: "Perplexity",
            notes: "Web-grounded Sonar models",
        },
        CatalogEntry {
            spec: "cohere/<model>",
            family: "Cohere",
            notes: "Cohere OpenAI-compatible v1 endpoint",
        },
        CatalogEntry {
            spec: "huggingface/<org>/<model>",
            family: "HuggingFace Router",
            notes: "HF Inference Router OpenAI-compatible endpoint",
        },
        CatalogEntry {
            spec: "ollama/<model>:<tag>",
            family: "Ollama Local",
            notes: "Local NDJSON streaming, object tool arguments, auto XML fallback",
        },
        CatalogEntry {
            spec: "compatible/<model>",
            family: "OpenAI-Compatible",
            notes: "Any custom vLLM / llama.cpp / LM Studio / SGLang endpoint",
        },
        CatalogEntry {
            spec: "cmd://<command>",
            family: "Local CLI Subprocess",
            notes: "Stdin/stdout subprocess model using XML/ReAct tool calling",
        },
        CatalogEntry {
            spec: "mock://demo",
            family: "Offline Mock",
            notes: "Built-in offline coding agent demo & testing model",
        },
    ]
}

/// Estimates USD cost from `ModelSpec` and `TokenUsage` using published list rates
/// ($ per 1M input / output tokens). Returns `0.0` for local/offline models.
pub fn estimate_cost_usd(spec: &ModelSpec, usage: &TokenUsage) -> f64 {
    let m = spec.model.to_ascii_lowercase();
    let (in_per_m, out_per_m) = match spec.provider {
        ProviderKind::Ollama | ProviderKind::Command | ProviderKind::Mock => (0.0, 0.0),
        ProviderKind::Anthropic => {
            if m.contains("opus") {
                (15.0, 75.0)
            } else if m.contains("haiku") {
                (0.8, 4.0)
            } else {
                (3.0, 15.0)
            }
        }
        ProviderKind::Gemini => {
            if m.contains("flash") {
                (0.15, 0.60)
            } else {
                (1.25, 10.0)
            }
        }
        ProviderKind::DeepSeek => (0.55, 2.19),
        ProviderKind::OpenAi | ProviderKind::OpenAiResponses | ProviderKind::AzureOpenAi => {
            if m.starts_with("o3") || m.starts_with("o1") {
                (10.0, 40.0)
            } else if m.contains("mini") || m.contains("nano") {
                (0.15, 0.60)
            } else {
                (2.50, 10.0)
            }
        }
        _ => (1.0, 3.0),
    };
    (usage.input_tokens as f64 / 1_000_000.0) * in_per_m
        + (usage.output_tokens as f64 / 1_000_000.0) * out_per_m
}
