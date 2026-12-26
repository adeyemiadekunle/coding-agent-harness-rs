pub use kestrel_core::capabilities;
pub(crate) mod clouds;
pub use kestrel_core::normalize;
mod openrouter;
#[doc(hidden)]
pub mod providers;
pub use kestrel_core::react_xml;
pub mod transport;
pub use kestrel_core::thinking;
pub use kestrel_core::types;
mod level_cap;
pub mod web_search;

use capabilities::{
    estimate_cost_usd as default_estimate_cost_usd, ModelCapabilities, ModelSpec, ProviderKind,
    ToolCallMode,
};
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
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use thinking::ThinkingLevel;
use transport::{classify_http_error, DefaultHttpTransport, HttpTransport, LlmError};
use types::{
    CompletionRequest, CompletionResponse, ContentPart, Message, StopReason, StreamEvent,
    TokenUsage,
};

/// Provider-agnostic trait implemented by every LLM backend.
pub trait LlmProvider: Send + Sync {
    fn complete(
        &self,
        prep: &PreparedRequest,
        caps: &ModelCapabilities,
        on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError>;

    /// What the model gets in place of a thinking level, if its server refused that one before.
    fn thinking_level(&self, level: ThinkingLevel) -> Option<ThinkingLevel> {
        Some(level)
    }

    /// Whether the company behind the model can search the web for it.
    fn has_web_search(&self) -> bool {
        false
    }

    /// Lets the model answer `query` with a search that its company runs.
    fn web_search(
        &self,
        _model: &str,
        _query: &str,
        _extra_headers: &BTreeMap<String, String>,
    ) -> Result<web_search::WebAnswer, LlmError> {
        Err(LlmError::Setup("this model cannot search the web".into()))
    }
}

/// Configuration overrides when constructing an `LlmClient`.
#[derive(Clone, Default)]
pub struct ClientOptions {
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub tool_mode_override: Option<ToolCallMode>,
    pub system_role_override: Option<capabilities::SystemRoleMode>,
    pub context_window_override: Option<usize>,
    pub is_reasoning_model: Option<bool>,
    pub supports_vision: Option<bool>,
    pub supports_temperature: Option<bool>,
    pub input_cost_per_m: Option<f64>,
    /// What input from the provider's cache costs.
    pub cached_input_cost_per_m: Option<f64>,
    pub output_cost_per_m: Option<f64>,
    /// Keeps the conversation in Claude's cache for an hour instead of 5 minutes, which costs more.
    pub long_cache: bool,
    /// How much the model thinks, unless a session says otherwise.
    pub thinking_level: Option<ThinkingLevel>,
    /// The same as a number of tokens. A level counts instead of it.
    pub thinking_budget_tokens: Option<u32>,
    pub extra_headers: BTreeMap<String, String>,
    pub transport: Option<Arc<dyn HttpTransport>>,
}

/// Live model metadata returned by querying a provider's `/models` endpoint.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct RemoteModelInfo {
    pub id: String,
    pub spec: String,
    pub provider: ProviderKind,
    pub display_name: Option<String>,
    pub context_window: Option<usize>,
    pub coding_suitable: bool,
}

