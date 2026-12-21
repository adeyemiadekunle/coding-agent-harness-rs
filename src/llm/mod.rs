pub mod capabilities;
pub mod normalize;
pub mod providers;
pub mod react_xml;
pub mod transport;
pub mod types;

use capabilities::{ModelCapabilities, ModelSpec, ProviderKind, ToolCallMode};
use normalize::{prepare_request, PreparedRequest};
use providers::{
    anthropic::AnthropicProvider,
    gemini::GeminiProvider,
    ollama::OllamaProvider,
    openai::OpenAiChatProvider,
    openai_responses::OpenAiResponsesProvider,
    subproc::{CommandProvider, MockProvider},
};
use react_xml::{extract_thinking_and_tool_calls, XmlStreamFilter};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use transport::{DefaultHttpTransport, HttpTransport, LlmError};
use types::{CompletionRequest, CompletionResponse, ContentPart, Message, StopReason, StreamEvent};

/// Provider-agnostic trait implemented by every LLM backend.
pub trait LlmProvider: Send + Sync {
    fn complete(
        &self,
        prep: &PreparedRequest,
        caps: &ModelCapabilities,
        on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError>;
}

/// Configuration overrides when constructing an `LlmClient`.
#[derive(Clone, Default)]
pub struct ClientOptions {
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub tool_mode_override: Option<ToolCallMode>,
    pub system_role_override: Option<capabilities::SystemRoleMode>,
    pub context_window_override: Option<usize>,
    pub extra_headers: BTreeMap<String, String>,
    pub transport: Option<Arc<dyn HttpTransport>>,
}

impl std::fmt::Debug for ClientOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientOptions")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("tool_mode_override", &self.tool_mode_override)
            .field("system_role_override", &self.system_role_override)
            .field("context_window_override", &self.context_window_override)
            .field("has_custom_transport", &self.transport.is_some())
            .finish()
    }
}

/// Universal LLM client that normalizes requests for any model, handles streaming,
/// and automatically falls back from native tool calling to XML/ReAct on models
/// that reject or ignore native `tools`.
pub struct LlmClient {
    pub spec: ModelSpec,
    pub capabilities: ModelCapabilities,
    pub provider: Arc<dyn LlmProvider>,
    pub default_headers: BTreeMap<String, String>,
    pub force_xml_fallback: AtomicBool,
}

impl LlmClient {
    pub fn from_spec(spec_str: &str, opts: ClientOptions) -> Self {
        let spec = ModelSpec::parse(spec_str);
        let mut capabilities = ModelCapabilities::infer(&spec);
        if let Some(tm) = opts.tool_mode_override {
            capabilities.tool_call_mode = tm;
        }
        if let Some(sr) = opts.system_role_override {
            capabilities.system_role_mode = sr;
        }
        if let Some(cw) = opts.context_window_override {
            capabilities.context_window = cw;
        }

        let transport: Arc<dyn HttpTransport> = opts
            .transport
            .unwrap_or_else(|| Arc::new(DefaultHttpTransport));
        let base_url = opts
            .base_url
            .or_else(|| resolve_base_url_env(spec.provider))
            .or_else(|| spec.provider.default_base_url().map(ToString::to_string))
            .unwrap_or_default();
        let api_key = opts
            .api_key
            .or_else(|| resolve_api_key_env(spec.provider));

        let provider: Arc<dyn LlmProvider> = match spec.provider {
            ProviderKind::Anthropic => Arc::new(AnthropicProvider::new(base_url, api_key, transport)),
            ProviderKind::Gemini => Arc::new(GeminiProvider::new(base_url, api_key, transport)),
            ProviderKind::Ollama => Arc::new(OllamaProvider::new(base_url, transport)),
            ProviderKind::OpenAiResponses => {
                Arc::new(OpenAiResponsesProvider::new(base_url, api_key, transport))
            }
            ProviderKind::Command => Arc::new(CommandProvider::new(spec.model.clone())),
            ProviderKind::Mock => Arc::new(MockProvider::new(spec.model.clone())),
            ProviderKind::OpenAi
            | ProviderKind::OpenRouter
            | ProviderKind::DeepSeek
            | ProviderKind::Groq
            | ProviderKind::Together
            | ProviderKind::Mistral
            | ProviderKind::Xai
            | ProviderKind::AzureOpenAi
            | ProviderKind::Bedrock
            | ProviderKind::Fireworks
            | ProviderKind::Cerebras
            | ProviderKind::SambaNova
            | ProviderKind::Perplexity
            | ProviderKind::Cohere
            | ProviderKind::HuggingFace
            | ProviderKind::OpenAiCompatible => Arc::new(OpenAiChatProvider::new(
                spec.provider,
                base_url,
                api_key,
                transport,
            )),
        };

        Self {
            spec,
            capabilities,
            provider,
            default_headers: opts.extra_headers,
            force_xml_fallback: AtomicBool::new(false),
        }
    }

    pub fn with_custom_provider(
        spec: ModelSpec,
        capabilities: ModelCapabilities,
        provider: Arc<dyn LlmProvider>,
    ) -> Self {
        Self {
            spec,
            capabilities,
            provider,
            default_headers: BTreeMap::new(),
            force_xml_fallback: AtomicBool::new(false),
        }
    }

