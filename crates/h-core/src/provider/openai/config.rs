//! OpenAI provider configuration and reasoning effort mapping.

use async_openai::types::responses::ReasoningEffort as OpenAIReasoningEffort;

use crate::config::ReasoningEffort;

pub(super) fn reasoning_effort_name(effort: &OpenAIReasoningEffort) -> &'static str {
    match effort {
        OpenAIReasoningEffort::None => "none",
        OpenAIReasoningEffort::Minimal => "minimal",
        OpenAIReasoningEffort::Low => "low",
        OpenAIReasoningEffort::Medium => "medium",
        OpenAIReasoningEffort::High => "high",
        OpenAIReasoningEffort::Xhigh => "xhigh",
    }
}

impl From<ReasoningEffort> for OpenAIReasoningEffort {
    fn from(value: ReasoningEffort) -> Self {
        match value {
            ReasoningEffort::None => Self::None,
            ReasoningEffort::Minimal => Self::Minimal,
            ReasoningEffort::Low => Self::Low,
            ReasoningEffort::Medium => Self::Medium,
            ReasoningEffort::High => Self::High,
            ReasoningEffort::Xhigh | ReasoningEffort::Max => Self::Xhigh,
        }
    }
}

#[derive(Clone)]
pub struct OpenAIProviderConfig {
    pub(super) base_url: String,
    pub(super) bearer_token: String,
    pub(super) model: String,
    /// Model context compaction runs on. `None` falls back to `model`.
    compact_model: Option<String>,
    pub(super) reasoning_effort: OpenAIReasoningEffort,
    /// Stable routing key for prompt caching, when the model supports it.
    /// Requests sharing a key are routed consistently and, on GPT-5.6 and
    /// later models, get the more reliable cache matching.
    pub(super) prompt_cache_key: Option<String>,
}

impl OpenAIProviderConfig {
    pub fn new(
        base_url: impl Into<String>,
        bearer_token: impl Into<String>,
        model: impl Into<String>,
        reasoning_effort: ReasoningEffort,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            bearer_token: bearer_token.into(),
            model: model.into(),
            compact_model: None,
            reasoning_effort: reasoning_effort.into(),
            prompt_cache_key: None,
        }
    }

    /// Uses a dedicated model for context compaction, instead of the
    /// conversation model. Both the server-side compact endpoint and the
    /// model-based fallback run on it.
    pub fn with_compact_model(mut self, model: impl Into<String>) -> Self {
        self.compact_model = Some(model.into());
        self
    }

    /// The model compaction requests run on: the configured compact model,
    /// falling back to the conversation model.
    pub fn compact_model(&self) -> &str {
        self.compact_model.as_deref().unwrap_or(&self.model)
    }

    /// Sets the `prompt_cache_key` sent on every request. Callers must gate
    /// this on [`supports_prompt_cache_key`]; older models and third-party
    /// gateways reject unknown request fields.
    pub fn with_prompt_cache_key(mut self, key: impl Into<String>) -> Self {
        self.prompt_cache_key = Some(key.into());
        self
    }
}

/// Whether the model accepts `prompt_cache_key` in the request. GPT-5.6 and
/// later model families require it for reliable cache matching; older models
/// reject the field outright, and OpenAI-compatible gateways do not guarantee
/// to ignore it.
pub fn supports_prompt_cache_key(model: &str) -> bool {
    let Some(rest) = model.strip_prefix("gpt-5.") else {
        return model.starts_with("gpt-6") || model.starts_with("gpt-7");
    };
    let minor = rest
        .split(['.', '-'])
        .next()
        .and_then(|v| v.parse::<u32>().ok());

    minor.is_some_and(|minor| minor >= 6)
}
