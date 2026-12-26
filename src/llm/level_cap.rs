//! What a server has said about the thinking levels of its model.

use crate::llm::thinking::ThinkingLevel;
use crate::llm::types::CompletionRequest;
use std::sync::atomic::{AtomicU8, Ordering};

/// Starts with all levels, and learns from what the server refuses.
#[derive(Default)]
pub(crate) struct LevelCap(AtomicU8);

const ALL: u8 = 0;
const UP_TO_HIGH: u8 = 1;
const NONE: u8 = 2;

impl LevelCap {
    /// What to send in place of a level.
    pub fn apply(&self, level: ThinkingLevel) -> Option<ThinkingLevel> {
        match self.0.load(Ordering::Relaxed) {
            ALL => Some(level),
            UP_TO_HIGH => Some(level.min(ThinkingLevel::High)),
            _ => None,
        }
    }

    /// The level to send with a request.
    pub fn for_request(&self, req: &CompletionRequest) -> Option<ThinkingLevel> {
        let budget = req.thinking_budget_tokens.map(ThinkingLevel::from_budget);
        self.apply(req.thinking_level.or(budget)?)
    }

    /// The same by its name. A budget of no tokens is `none`, for a model that should not think.
    pub fn effort(&self, req: &CompletionRequest) -> Option<&'static str> {
        let is_none = req.thinking_level.is_none() && req.thinking_budget_tokens == Some(0);
        let level = self.for_request(req)?;
        Some(if is_none { "none" } else { level.as_str() })
    }

    /// Notes that the server refused this level, so that a lower one or none is sent from now on.
    pub fn refuse(&self, sent: ThinkingLevel) {
        let cap = if sent > ThinkingLevel::High {
            UP_TO_HIGH
        } else {
            NONE
        };
        self.0.fetch_max(cap, Ordering::Relaxed);
    }
}
