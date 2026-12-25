use crate::llm::capabilities::ModelCapabilities;
use crate::llm::level_cap::LevelCap;
use crate::llm::normalize::PreparedRequest;
use crate::llm::thinking::ThinkingLevel;
use crate::llm::transport::{
    provider_error, stream_reply, HttpTransport, LlmError, ReplyEnd, SseReader,
};
use crate::llm::types::{
    CompletionRequest, CompletionResponse, ContentPart, Message, Role, StopReason, StreamEvent,
    TokenUsage, ToolCall, ToolChoice,
};
use crate::llm::web_search::{self, WebAnswer};
use crate::llm::LlmProvider;
use serde_json::{json, Value};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

/// Google Gemini API adapter (`generateContent` / `streamGenerateContent?alt=sse`).
/// Handles schema sanitization, thought parts + `thoughtSignature` round-tripping,
/// and grouped `functionResponse` user turns.
#[non_exhaustive]
pub struct GeminiProvider {
    pub base_url: String,
    pub api_key: Option<String>,
    pub transport: Arc<dyn HttpTransport>,
    /// 0 = thinkingBudget, 1 = thinkingLevel (Gemini 3+), 2 = omit thinkingConfig
    pub thinking_mode: AtomicU8,
    levels: LevelCap,
}

impl GeminiProvider {
    pub fn new(
        base_url: String,
        api_key: Option<String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            transport,
            thinking_mode: AtomicU8::new(0),
            levels: LevelCap::default(),
        }
    }

    fn sanitize_schema(val: &Value) -> Value {
        match val {
            Value::Object(map) => {
                let mut out = serde_json::Map::new();
                for (k, v) in map {
                    if k == "$schema" || k == "additionalProperties" {
                        continue;
                    }
                    out.insert(k.clone(), Self::sanitize_schema(v));
                }
                Value::Object(out)
            }
            Value::Array(arr) => Value::Array(arr.iter().map(Self::sanitize_schema).collect()),
            other => other.clone(),
        }
    }

    fn build_payload(
        &self,
        prep: &PreparedRequest,
        caps: &ModelCapabilities,
        thinking_mode: u8,
    ) -> Value {
        let req = &prep.request;
        let mut contents: Vec<Value> = Vec::new();

        for msg in &req.messages {
            match msg.role {
                Role::System => {}
                Role::User => {
                    let mut parts = Vec::new();
                    for p in &msg.parts {
                        match p {
                            ContentPart::Text { text } => parts.push(json!({"text": text})),
                            ContentPart::Image {
                                media_type,
                                data_base64,
                            } => parts.push(json!({
                                "inlineData": {
                                    "mimeType": media_type,
                                    "data": data_base64,
                                }
                            })),
                            _ => {}
                        }
                    }
                    push_or_coalesce_gemini(&mut contents, "user", parts);
                }
                Role::Assistant => {
                    let mut parts = Vec::new();
                    for p in &msg.parts {
                        match p {
                            ContentPart::Thinking { text, signature } => {
                                let mut obj = serde_json::Map::new();
                                obj.insert("thought".into(), json!(true));
                                obj.insert("text".into(), json!(text));
                                if let Some(sig) = signature {
                                    obj.insert("thoughtSignature".into(), json!(sig));
                                }
                                parts.push(Value::Object(obj));
                            }
                            ContentPart::Text { text } => {
                                if !text.is_empty() {
                                    parts.push(json!({"text": text}));
                                }
                            }
                            ContentPart::ToolCall(tc) => {
                                let mut obj = serde_json::Map::new();
                                obj.insert(
                                    "functionCall".into(),
                                    json!({
                                        "name": tc.name,
                                        "args": tc.arguments,
                                    }),
                                );
                                if let Some(sig) = &tc.thought_signature {
                                    obj.insert("thoughtSignature".into(), json!(sig));
                                }
                                parts.push(Value::Object(obj));
                            }
                            _ => {}
                        }
                    }
                    if !parts.is_empty() {
                        push_or_coalesce_gemini(&mut contents, "model", parts);
                    }
                }
                Role::Tool => {
                    let mut parts = Vec::new();
                    for p in &msg.parts {
                        if let ContentPart::ToolResult(res) = p {
                            let response_payload = if res.is_error {
                                json!({"error": res.content})
                            } else {
                                json!({"result": res.content})
                            };
                            parts.push(json!({
                                "functionResponse": {
                                    "name": res.name,
                                    "response": response_payload,
                                }
                            }));
                        }
                    }
                    if !parts.is_empty() {
                        push_or_coalesce_gemini(&mut contents, "user", parts);
                    }
                }
            }
        }

        let mut body = serde_json::Map::new();
        body.insert("contents".into(), Value::Array(contents));

        if let Some(sys) = &prep.system_prompt {
            body.insert(
                "systemInstruction".into(),
                json!({"parts": [{"text": sys}]}),
            );
        }

        let mut gen_cfg = serde_json::Map::new();
        if let Some(temp) = req.temperature {
            gen_cfg.insert("temperature".into(), json!(temp));
        }
        if let Some(max_tok) = req.max_tokens {
            gen_cfg.insert("maxOutputTokens".into(), json!(max_tok));
        }
        if !req.stop_sequences.is_empty() {
            gen_cfg.insert("stopSequences".into(), json!(req.stop_sequences));
        }
        if caps.supports_thinking {
            let budget = req.thinking_level.map(ThinkingLevel::budget_tokens);
            let budget = budget.or(req.thinking_budget_tokens);
            let how = match thinking_mode {
                0 => budget.map(|budget| ("thinkingBudget", json!(budget))),
                1 => self.levels.for_request(req).map(|level| {
                    let level = level.as_str().to_ascii_uppercase();
                    ("thinkingLevel", json!(level))
                }),
                _ => None,
            };
            if let Some((name, value)) = how {
                let config = json!({ "includeThoughts": true, name: value });
                gen_cfg.insert("thinkingConfig".into(), config);
            }
        }
        if !gen_cfg.is_empty() {
            body.insert("generationConfig".into(), Value::Object(gen_cfg));
        }

        if !req.tools.is_empty() {
            let decls: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": Self::sanitize_schema(&t.parameters),
                    })
                })
                .collect();
            body.insert("tools".into(), json!([{"functionDeclarations": decls}]));
            let mode = match &req.tool_choice {
                ToolChoice::None => "NONE",
                ToolChoice::Required => "ANY",
                ToolChoice::Specific(_) => "ANY",
                _ => "AUTO",
            };
            let mut calling = json!({ "mode": mode });
            if let ToolChoice::Specific(name) = &req.tool_choice {
                calling["allowedFunctionNames"] = json!([name]);
            }
            body.insert(
                "toolConfig".into(),
                json!({ "functionCallingConfig": calling }),
            );
        }

        Value::Object(body)
    }
}