    /// Executes a completion request, returning `(CompletionResponse, activated_xml_fallback)`.
    pub fn complete(
        &self,
        req: &CompletionRequest,
        mut on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<(CompletionResponse, bool), LlmError> {
        let merged_req;
        let effective_req = if !self.default_headers.is_empty() {
            let mut r = req.clone();
            for (k, v) in &self.default_headers {
                r.extra_headers.entry(k.clone()).or_insert_with(|| v.clone());
            }
            merged_req = r;
            &merged_req
        } else {
            req
        };

        let force_xml = self.force_xml_fallback.load(Ordering::Relaxed);
        let mut prep = prepare_request(effective_req, &self.capabilities, force_xml);
        let mut activated_fallback = false;
        let mut run_attempt = |prep_req: &PreparedRequest| -> Result<CompletionResponse, LlmError> {
            let mut xml_filter = XmlStreamFilter::default();
            let has_cb = on_event.is_some();
            let r = {
                let mut forward = |ev: StreamEvent| {
                    if let Some(ref mut cb) = on_event {
                        match ev {
                            StreamEvent::TextDelta(t) => {
                                for filtered in xml_filter.push(&t) {
                                    cb(filtered);
                                }
                            }
                            other => cb(other),
                        }
                    }
                };
                self.provider.complete(
                    prep_req,
                    &self.capabilities,
                    if has_cb { Some(&mut forward) } else { None },
                )?
            };
            if let Some(ref mut cb) = on_event {
                for flushed in xml_filter.finish() {
                    cb(flushed);
                }
            }
            Ok(r)
        };

        let mut resp = match run_attempt(&prep) {
            Ok(r) => r,
            Err(LlmError::UnsupportedTools(_))
                if !force_xml
                    && self.capabilities.tool_call_mode == ToolCallMode::Auto
                    && !effective_req.tools.is_empty() =>
            {
                self.force_xml_fallback.store(true, Ordering::Relaxed);
                activated_fallback = true;
                prep = prepare_request(effective_req, &self.capabilities, true);
                run_attempt(&prep)?
            }
            Err(e) => return Err(e),
        };

        // Post-process plain-text `<think>` and `<tool_call>` blocks when using XML tools
        // or when an Auto model emitted XML tool calls in plain text instead of wire `tool_calls`.
        let known_tools: BTreeSet<String> = req.tools.iter().map(|t| t.name.clone()).collect();
        let parse_xml_calls = (prep.using_xml_tools
            || (self.capabilities.tool_call_mode == ToolCallMode::Auto
                && !req.tools.is_empty()
                && !resp.message.has_tool_calls()))
            && !resp.message.has_tool_calls();

        let raw_text = resp.message.text_content();
        if !raw_text.is_empty() {
            let extracted = extract_thinking_and_tool_calls(
                &raw_text,
                if known_tools.is_empty() {
                    None
                } else {
                    Some(&known_tools)
                },
                parse_xml_calls,
            );

            if !extracted.thinking_blocks.is_empty() || !extracted.tool_calls.is_empty() {
                let mut new_parts = Vec::new();
                for part in &resp.message.parts {
                    if !matches!(part, ContentPart::Text { .. }) {
                        new_parts.push(part.clone());
                    }
                }
                for th in extracted.thinking_blocks {
                    new_parts.push(ContentPart::Thinking {
                        text: th,
                        signature: None,
                    });
                }
                if !extracted.visible_text.is_empty() {
                    new_parts.push(ContentPart::text(extracted.visible_text));
                }
                for tc in extracted.tool_calls {
                    new_parts.push(ContentPart::ToolCall(tc));
                }
                resp.message = Message {
                    role: resp.message.role,
                    parts: new_parts,
                };
                if resp.message.has_tool_calls() {
                    resp.stop_reason = StopReason::ToolUse;
                }
            }
        }

        Ok((resp, activated_fallback))
    }
}

fn resolve_base_url_env(provider: ProviderKind) -> Option<String> {
    if let Ok(v) = std::env::var("HARNESS_BASE_URL") {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    match provider {
        ProviderKind::Ollama => std::env::var("OLLAMA_HOST").ok().filter(|s| !s.is_empty()),
        ProviderKind::OpenAi | ProviderKind::OpenAiResponses => {
            std::env::var("OPENAI_BASE_URL").ok().filter(|s| !s.is_empty())
        }
        ProviderKind::Anthropic => std::env::var("ANTHROPIC_BASE_URL")
            .ok()
            .filter(|s| !s.is_empty()),
        ProviderKind::Gemini => std::env::var("GEMINI_BASE_URL").ok().filter(|s| !s.is_empty()),
        ProviderKind::AzureOpenAi => std::env::var("AZURE_OPENAI_ENDPOINT")
            .ok()
            .filter(|s| !s.is_empty()),
        ProviderKind::Bedrock => std::env::var("BEDROCK_BASE_URL").ok().filter(|s| !s.is_empty()),
        _ => None,
    }
}

fn resolve_api_key_env(provider: ProviderKind) -> Option<String> {
    if let Ok(v) = std::env::var("HARNESS_API_KEY") {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    for var in provider.env_api_key_vars() {
        if let Ok(v) = std::env::var(var) {
            if !v.trim().is_empty() {
                return Some(v);
            }
        }
    }
    None
}