/// Returns `false` for non-coding modality models (TTS, image/video/music generation,
/// embeddings, rerankers, transcription, safety guards, PII extractors, robotics, etc.).
pub fn is_coding_suitable_model(id: &str, display_name: Option<&str>) -> bool {
    let lower_id = id.to_ascii_lowercase();
    let lower_name = display_name.unwrap_or("").to_ascii_lowercase();
    let excluded_tokens = [
        "embed",
        "rerank",
        "tts",
        "transcribe",
        "whisper",
        "speech",
        "lyria",
        "imagen",
        "-image",
        "image-",
        "nano-banana",
        "nvclip",
        "clip",
        "video-detector",
        "nemoguard",
        "safety-guard",
        "moderation",
        "gliner",
        "-pii",
        "translate",
        "robotics",
        "computer-use",
        "dall-e",
        "sora",
        "veo",
        "realtime",
        "gemini-omni",
        "deep-research",
        "antigravity",
        "imagine",
        "muse-video",
        "-voice",
        "decision",
        "decider",
    ];
    for tok in excluded_tokens {
        if lower_id.contains(tok) || lower_name.contains(tok) {
            return false;
        }
    }
    true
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
#[non_exhaustive]
pub struct LlmClient {
    pub spec: ModelSpec,
    pub capabilities: ModelCapabilities,
    pub provider: Arc<dyn LlmProvider>,
    pub default_headers: BTreeMap<String, String>,
    pub cost_per_m: Option<(f64, f64)>,
    pub base_url_override: Option<String>,
    pub api_key_override: Option<String>,
    options: ClientOptions,
    /// Why the administrator does not allow this model.
    refused: Option<String>,
    pub force_xml_fallback: AtomicBool,
}

impl LlmClient {
    pub fn from_spec(spec_str: &str, opts: ClientOptions) -> Self {
        let options = opts.clone();
        let spec = ModelSpec::parse(spec_str);
        let base_url = effective_base_url(spec.provider, opts.base_url.as_deref());
        let refused = crate::managed::rules().check_model(&spec, &base_url).err();
        let mut capabilities = ModelCapabilities::infer(&spec);
        if spec.provider == ProviderKind::OpenRouter && refused.is_none() {
            if let Some(facts) = openrouter::lookup(&spec.model, &base_url, opts.transport.as_ref())
            {
                openrouter::apply(&facts, &mut capabilities);
            }
        }
        if let Some(tm) = opts.tool_mode_override {
            capabilities.tool_call_mode = tm;
        }
        if let Some(sr) = opts.system_role_override {
            capabilities.system_role_mode = sr;
        }
        if let Some(cw) = opts.context_window_override {
            capabilities.context_window = cw;
        }
        if let Some(r) = opts.is_reasoning_model {
            capabilities.is_reasoning_model = r;
        }
        if let Some(v) = opts.supports_vision {
            capabilities.supports_vision = v;
        }
        if let Some(t) = opts.supports_temperature {
            capabilities.supports_temperature = t;
        }

        let transport: Arc<dyn HttpTransport> = opts
            .transport
            .unwrap_or_else(|| Arc::new(DefaultHttpTransport));
        let base_url_override = opts.base_url.clone();
        let api_key_override = opts.api_key.clone();
        let api_key = opts
            .api_key
            .or_else(|| resolve_api_key(spec.provider, &base_url));
        if let Some(key) = &api_key {
            crate::secrets::register(key);
        }
        let deployment = spec.deployment().map(ToString::to_string);
        let (base_url, api_key, transport) = if spec.provider.is_cloud() {
            let (base_url, transport) = clouds::connect(&spec, &base_url, api_key, transport);
            // The connection adds the key.
            (base_url, Some(String::new()), transport)
        } else {
            (base_url, api_key, transport)
        };

        // A cloud takes requests in the format of the company that made the model.
        let provider: Arc<dyn LlmProvider> = match spec.original().provider {
            ProviderKind::Anthropic => {
                let mut claude = AnthropicProvider::new(base_url, api_key, transport);
                claude.long_cache = opts.long_cache;
                claude.deployment = deployment;
                claude.on_vertex = spec.provider == ProviderKind::Vertex;
                Arc::new(claude)
            }
            ProviderKind::Gemini => Arc::new(GeminiProvider::new(base_url, api_key, transport)),
            ProviderKind::Ollama => Arc::new(OllamaProvider::new(base_url, transport)),
            // OpenAI offers tool calls for several GPT-6 models only through its Responses API.
            // Other servers speaking OpenAI's protocol may not have that API.
            ProviderKind::OpenAi
                if base_url.starts_with("https://api.openai.com/")
                    && spec.model.to_ascii_lowercase().starts_with("gpt-6") =>
            {
                Arc::new(OpenAiResponsesProvider::new(base_url, api_key, transport))
            }
            ProviderKind::OpenAiResponses => {
                let mut openai = OpenAiResponsesProvider::new(base_url, api_key, transport);
                openai.deployment = deployment;
                Arc::new(openai)
            }
            ProviderKind::Command => Arc::new(CommandProvider::new(spec.model.clone())),
            ProviderKind::Mock => Arc::new(MockProvider::new(spec.model.clone())),
            // All others speak OpenAI's protocol.
            _ => {
                let mut chat = OpenAiChatProvider::new(spec.provider, base_url, api_key, transport);
                chat.deployment = deployment;
                Arc::new(chat)
            }
        };

        let cost_per_m = match (opts.input_cost_per_m, opts.output_cost_per_m) {
            (Some(i), Some(o)) => Some((i, o)),
            (Some(i), None) => Some((i, i * 3.0)),
            (None, Some(o)) => Some((o / 3.0, o)),
            (None, None) => None,
        };

        Self {
            spec,
            capabilities,
            provider,
            default_headers: opts.extra_headers,
            cost_per_m,
            base_url_override,
            api_key_override,
            options,
            refused,
            force_xml_fallback: AtomicBool::new(false),
        }
    }

    /// Fails if the administrator of this computer does not allow the model.
    pub fn check_allowed(&self) -> Result<(), LlmError> {
        let refused = self.refused.clone();
        refused.map_or(Ok(()), |why| Err(LlmError::Setup(why)))
    }

    /// The options this client was built with, for building a variation of it.
    pub fn options(&self) -> ClientOptions {
        self.options.clone()
    }

    /// The level that the model has in place of this one, as far as Kestrel knows. `None` if it has
    /// none.
    pub fn thinking_level(&self, level: ThinkingLevel) -> Option<ThinkingLevel> {
        self.level_of_model(level)
            .and_then(|level| self.provider.thinking_level(level))
    }

    /// The levels that the model has.
    pub fn thinking_levels(&self) -> Vec<ThinkingLevel> {
        let levels = ThinkingLevel::ALL.into_iter();
        levels
            .filter(|level| self.thinking_level(*level) == Some(*level))
            .collect()
    }

    fn level_of_model(&self, level: ThinkingLevel) -> Option<ThinkingLevel> {
        level
            .for_model(&self.spec.original())
            .filter(|_| self.capabilities.supports_thinking)
    }

    /// Sets how much the model thinks: as the session wants it, or else as the settings do.
    pub(crate) fn set_thinking(
        &self,
        req: &mut CompletionRequest,
        level: Option<ThinkingLevel>,
        budget: Option<u32>,
    ) {
        (req.thinking_level, req.thinking_budget_tokens) = match (level, budget) {
            (None, None) => (
                self.options.thinking_level,
                self.options.thinking_budget_tokens,
            ),
            own => own,
        };
    }

    /// Thinking counts as a part of the reply, so a model that thinks a lot needs a longer one.
    fn room_to_think(&self, level: Option<ThinkingLevel>) -> Option<u32> {
        let spec = self.spec.original();
        let most = match level? {
            ThinkingLevel::Xhigh | ThinkingLevel::Max => 64_000,
            _ => 32_000,
        };
        let has_long_replies = match spec.provider {
            ProviderKind::Anthropic => capabilities::claude_version(&spec.model)
                .is_some_and(|(_, major, minor)| (major, minor) >= (4, 6)),
            ProviderKind::OpenAi | ProviderKind::OpenAiResponses | ProviderKind::Gemini => {
                self.capabilities.default_max_tokens >= 32_000
            }
            _ => false,
        };
        (has_long_replies && self.capabilities.context_window >= 200_000)
            .then(|| most.max(self.capabilities.default_max_tokens))
    }

    /// Fills in this client's key and endpoint for another model, if it uses the same provider and
    /// `opts` names neither. They are never split up or handed to a different provider.
    pub fn share_connection(&self, spec: &str, opts: &mut ClientOptions) {
        if crate::credentials::same_provider(self.spec.provider, ModelSpec::parse(spec).provider)
            && opts.api_key.is_none()
            && (opts.base_url.is_none() || opts.base_url == self.base_url_override)
        {
            opts.base_url = self.base_url_override.clone();
            opts.api_key = self.api_key_override.clone();
        }
    }

    pub fn with_custom_provider(
        spec: ModelSpec,
        capabilities: ModelCapabilities,
        provider: Arc<dyn LlmProvider>,
    ) -> Self {
        Self {
            refused: crate::managed::rules().check_name(&spec).err(),
            spec,
            capabilities,
            provider,
            default_headers: BTreeMap::new(),
            cost_per_m: None,
            base_url_override: None,
            api_key_override: None,
            options: ClientOptions::default(),
            force_xml_fallback: AtomicBool::new(false),
        }
    }

    /// What one request cost. Add up the results, not the tokens: some prices depend on the size.
    pub fn estimate_cost_usd(&self, usage: &TokenUsage) -> f64 {
        let cost = |usage: &TokenUsage| match self.cost_per_m {
            Some(prices) => {
                let cached = self.options.cached_input_cost_per_m;
                capabilities::estimate_cost_at_prices(&self.spec, usage, prices, cached)
            }
            None => {
                let base_url =
                    effective_base_url(self.spec.provider, self.base_url_override.as_deref());
                default_estimate_cost_usd(&self.spec, usage)
                    * clouds::surcharge(&self.spec, &base_url)
            }
        };
        let normal = cost(usage);
        let is_claude = self.spec.original().provider == ProviderKind::Anthropic;
        if !(self.options.long_cache && is_claude) {
            return normal;
        }
        // Keeping input for an hour costs as much again as the input, not a quarter of it.
        let mut without = *usage;
        without.cache_write_tokens = 0;
        normal + 3.0 * (normal - cost(&without))
    }

    /// Whether the company behind the model can search the web for it.
    pub fn has_web_search(&self) -> bool {
        self.provider.has_web_search()
    }

    /// Searches the web with the search of the model's company. Returns what it cost as well, in US
    /// dollars.
    pub fn web_search(&self, query: &str) -> Result<(web_search::WebAnswer, f64), LlmError> {
        self.check_allowed()?;
        if !self.has_web_search() {
            let why = format!("{} cannot search the web", self.spec.canonical_id());
            return Err(LlmError::Setup(why));
        }
        let span = crate::reports::Span::request(self, "chat");
        let found = self
            .provider
            .web_search(&self.spec.model, query, &self.default_headers);
        let per_search = match self.spec.original().provider {
            ProviderKind::Gemini => 0.014,
            _ => 0.01,
        };
        let found = found.map(|answer| {
            let searches = per_search * f64::from(answer.searches);
            let cost = self.estimate_cost_usd(&answer.usage) + searches;
            (answer, cost)
        });
        if let Some(span) = span {
            span.answered(found.as_ref().map(|(answer, cost)| (&answer.usage, *cost)));
        }
        found
    }

    /// Executes a completion request, returning `(CompletionResponse, activated_xml_fallback)`.
    pub fn complete(
        &self,
        req: &CompletionRequest,
        on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<(CompletionResponse, bool), LlmError> {
        self.check_allowed()?;
        let span = crate::reports::Span::request(self, "chat");
        let result = self.complete_unreported(req, on_event);
        if let Some(span) = span {
            let used = |usage| (usage, self.estimate_cost_usd(usage));
            span.answered(result.as_ref().map(|(resp, _)| used(&resp.usage)));
        }
        result
    }

    fn complete_unreported(
        &self,
        req: &CompletionRequest,
        mut on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<(CompletionResponse, bool), LlmError> {
        let merged_req;
        let effective_req = if !self.default_headers.is_empty() || req.thinking_level.is_some() {
            let mut r = req.clone();
            if let Some(level) = req.thinking_level {
                r.thinking_level = self.level_of_model(level);
                // Those tokens would count again if the model has no levels.
                r.thinking_budget_tokens = None;
                r.max_tokens = r.max_tokens.or(self.room_to_think(r.thinking_level));
            }
            for (k, v) in &self.default_headers {
                r.extra_headers
                    .entry(k.clone())
                    .or_insert_with(|| v.clone());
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
                )
            };
            // Also after an error, because the reply may have been stopped on purpose.
            if let Some(ref mut cb) = on_event {
                for flushed in xml_filter.finish() {
                    cb(flushed);
                }
            }
            r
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

        make_tool_call_ids_unique(&mut resp.message, &req.messages);
        Ok((resp, activated_fallback))
    }
}

/// Providers without native IDs number their calls from 1 in every response. Results are matched to
/// calls by ID, so rename any that already occur in the conversation.
fn make_tool_call_ids_unique(message: &mut Message, history: &[Message]) {
    let mut seen: BTreeSet<String> = history
        .iter()
        .flat_map(|m| m.tool_calls())
        .map(|tc| tc.id.clone())
        .collect();
    for part in &mut message.parts {
        if let ContentPart::ToolCall(tc) = part {
            let base = if tc.id.is_empty() { "call" } else { &tc.id }.to_string();
            let mut n = seen.len();
            while tc.id.is_empty() || seen.contains(&tc.id) {
                n += 1;
                tc.id = format!("{base}_{n}");
            }
            seen.insert(tc.id.clone());
        }
    }
}

/// The endpoint a client for `provider` talks to: `explicit`, the provider's own environment
/// variable, or its default.
pub fn effective_base_url(provider: ProviderKind, explicit: Option<&str>) -> String {
    let base_url = explicit
        .map(ToString::to_string)
        .or_else(|| resolve_base_url_env(provider))
        .or_else(|| provider.default_base_url().map(ToString::to_string));
    if provider.is_cloud() {
        let address = base_url.or_else(|| clouds::address(provider));
        return address.map_or_else(String::new, |address| clouds::tidy(provider, address));
    }
    base_url.unwrap_or_default()
}

fn resolve_base_url_env(provider: ProviderKind) -> Option<String> {
    match provider {
        ProviderKind::Ollama => get_env_var("OLLAMA_HOST"),
        ProviderKind::OpenAi | ProviderKind::OpenAiResponses => get_env_var("OPENAI_BASE_URL"),
        ProviderKind::Anthropic => get_env_var("ANTHROPIC_BASE_URL").map(|url| {
            // Anthropic's own tools want the address without the version.
            match url.trim_end_matches('/') {
                "https://api.anthropic.com" => "https://api.anthropic.com/v1".into(),
                _ => url,
            }
        }),
        ProviderKind::Gemini => get_env_var("GEMINI_BASE_URL"),
        ProviderKind::Xai => get_env_var("XAI_BASE_URL"),
        ProviderKind::Nvidia => get_env_var("NVIDIA_BASE_URL"),
        ProviderKind::Meta => {
            get_env_var("META_BASE_URL").or_else(|| get_env_var("LLAMA_BASE_URL"))
        }
        ProviderKind::DeepSeek => get_env_var("DEEPSEEK_BASE_URL"),
        ProviderKind::OpenRouter => get_env_var("OPENROUTER_BASE_URL"),
        ProviderKind::Bedrock => get_env_var("BEDROCK_BASE_URL"),
        ProviderKind::Vertex => get_env_var("VERTEX_BASE_URL"),
        _ => None,
    }
}

pub fn has_provider_credentials(provider: ProviderKind) -> bool {
    match provider {
        ProviderKind::Ollama => get_env_var("OLLAMA_HOST").is_some(),
        ProviderKind::Command | ProviderKind::Mock => false,
        _ => key_source(provider, &effective_base_url(provider, None)).is_some(),
    }
}

/// The providers whose models to ask for: the one that the user named, with or without a model, or
/// all that have a key.
pub fn live_providers(named: Option<&str>) -> Vec<ProviderKind> {
    if let Some(raw) = named {
        let of_model = || ModelSpec::parse(raw).provider;
        return vec![ProviderKind::from_prefix(raw).unwrap_or_else(of_model)];
    }
    let all = ProviderKind::all().iter().copied();
    all.filter(|p| has_provider_credentials(*p)).collect()
}

/// Says where the key for this endpoint comes from, without revealing it or opening the system's
/// credential store.
pub fn key_source(provider: ProviderKind, base_url: &str) -> Option<String> {
    if provider.is_cloud() && base_url.is_empty() {
        // A key is of no use without knowing where to send it.
        return None;
    }
    for var in provider.env_api_key_vars() {
        if std::env::var(var).is_ok_and(|v| !v.trim().is_empty()) {
            return Some(format!("{var} in the environment"));
        }
        if own_env_var(var).is_some() {
            return Some(format!("{var} in a .env file"));
        }
    }
    let saved = crate::credentials::find(provider, base_url).map(|k| k.location);
    let saved = saved.or_else(|| clouds::sign_in(provider, base_url));
    saved.or_else(|| {
        let mut vars = provider.env_api_key_vars().iter();
        let var = vars.find(|var| get_env_var(var).is_some())?;
        Some(format!("{var} in this project's .env file"))
    })
}

/// True when requests to this model would fail for want of an API key.
pub fn is_key_missing(spec: &str, opts: &ClientOptions) -> bool {
    let provider = ModelSpec::parse(spec).provider;
    // Compatible servers often run locally without a key.
    provider != ProviderKind::OpenAiCompatible
        && crate::credentials::account(provider).is_some()
        && opts.api_key.is_none()
        && key_source(
            provider,
            &effective_base_url(provider, opts.base_url.as_deref()),
        )
        .is_none()
}

/// The error for a request that has no API key to send.
pub(crate) fn auth_missing(provider: ProviderKind) -> LlmError {
    if provider.is_cloud() {
        return match effective_base_url(provider, None).is_empty() {
            true => clouds::address_missing(provider),
            false => LlmError::AuthMissing(format!(
                "there is no key or sign-in for {provider}. {}",
                clouds::how_to_sign_in(provider)
            )),
        };
    }
    let account = crate::credentials::account(provider).unwrap_or(provider.as_str());
    let problem = saved_key_problem()
        .lock()
        .unwrap()
        .as_ref()
        .map(|p| format!(" ({p})"))
        .unwrap_or_default();
    LlmError::AuthMissing(format!(
        "no API key for {provider}{problem}. Run `kestrel auth login {account}`, or set {}",
        provider.env_api_key_vars().join(" or ")
    ))
}

/// What the user can do about a request that failed. The error itself comes after it.
pub(crate) fn advice(err: &LlmError, client: &LlmClient) -> String {
    let provider = client.spec.provider;
    let base_url = effective_base_url(provider, client.base_url_override.as_deref());
    let others = "or use another model: `/model` in the app, or `--model`";
    if err.is_key_refused() && provider.is_cloud() && client.api_key_override.is_none() {
        let from = key_source(provider, &base_url).unwrap_or_else(|| "your key".into());
        let next = match clouds::is_sign_in(&from) {
            // It may also be a model or a region that the account may not use.
            true => "Check that your account may use this model, or sign in again with",
            false => "Replace it, or remove it and sign in with",
        };
        let command = clouds::program(provider).1;
        return format!("{provider} did not accept {from}. {next} `{command}`. It said");
    }
    if err.is_key_refused() {
        let from = match (&client.api_key_override, key_source(provider, &base_url)) {
            (Some(_), _) => " that was given for this model".to_string(),
            (None, Some(source)) => format!(" from {source}"),
            (None, None) => String::new(),
        };
        let account = crate::credentials::account(provider).unwrap_or(provider.as_str());
        return format!(
            "{provider} did not accept the API key{from}. Save another one with `kestrel auth login \
             {account}`{}. It said",
            if from.contains("environment") || from.contains(".env") {
                ", and remove that one, which is used first"
            } else {
                ""
            }
        );
    }
    if err.is_out_of_credit() {
        return format!(
            "Your account at {provider} has no credit left. Add some there, {others}. It said"
        );
    }
    if err.is_unknown_model() {
        return format!(
            "{provider} does not offer `{}`. See its models with `kestrel models --live {provider}`, \
             {others}. It said",
            client.spec.model
        );
    }
    match err {
        LlmError::Transport(_) if !crate::turn::stopped() && provider == ProviderKind::Ollama => {
            format!("No answer from Ollama at {base_url}. Start it with `ollama serve`. The reason")
        }
        LlmError::Transport(_) if !crate::turn::stopped() && provider != ProviderKind::Command => {
            format!("No complete answer from {provider} at {base_url}. Check your connection. The reason")
        }
        _ => format!("The request to {provider} failed"),
    }
}

/// Why the last attempt to read a saved key failed, for use in [`auth_missing`].
fn saved_key_problem() -> &'static std::sync::Mutex<Option<String>> {
    static PROBLEM: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    &PROBLEM
}

/// What happened when a key was tried out.
#[derive(Debug)]
#[non_exhaustive]
pub enum KeyCheck {
    /// The provider accepted it and offers these models.
    Accepted(Vec<RemoteModelInfo>),
    Rejected(String),
    /// The endpoint answers the same way to any key, so nothing was learned.
    NotChecked,
    Failed(String),
}

/// Asks the provider whether a key works, by listing its models, which costs nothing.
pub fn check_api_key(
    provider: ProviderKind,
    base_url: &str,
    key: &str,
    transport: Option<Arc<dyn HttpTransport>>,
) -> KeyCheck {
    let list = |key: &str| {
        list_provider_models(
            provider,
            &ClientOptions {
                base_url: Some(base_url.to_string()),
                api_key: Some(key.to_string()),
                transport: transport.clone(),
                ..Default::default()
            },
        )
    };
    // Some providers quote the key in the error.
    let explain = |text: &str| -> String {
        let text = text.replace(key, "***");
        let message = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| {
                let e = v.get("error").unwrap_or(&v);
                e.get("message")
                    .or(Some(e))?
                    .as_str()
                    .map(ToString::to_string)
            })
            .unwrap_or(text);
        message
            .chars()
            .filter(|c| !c.is_control())
            .take(300)
            .collect()
    };
    // OpenRouter lists its models for anyone, so ask it about the key itself first.
    let checked = if provider == ProviderKind::OpenRouter {
        describe_openrouter_key(base_url, key, transport.as_ref()).and_then(|()| list(key))
    } else {
        list(key)
    };
    match checked {
        Ok(models) if provider == ProviderKind::OpenRouter => KeyCheck::Accepted(models),
        Ok(models) => match list("kestrel-key-check") {
            Ok(_) => KeyCheck::NotChecked,
            Err(_) => KeyCheck::Accepted(models),
        },
        Err(LlmError::HttpStatus { status, body })
            if status == 401
                || ((status == 400 || (status == 403 && provider.is_cloud()))
                    && ["api key", "api_key"]
                        .iter()
                        .any(|t| body.to_ascii_lowercase().contains(t))) =>
        {
            KeyCheck::Rejected(explain(&body))
        }
        Err(LlmError::HttpStatus { status, body }) => {
            KeyCheck::Failed(format!("HTTP {status}: {}", explain(&body)))
        }
        Err(e) => KeyCheck::Failed(explain(&e.to_string())),
    }
}

fn describe_openrouter_key(
    base_url: &str,
    key: &str,
    transport: Option<&Arc<dyn HttpTransport>>,
) -> Result<(), LlmError> {
    let url = format!("{}/key", base_url.trim_end_matches('/'));
    let auth = format!("Bearer {key}");
    let headers = [("Authorization", auth.as_str())];
    let resp = match transport {
        Some(t) => t.send("GET", &url, &headers, None, 30)?,
        None => DefaultHttpTransport.send("GET", &url, &headers, None, 30)?,
    };
    if resp.status >= 400 {
        let body = String::from_utf8_lossy(&resp.body);
        return Err(classify_http_error(resp.status, &resp.headers, &body));
    }
    Ok(())
}

/// Queries a provider's live `/models` (or `/api/tags`) endpoint so callers
/// never rely on hardcoded model lists.
pub fn list_provider_models(
    provider: ProviderKind,
    opts: &ClientOptions,
) -> Result<Vec<RemoteModelInfo>, LlmError> {
    match provider {
        ProviderKind::Mock => {
            return Ok(vec![
                RemoteModelInfo {
                    id: "demo".into(),
                    spec: "mock://demo".into(),
                    provider,
                    display_name: Some("Offline Demo".into()),
                    context_window: Some(128_000),
                    coding_suitable: true,
                },
                RemoteModelInfo {
                    id: "eval-solver".into(),
                    spec: "mock://eval-solver".into(),
                    provider,
                    display_name: Some("Offline Eval Solver".into()),
                    context_window: Some(128_000),
                    coding_suitable: true,
                },
            ]);
        }
        ProviderKind::Command => return Ok(Vec::new()),
        _ => {}
    }

    let transport: Arc<dyn HttpTransport> = opts
        .transport
        .clone()
        .unwrap_or_else(|| Arc::new(DefaultHttpTransport));
    if provider.is_cloud() {
        let place = effective_base_url(provider, opts.base_url.as_deref());
        let key = opts.api_key.clone();
        let key = key.or_else(|| resolve_api_key(provider, &place));
        return clouds::list_models(provider, opts.base_url.as_deref(), key, transport);
    }
    let base_url = effective_base_url(provider, opts.base_url.as_deref())
        .trim_end_matches('/')
        .to_string();
    if base_url.is_empty() {
        return Err(LlmError::AuthMissing(format!(
            "missing base_url for provider {provider}"
        )));
    }
    let api_key = opts
        .api_key
        .clone()
        .or_else(|| resolve_api_key(provider, &base_url));

    let mut headers: Vec<(String, String)> = Vec::new();
    let url = match provider {
        ProviderKind::Gemini => {
            let key = api_key.ok_or_else(|| auth_missing(provider))?;
            headers.push(("x-goog-api-key".into(), key));
            format!("{base_url}/models")
        }
        ProviderKind::Anthropic => {
            let key = api_key.ok_or_else(|| auth_missing(provider))?;
            headers.push(("x-api-key".into(), key));
            headers.push(("anthropic-version".into(), "2023-06-01".into()));
            format!("{base_url}/models")
        }
        ProviderKind::Ollama => format!("{base_url}/api/tags"),
        _ => {
            if let Some(key) = api_key {
                headers.push(("Authorization".into(), format!("Bearer {key}")));
            } else if !provider.env_api_key_vars().is_empty()
                && !matches!(
                    provider,
                    ProviderKind::OpenAiCompatible | ProviderKind::OpenRouter
                )
            {
                return Err(auth_missing(provider));
            }
            format!("{base_url}/models")
        }
    };
    for (k, v) in &opts.extra_headers {
        headers.push((k.clone(), v.clone()));
    }
    let header_refs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let resp = transport.send("GET", &url, &header_refs, None, 30)?;
    if resp.status >= 400 {
        let body_str = String::from_utf8_lossy(&resp.body);
        return Err(classify_http_error(resp.status, &resp.headers, &body_str));
    }

    let v: serde_json::Value = serde_json::from_slice(&resp.body)
        .map_err(|e| LlmError::Parse(format!("invalid /models JSON from {provider}: {e}")))?;

    let mut out = Vec::new();
    match provider {
        ProviderKind::Gemini => {
            if let Some(arr) = v.get("models").and_then(|m| m.as_array()) {
                for item in arr {
                    if let Some(methods) = item
                        .get("supportedGenerationMethods")
                        .and_then(|m| m.as_array())
                    {
                        let supports_gen = methods
                            .iter()
                            .any(|m| m.as_str() == Some("generateContent"));
                        if !supports_gen {
                            continue;
                        }
                    }
                    let raw_name = item.get("name").and_then(|s| s.as_str()).unwrap_or("");
                    let id = raw_name.strip_prefix("models/").unwrap_or(raw_name);
                    if id.is_empty() {
                        continue;
                    }
                    let display_name = item
                        .get("displayName")
                        .and_then(|s| s.as_str())
                        .map(ToString::to_string);
                    let coding_suitable = is_coding_suitable_model(id, display_name.as_deref());
                    out.push(RemoteModelInfo {
                        id: id.to_string(),
                        spec: format!("gemini/{id}"),
                        provider,
                        display_name,
                        context_window: item
                            .get("inputTokenLimit")
                            .and_then(|n| n.as_u64())
                            .map(|n| n as usize),
                        coding_suitable,
                    });
                }
            }
        }
        ProviderKind::Ollama => {
            if let Some(arr) = v.get("models").and_then(|m| m.as_array()) {
                for item in arr {
                    let id = item
                        .get("name")
                        .or_else(|| item.get("model"))
                        .and_then(|s| s.as_str())
                        .unwrap_or("");
                    if id.is_empty() {
                        continue;
                    }
                    let coding_suitable = is_coding_suitable_model(id, None);
                    out.push(RemoteModelInfo {
                        id: id.to_string(),
                        spec: format!("ollama/{id}"),
                        provider,
                        display_name: None,
                        context_window: None,
                        coding_suitable,
                    });
                }
            }
        }
        _ => {
            let arr_opt = v
                .get("data")
                .and_then(|d| d.as_array())
                .or_else(|| v.as_array());
            if let Some(arr) = arr_opt {
                for item in arr {
                    let id = item.get("id").and_then(|s| s.as_str()).unwrap_or("");
                    if id.is_empty() {
                        continue;
                    }
                    let spec = if id.starts_with(&format!("{provider}/"))
                        && matches!(provider, ProviderKind::Nvidia | ProviderKind::OpenRouter)
                    {
                        id.to_string()
                    } else {
                        format!("{}/{id}", provider.as_str())
                    };
                    let context_window = item
                        .get("context_length")
                        .or_else(|| item.get("context_window"))
                        .or_else(|| item.get("max_model_len"))
                        .or_else(|| item.get("max_input_tokens"))
                        .and_then(|n| n.as_u64())
                        .map(|n| n as usize);
                    let display_name = item
                        .get("display_name")
                        .or_else(|| item.get("name"))
                        .and_then(|s| s.as_str())
                        .map(ToString::to_string);
                    let mut coding_suitable = is_coding_suitable_model(id, display_name.as_deref());
                    if provider == ProviderKind::OpenRouter {
                        // `:batch` variants answer within a day, not at once.
                        coding_suitable &= !id.ends_with(":batch")
                            && openrouter::model_facts(item).is_some_and(|f| f.tools);
                    }
                    out.push(RemoteModelInfo {
                        id: id.to_string(),
                        spec,
                        provider,
                        display_name,
                        context_window,
                        coding_suitable,
                    });
                }
            }
        }
    }
    Ok(out)
}

type Variables = BTreeMap<String, String>;

/// What was read from `.env` files. An editor can have several projects open in one Kestrel, so
/// each has its own.
struct EnvFiles {
    /// From the user's own settings folder.
    user: Variables,
    trusted: BTreeMap<PathBuf, Variables>,
    /// Credentials of projects that the user has not trusted. Used last, so that a project cannot
    /// replace the user's own key and get to see what is sent with it.
    untrusted: BTreeMap<PathBuf, Variables>,
    latest: PathBuf,
}

static ENV_FILES: std::sync::Mutex<EnvFiles> = std::sync::Mutex::new(EnvFiles {
    user: BTreeMap::new(),
    trusted: BTreeMap::new(),
    untrusted: BTreeMap::new(),
    latest: PathBuf::new(),
});

impl EnvFiles {
    fn project(&self) -> PathBuf {
        crate::turn::project().unwrap_or_else(|| self.latest.clone())
    }

    /// A variable of the project that this thread works for.
    fn of_project(&self, from: &BTreeMap<PathBuf, Variables>, key: &str) -> Option<String> {
        from.get(&self.project())?.get(key).cloned()
    }
}

/// Starts to read the `.env` files of a project anew.
pub(crate) fn begin_project(root: &std::path::Path) {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut files = ENV_FILES.lock().unwrap();
    files.trusted.remove(&root);
    files.untrusted.remove(&root);
    files.latest = root;
}

/// Parses `.env` file contents without mutating process-wide environment variables.
pub fn parse_dotenv(contents: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for raw_line in contents.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("export ") {
            line = rest.trim_start();
        }
        let Some((k_raw, v_raw)) = line.split_once('=') else {
            continue;
        };
        let key = k_raw.trim();
        if key.is_empty() {
            continue;
        }
        let v_trimmed = v_raw.trim();
        let val = if let Some(inner) = v_trimmed
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
        {
            inner.replace("\\\"", "\"").replace("\\n", "\n")
        } else if let Some(inner) = v_trimmed
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
        {
            inner.to_string()
        } else {
            let mut end = v_trimmed.len();
            let bytes = v_trimmed.as_bytes();
            for idx in 1..bytes.len() {
                if bytes[idx] == b'#' && bytes[idx - 1].is_ascii_whitespace() {
                    end = idx;
                    break;
                }
            }
            v_trimmed[..end].trim().to_string()
        };
        if !val.is_empty() {
            map.insert(key.to_string(), val);
        }
    }
    map
}