fn push_or_coalesce_gemini(contents: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if let Some(last) = contents.last_mut() {
        if last.get("role").and_then(|r| r.as_str()) == Some(role) {
            if let Some(arr) = last.get_mut("parts").and_then(|p| p.as_array_mut()) {
                arr.extend(parts);
                return;
            }
        }
    }
    contents.push(json!({
        "role": role,
        "parts": parts,
    }));
}

fn parse_gemini_usage(u_opt: Option<&Value>) -> TokenUsage {
    let Some(u) = u_opt else {
        return TokenUsage::default();
    };
    let thoughts = u
        .get("thoughtsTokenCount")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    TokenUsage {
        cache_write_tokens: 0,
        input_tokens: u
            .get("promptTokenCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        output_tokens: u
            .get("candidatesTokenCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            + thoughts, // billed as output
        reasoning_tokens: thoughts,
        cached_tokens: u
            .get("cachedContentTokenCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        cost_usd: None,
    }
}

impl LlmProvider for GeminiProvider {
    fn complete(
        &self,
        prep: &PreparedRequest,
        caps: &ModelCapabilities,
        mut on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let req = &prep.request;
        for _attempt in 0..4 {
            let mode = self.mode_for(req);
            match self.execute_once(prep, caps, mode, &mut on_event) {
                Ok(resp) => return Ok(resp),
                Err(LlmError::HttpStatus { status: 400, body })
                    if (req.thinking_level.is_some() || req.thinking_budget_tokens.is_some())
                        && mode < 2 =>
                {
                    let lower = body.to_ascii_lowercase();
                    let level = self.levels.for_request(req).filter(|_| mode == 1);
                    if let Some(level) = level
                        .filter(|level| *level > ThinkingLevel::High && lower.contains("thinking"))
                    {
                        self.levels.refuse(level);
                        continue;
                    }
                    if lower.contains("thinking") {
                        let next = if mode == 0
                            && (lower.contains("not supported for this model")
                                && !lower.contains("thinkinglevel")
                                && !lower.contains("thinking_level"))
                            || lower.contains("thinking is not")
                        {
                            2
                        } else {
                            mode + 1
                        };
                        self.thinking_mode.store(next, Ordering::Relaxed);
                        continue;
                    }
                    return Err(LlmError::HttpStatus { status: 400, body });
                }
                Err(e) => return Err(e),
            }
        }
        self.execute_once(prep, caps, self.mode_for(req), &mut on_event)
    }

    fn thinking_level(&self, level: ThinkingLevel) -> Option<ThinkingLevel> {
        let mode = self.thinking_mode.load(Ordering::Relaxed);
        self.levels.apply(level).filter(|_| mode < 2)
    }

    fn has_web_search(&self) -> bool {
        // The second one is Google Cloud.
        web_search::is_at(&self.base_url, "generativelanguage.googleapis.com")
            || self.base_url.contains("aiplatform.")
    }

    fn web_search(
        &self,
        model: &str,
        query: &str,
        extra_headers: &BTreeMap<String, String>,
    ) -> Result<WebAnswer, LlmError> {
        let Some(key) = &self.api_key else {
            return Err(crate::llm::auth_missing(
                crate::llm::capabilities::ProviderKind::Gemini,
            ));
        };
        let mut body = json!({
            "contents": [{ "role": "user", "parts": [{ "text": web_search::question(query) }] }],
            "tools": [{ "googleSearch": {} }],
            "generationConfig": { "maxOutputTokens": web_search::MAX_TOKENS },
        });
        // The more it thinks, the more it searches. Older models do not know this setting.
        if !model.starts_with("gemini-2") {
            body["generationConfig"]["thinkingConfig"] = json!({ "thinkingLevel": "LOW" });
        }
        let reply = web_search::post(
            &*self.transport,
            &format!("{}/models/{model}:generateContent", self.base_url),
            &[("x-goog-api-key", key)],
            extra_headers,
            &body,
        )?;
        let mut answer = web_search::read_gemini(&reply);
        answer.usage = parse_gemini_usage(reply.get("usageMetadata"));
        Ok(answer)
    }
}

impl GeminiProvider {
    /// How to tell this model how much to think. Up to Gemini 2.5 that is a number of tokens.
    fn mode_for(&self, req: &CompletionRequest) -> u8 {
        let known = self.thinking_mode.load(Ordering::Relaxed);
        let has_levels = req.thinking_level.is_some() && !req.model.contains("gemini-2");
        known.max(has_levels.into())
    }

    fn execute_once(
        &self,
        prep: &PreparedRequest,
        caps: &ModelCapabilities,
        thinking_mode: u8,
        on_event: &mut Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let Some(key) = &self.api_key else {
            return Err(crate::llm::auth_missing(
                crate::llm::capabilities::ProviderKind::Gemini,
            ));
        };

        let endpoint = if prep.request.stream {
            format!(
                "{}/models/{}:streamGenerateContent?alt=sse",
                self.base_url, prep.request.model
            )
        } else {
            format!(
                "{}/models/{}:generateContent",
                self.base_url, prep.request.model
            )
        };

        let payload = self.build_payload(prep, caps, thinking_mode);
        let body_bytes =
            serde_json::to_vec(&payload).map_err(|e| LlmError::Parse(e.to_string()))?;

        let mut header_pairs = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("x-goog-api-key".to_string(), key.clone()),
        ];
        for (k, v) in &prep.request.extra_headers {
            header_pairs.push((k.clone(), v.clone()));
        }
        let header_refs: Vec<(&str, &str)> = header_pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();

        let mut parts: Vec<ContentPart> = Vec::new();
        let mut usage = TokenUsage::default();
        let mut finish_reason: Option<String> = None;
        let end = Cell::new(ReplyEnd::NotSeen);
        let mut call_counter = 0usize;
        let mut cb = on_event.as_deref_mut();

        let mut process_chunk_json = |v: &Value| -> Result<(), LlmError> {
            if let Some(err) = provider_error(v) {
                return Err(err);
            }
            if let Some(reason) = v
                .pointer("/promptFeedback/blockReason")
                .and_then(|r| r.as_str())
            {
                return Err(LlmError::HttpStatus {
                    status: 400,
                    body: format!("Gemini blocked the prompt: {reason}"),
                });
            }
            if v.get("usageMetadata").is_some() {
                usage = parse_gemini_usage(v.get("usageMetadata"));
            }
            if let Some(cand) = v.get("candidates").and_then(|c| c.get(0)) {
                if let Some(fr) = cand.get("finishReason").and_then(|s| s.as_str()) {
                    finish_reason = Some(fr.to_string());
                    end.set(ReplyEnd::Whole);
                }
                if let Some(cand_parts) = cand
                    .get("content")
                    .and_then(|c| c.get("parts"))
                    .and_then(|p| p.as_array())
                {
                    for p in cand_parts {
                        let is_thought =
                            p.get("thought").and_then(|t| t.as_bool()).unwrap_or(false);
                        let sig = p
                            .get("thoughtSignature")
                            .and_then(|s| s.as_str())
                            .map(ToString::to_string);

                        if let Some(fc) = p.get("functionCall") {
                            call_counter += 1;
                            let name = fc
                                .get("name")
                                .and_then(|s| s.as_str())
                                .unwrap_or("")
                                .to_string();
                            let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                            let id = format!("gemini_call_{call_counter}");
                            if !name.is_empty() {
                                if let Some(ref mut f) = cb {
                                    f(StreamEvent::ToolCallStart {
                                        index: call_counter - 1,
                                        id: id.clone(),
                                        name: name.clone(),
                                    });
                                }
                                parts.push(ContentPart::ToolCall(ToolCall {
                                    id,
                                    name,
                                    arguments: args,
                                    thought_signature: sig,
                                }));
                            }
                            continue;
                        }

                        if let Some(text) = p.get("text").and_then(|t| t.as_str()) {
                            if is_thought {
                                if let Some(ref mut f) = cb {
                                    f(StreamEvent::ThinkingDelta(text.to_string()));
                                }
                                if let Some(ContentPart::Thinking {
                                    text: existing,
                                    signature,
                                }) = parts.last_mut()
                                {
                                    existing.push_str(text);
                                    if sig.is_some() {
                                        *signature = sig;
                                    }
                                } else {
                                    parts.push(ContentPart::Thinking {
                                        text: text.to_string(),
                                        signature: sig,
                                    });
                                }
                            } else if !text.is_empty() {
                                if let Some(ref mut f) = cb {
                                    f(StreamEvent::TextDelta(text.to_string()));
                                }
                                if let Some(ContentPart::Text { text: existing }) = parts.last_mut()
                                {
                                    existing.push_str(text);
                                } else {
                                    parts.push(ContentPart::text(text));
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        };

        if !prep.request.stream {
            let resp =
                self.transport
                    .send("POST", &endpoint, &header_refs, Some(&body_bytes), 300)?;
            let v: Value = serde_json::from_slice(&resp.body)
                .map_err(|e| LlmError::Parse(format!("invalid Gemini JSON: {e}")))?;
            process_chunk_json(&v)?;
        } else {
            let mut sse = SseReader::default();
            stream_reply(
                &*self.transport,
                &endpoint,
                &header_refs,
                &body_bytes,
                &end,
                &mut |piece| {
                    let events = match piece {
                        Some(piece) => sse.feed(piece),
                        None => sse.finish(),
                    };
                    for (_, data) in events {
                        if let Ok(v) = serde_json::from_str::<Value>(data.trim()) {
                            process_chunk_json(&v)?;
                        }
                    }
                    Ok(())
                },
            )?;
        }

        // Without content, any other finish reason (SAFETY, MALFORMED_FUNCTION_CALL...) is a failure.
        if let (true, Some(reason)) = (parts.is_empty(), finish_reason.as_deref()) {
            if !matches!(reason, "STOP" | "MAX_TOKENS") {
                return Err(LlmError::HttpStatus {
                    status: if reason == "MALFORMED_FUNCTION_CALL" {
                        502
                    } else {
                        400
                    },
                    body: format!("Gemini returned no content: {reason}"),
                });
            }
        }

        let stop_reason = if parts.iter().any(|p| matches!(p, ContentPart::ToolCall(_))) {
            StopReason::ToolUse
        } else if finish_reason.as_deref() == Some("MAX_TOKENS") {
            StopReason::MaxTokens
        } else {
            StopReason::EndTurn
        };

        Ok(CompletionResponse {
            message: Message {
                role: Role::Assistant,
                parts,
            },
            stop_reason,
            usage,
            model: prep.request.model.clone(),
            raw_provider: "gemini".to_string(),
        })
    }
}
