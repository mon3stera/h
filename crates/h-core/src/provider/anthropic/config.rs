//! Anthropic provider configuration and reasoning effort mapping.

use serde_json::{Value, json};

use crate::config::ReasoningEffort;

pub(super) fn effort_name(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::None => "none",
        ReasoningEffort::Minimal => "minimal",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Xhigh => "xhigh",
        ReasoningEffort::Max => "max",
    }
}

pub(super) fn thinking(effort: ReasoningEffort) -> Value {
    let budget = match effort {
        ReasoningEffort::None => return json!({ "type": "disabled" }),
        ReasoningEffort::Minimal => 1_024,
        ReasoningEffort::Low => 2_048,
        ReasoningEffort::Medium => 4_096,
        ReasoningEffort::High => 8_192,
        ReasoningEffort::Xhigh | ReasoningEffort::Max => 16_384,
    };

    json!({
        "type": "enabled",
        "budget_tokens": budget,
    })
}

#[derive(Clone)]
pub struct AnthropicProviderConfig {
    pub(super) base_url: String,
    pub(super) api_key: Option<String>,
    pub(super) auth_token: Option<String>,
    pub(super) model: String,
    /// Model context compaction runs on. `None` falls back to `model`.
    compact_model: Option<String>,
    pub(super) reasoning_effort: ReasoningEffort,
}

impl AnthropicProviderConfig {
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        auth_token: Option<String>,
        model: impl Into<String>,
        reasoning_effort: ReasoningEffort,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key,
            auth_token,
            model: model.into(),
            compact_model: None,
            reasoning_effort,
        }
    }

    /// Uses a dedicated model for context compaction, instead of the
    /// conversation model. The compacted continuation state is model-agnostic
    /// text, so a cheaper or faster model is safe here.
    pub fn with_compact_model(mut self, model: impl Into<String>) -> Self {
        self.compact_model = Some(model.into());
        self
    }

    /// The model compaction requests run on: the configured compact model,
    /// falling back to the conversation model.
    pub fn compact_model(&self) -> &str {
        self.compact_model.as_deref().unwrap_or(&self.model)
    }
}
