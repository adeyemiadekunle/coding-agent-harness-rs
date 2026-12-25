//! How much a model thinks before it answers. The companies call this effort or reasoning.

use crate::capabilities::{claude_version, version_after, ModelSpec, ProviderKind};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// How much a model thinks. More takes longer and costs more. Without one, the company that made
/// the model decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ThinkingLevel {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    pub const ALL: [Self; 5] = [Self::Low, Self::Medium, Self::High, Self::Xhigh, Self::Max];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// For models that take a number of tokens instead.
    pub fn budget_tokens(self) -> u32 {
        match self {
            Self::Low => 2_048,
            Self::Medium => 8_192,
            Self::High => 16_384,
            // Several models take no more than this.
            Self::Xhigh | Self::Max => 24_576,
        }
    }

    /// For models that take a level instead of a number of tokens.
    pub fn from_budget(tokens: u32) -> Self {
        match tokens {
            0..=2_048 => Self::Low,
            2_049..=8_192 => Self::Medium,
            _ => Self::High,
        }
    }

    /// The levels that a model has, as far as its name tells. A company may still refuse one.
    pub fn of_model(spec: &ModelSpec) -> Vec<Self> {
        let levels = Self::ALL.into_iter();
        levels
            .filter(|level| level.for_model(spec) == Some(*level))
            .collect()
    }

    /// The level that a model has in place of this one: this one, or the nearest below it.
    /// `None` if it has none.
    pub fn for_model(self, spec: &ModelSpec) -> Option<Self> {
        if matches!(spec.provider, ProviderKind::Command | ProviderKind::Mock) {
            return None;
        }
        let name = spec.model.to_ascii_lowercase();
        // The company does not matter: others offer the same models, such as OpenRouter.
        if name.contains("claude") {
            return match claude_version(&name) {
                Some((_, major, minor)) if (major, minor) < (3, 7) => None,
                Some((_, 4, 6)) if self == Self::Xhigh => Some(Self::High),
                // Older ones take a number of tokens, which is the same for the last two.
                Some((_, major, minor)) if (major, minor) < (4, 6) => Some(self.min(Self::Xhigh)),
                _ => Some(self),
            };
        }
        if name.contains("gemini") {
            let most = if ["gemini-1", "gemini-2.0"].iter().any(|m| name.contains(m)) {
                return None;
            } else if name.contains("gemini-3-pro") {
                // It has no level in between.
                return Some(if self == Self::Low { self } else { Self::High });
            } else if name.contains("gemini-3") || name.contains("carbon") {
                Self::High
            } else {
                Self::Xhigh
            };
            return Some(self.min(most));
        }
        if name.contains("gemma") || name.contains("gpt-4") || name.contains("gpt-3") {
            return None;
        }
        let most = match (version_after(&name, "gpt-"), version_after(&name, "grok-")) {
            (Some(gpt), _) if gpt >= (6, 0) => Self::Max,
            (Some(gpt), _) if gpt >= (5, 2) => Self::Xhigh,
            (_, Some((4, 3))) => Self::Medium,
            (_, Some(grok)) if grok >= (4, 6) => Self::Xhigh,
            _ => Self::High,
        };
        Some(self.min(most))
    }
}

impl fmt::Display for ThinkingLevel {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ThinkingLevel {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let level = Self::ALL.into_iter().find(|level| level.as_str() == text);
        level.ok_or_else(|| "it has to be low, medium, high, xhigh or max".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ThinkingLevel::*;

    #[test]
    fn a_model_gets_the_nearest_level_it_has() {
        for (model, wanted, got) in [
            ("anthropic/claude-opus-5-6", Max, Some(Max)),
            ("anthropic/claude-sonnet-4-6", Xhigh, Some(High)),
            ("anthropic/claude-sonnet-4-6", Max, Some(Max)),
            ("anthropic/claude-haiku-4-5", Medium, Some(Medium)),
            ("anthropic/claude-3-5-haiku-latest", High, None),
            ("openrouter/anthropic/claude-sonnet-5-6", Xhigh, Some(Xhigh)),
            ("bedrock/global.anthropic.claude-sonnet-5-6", Max, Some(Max)),
            ("openai/gpt-6.2-sol", Max, Some(Max)),
            ("openai/gpt-5.2", Max, Some(Xhigh)),
            ("openai/gpt-5", Xhigh, Some(High)),
            ("openai/gpt-4o", High, None),
            ("gemini/gemini-4-carbon", Xhigh, Some(High)),
            ("gemini/gemini-4-neon", Max, Some(Xhigh)),
            ("gemini/gemini-helium", Low, Some(Low)),
            ("gemini/gemini-3-pro-preview", Medium, Some(High)),
            ("xai/grok-4.7", Max, Some(Xhigh)),
            ("xai/grok-4.3", High, Some(Medium)),
            ("ollama/gpt-oss:20b", Max, Some(High)),
            ("mock://echo", High, None),
        ] {
            let spec = ModelSpec::parse(model);
            assert_eq!(wanted.for_model(&spec), got, "{model}");
        }
        let gemini = ModelSpec::parse("gemini/gemini-3.8-flash");
        assert_eq!(ThinkingLevel::of_model(&gemini), [Low, Medium, High]);
    }

    #[test]
    fn levels_have_names() {
        for level in ThinkingLevel::ALL {
            assert_eq!(level.as_str().parse(), Ok(level));
            assert_eq!(serde_json::to_value(level).unwrap(), level.as_str());
        }
        assert!("much".parse::<ThinkingLevel>().is_err());
    }
}
