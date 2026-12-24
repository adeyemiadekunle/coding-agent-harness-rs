use crate::llm::transport::LlmError;
use crate::llm::types::{
    strip_signed_reasoning, CompletionRequest, CompletionResponse, StreamEvent,
};
use crate::llm::LlmClient;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
pub struct ModelRouter {
    pub executor: Arc<LlmClient>,
    pub planner: Option<Arc<LlmClient>>,
    pub fast: Option<Arc<LlmClient>>,
    pub fallbacks: Vec<Arc<LlmClient>>,
}

pub type RoutedCompletion = (CompletionResponse, bool, Option<(String, String)>);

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

        match primary.complete(req, if has_cb { Some(&mut forward) } else { None }) {
            Ok((resp, used_xml)) => Ok((resp, used_xml, None)),
            Err(primary_err) => {
                if role != ModelRole::Executor
                    || self.fallbacks.is_empty()
                    || !is_failover_eligible(&primary_err)
                {
                    return Err(primary_err);
                }

                let mut last_err = primary_err;
                let from_id = primary.spec.canonical_id();
                for fb in &self.fallbacks {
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
                            return Ok((resp, used_xml, Some((from_id, fb.spec.canonical_id()))));
                        }
                        Err(e) => last_err = e,
                    }
                }
                Err(last_err)
            }
        }
    }
}

fn is_failover_eligible(err: &LlmError) -> bool {
    match err {
        LlmError::RateLimited { .. } | LlmError::Transport(_) | LlmError::AuthMissing(_) => true,
        LlmError::HttpStatus { status, .. } => *status >= 500 || *status == 408,
        _ => false,
    }
}