/// Loads variables from a `.env` file into the harness in-memory credential store.
pub fn load_dotenv_path(path: &std::path::Path) {
    load_dotenv_filtered(path, |_| true);
}

/// Loads only the `.env` entries whose key passes `accept`, returning the rejected keys.
pub fn load_dotenv_filtered(path: &std::path::Path, accept: impl Fn(&str) -> bool) -> Vec<String> {
    let mut rejected = Vec::new();
    if !path.is_file() {
        return rejected;
    }
    if let Ok(raw) = std::fs::read_to_string(path) {
        let mut files = ENV_FILES.lock().unwrap();
        for (k, v) in parse_dotenv(&raw) {
            if crate::sandbox::is_secret_env_var(&k) {
                crate::secrets::register(&v);
            }
            if accept(&k) {
                files.user.insert(k, v);
            } else {
                rejected.push(k);
            }
        }
    }
    rejected
}

/// Loads the `.env` of a project that the user has trusted.
pub(crate) fn load_trusted_dotenv(path: &std::path::Path) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return;
    };
    let mut files = ENV_FILES.lock().unwrap();
    let project = files.project();
    let project = files.trusted.entry(project).or_default();
    for (k, v) in parse_dotenv(&raw) {
        if crate::sandbox::is_secret_env_var(&k) {
            crate::secrets::register(&v);
        }
        project.insert(k, v);
    }
}

