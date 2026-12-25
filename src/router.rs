use crate::context::estimate_request_tokens;
use crate::llm::transport::LlmError;
use crate::llm::types::{
    strip_signed_reasoning, CompletionRequest, CompletionResponse, StreamEvent,
};
use crate::llm::LlmClient;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModelRole {
    Planner,
    Executor,
    Fast,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RouterConfig {
    pub planner_model: Option<String>,
    pub fast_model: Option<String>,
    #[serde(default)]
    pub fallback_models: Vec<String>,
}

/// Routes completion requests across optional Planner, Executor, and Fast model tiers
/// with automatic provider failover on transient/rate-limit/transport errors.
#[derive(Clone)]
#[non_exhaustive]
pub struct ModelRouter {
    pub executor: Arc<LlmClient>,
    pub planner: Option<Arc<LlmClient>>,
    pub fast: Option<Arc<LlmClient>>,
    pub fallbacks: Vec<Arc<LlmClient>>,
}

/// The answer, whether tools were written as XML, and the switch to another model, if there was one.
pub type RoutedCompletion = (CompletionResponse, bool, Option<Failover>);

/// A switch to another model because the first one failed.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Failover {
    pub from: String,
    pub to: String,
    /// Why the first one failed.
    pub reason: String,
}

impl ModelRouter {
    pub fn new(executor: Arc<LlmClient>) -> Self {
        Self {
            executor,
            planner: None,
            fast: None,
            fallbacks: Vec::new(),
        }
    }

    pub fn with_planner(mut self, planner: Option<Arc<LlmClient>>) -> Self {
        self.planner = planner;
        self
    }

    pub fn with_fast(mut self, fast: Option<Arc<LlmClient>>) -> Self {
        self.fast = fast;
        self
    }

    pub fn with_fallbacks(mut self, fallbacks: Vec<Arc<LlmClient>>) -> Self {
        self.fallbacks = fallbacks;
        self
    }

    pub fn fast_client(&self) -> &Arc<LlmClient> {
        self.fast.as_ref().unwrap_or(&self.executor)
    }

    pub fn client_for(&self, role: ModelRole) -> &Arc<LlmClient> {
        match role {
            ModelRole::Planner => self.planner.as_ref().unwrap_or(&self.executor),
            ModelRole::Executor => &self.executor,
            ModelRole::Fast => self.fast.as_ref().unwrap_or(&self.executor),
        }
    }

    /// Executes a completion for the given role, failing over across `fallbacks`
    /// if the primary `Executor` fails with a recoverable provider/transport error.
    pub fn complete_for_role(
        &self,
        role: ModelRole,
        req: &CompletionRequest,
        stream: bool,
        mut on_delta: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<RoutedCompletion, LlmError> {
        let primary = self.client_for(role);
        let cb_present = on_delta.is_some();
        let mut forward = |ev: StreamEvent| {
            if let Some(ref mut cb) = on_delta {
                cb(ev);
            }
        };
        let has_cb = stream && cb_present;

        let mut result = primary.complete(req, if has_cb { Some(&mut forward) } else { None });
        // After a short wait, the first model still has the conversation in its cache. For another
        // one, all of it is new.
        if let (Err(err), false) = (&result, self.fallbacks.is_empty()) {
            if let Some(wait) = short_wait(err) {
                crate::turn::sleep(wait);
                if !crate::turn::stopped() {
                    result = primary.complete(req, if has_cb { Some(&mut forward) } else { None });
                }
            }
        }
        match result {
            Ok((resp, used_xml)) => Ok((resp, used_xml, None)),
            Err(primary_err) => {
                if role != ModelRole::Executor
                    || self.fallbacks.is_empty()
                    || !is_failover_eligible(&primary_err)
                {
                    return Err(primary_err);
                }

                // The user has to hear why their own model failed, whatever else went wrong.
                let mut also = Vec::new();
                let size = estimate_request_tokens(&req.messages, &req.tools);
                let from_id = primary.spec.canonical_id();
                for fb in &self.fallbacks {
                    if crate::turn::stopped() {
                        break;
                    }
                    if size > fb.capabilities.context_window {
                        also.push(format!(
                            "{}: the conversation is too long",
                            fb.spec.canonical_id()
                        ));
                        continue;
                    }
                    let mut fb_req = req.clone();
                    fb_req.model = fb.spec.model.clone();
                    if fb.spec.provider != primary.spec.provider {
                        strip_signed_reasoning(&mut fb_req.messages);
                    }
                    fb_req.stream = stream && fb.capabilities.supports_streaming;
                    let fb_has_cb = fb_req.stream && cb_present;
                    forward(StreamEvent::Restarted);
                    match fb.complete(&fb_req, if fb_has_cb { Some(&mut forward) } else { None }) {
                        Ok((resp, used_xml)) => {
                            let reason = primary_err.to_string().chars().take(300).collect();
                            let to = fb.spec.canonical_id();
                            let failover = Failover {
                                from: from_id,
                                to,
                                reason,
                            };
                            return Ok((resp, used_xml, Some(failover)));
                        }
                        Err(e) => {
                            let e: String = e.to_string().chars().take(300).collect();
                            also.push(format!("{}: {e}", fb.spec.canonical_id()));
                        }
                    }
                }
                Err(with_note(primary_err, &also))
            }
        }
    }
}

/// How long the provider asks to wait, if that is worth it before trying another model.
fn short_wait(err: &LlmError) -> Option<Duration> {
    let LlmError::RateLimited {
        retry_after_ms: Some(ms),
        ..
    } = err
    else {
        return None;
    };
    (*ms <= 10_000).then(|| Duration::from_millis(*ms))
}

/// The same error, which also says what became of the fallbacks.
fn with_note(mut err: LlmError, fallbacks: &[String]) -> LlmError {
    let text = match &mut err {
        LlmError::RateLimited { message, .. } => message,
        LlmError::HttpStatus { body, .. } => body,
        LlmError::AuthMissing(text) => text,
        // Its text is searched for signs of a conversation that is too long.
        _ => return err,
    };
    if !fallbacks.is_empty() {
        text.push_str(&format!(
            " (the fallbacks failed too: {})",
            fallbacks.join("; ")
        ));
    }
    err
}

fn is_failover_eligible(err: &LlmError) -> bool {
    match err {
        LlmError::RateLimited { .. } | LlmError::Transport(_) | LlmError::AuthMissing(_) => true,
        LlmError::HttpStatus { status, .. } => *status >= 500 || *status == 408,
        _ => false,
    }
}