/// Loads the credentials in the `.env` of a project that is not trusted, to be used where the user
/// has none. Returns the names of the other entries, and those of the credentials.
pub(crate) fn load_untrusted_dotenv(path: &std::path::Path) -> (Vec<String>, Vec<String>) {
    let (mut rejected, mut credentials) = (Vec::new(), Vec::new());
    let Ok(raw) = std::fs::read_to_string(path) else {
        return (rejected, credentials);
    };
    let mut files = ENV_FILES.lock().unwrap();
    let project = files.project();
    let project = files.untrusted.entry(project).or_default();
    for (k, v) in parse_dotenv(&raw) {
        if crate::sandbox::is_secret_env_var(&k) {
            crate::secrets::register(&v);
        }
        let secret = crate::sandbox::names_a_credential(&k);
        // Kestrel's own variables go before every saved key.
        if !secret || k.starts_with("KESTREL_API") || k.starts_with("HARNESS_API") {
            rejected.push(k);
        } else {
            project.insert(k.clone(), v);
            credentials.push(k);
        }
    }
    (rejected, credentials)
}

/// Reads a variable from OS env first, falling back to loaded `.env` entries.
pub fn get_env_var(key: &str) -> Option<String> {
    own_env_var(key).or_else(|| {
        let files = ENV_FILES.lock().unwrap();
        files.of_project(&files.untrusted, key)
    })
}

/// Like [`get_env_var`], without what comes from a project that is not trusted.
pub(crate) fn own_env_var(key: &str) -> Option<String> {
    if let Ok(v) = std::env::var(key) {
        let t = v.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    let files = ENV_FILES.lock().unwrap();
    files
        .of_project(&files.trusted, key)
        .or_else(|| files.user.get(key).cloned())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Finds the provider's own key: its environment variables first, then the key saved for this
/// endpoint. `KESTREL_API_KEY` belongs to the main model only; see
/// [`HarnessConfig::resolve_main_model`](crate::config::HarnessConfig::resolve_main_model).
pub(crate) fn resolve_api_key(provider: ProviderKind, base_url: &str) -> Option<String> {
    if let Some(v) = provider
        .env_api_key_vars()
        .iter()
        .find_map(|var| own_env_var(var))
    {
        return Some(v);
    }
    let (key, problem) = match crate::credentials::load(provider, base_url) {
        Ok(key) => (key, None),
        Err(e) => (None, Some(format!("{e:#}"))),
    };
    *saved_key_problem().lock().unwrap() = problem;
    if key.is_none() && clouds::sign_in(provider, base_url).is_some() {
        // The user's own sign-in goes before a key that came with the project.
        return None;
    }
    key.or_else(|| {
        let mut vars = provider.env_api_key_vars().iter();
        vars.find_map(|var| get_env_var(var))
    })
}
