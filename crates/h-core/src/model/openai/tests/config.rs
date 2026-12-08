//! Configuration, reasoning effort and request-building tests.

use super::*;

#[test]
fn maps_configured_reasoning_efforts() {
    for (configured, effective) in [
        (ReasoningEffort::None, "none"),
        (ReasoningEffort::Minimal, "minimal"),
        (ReasoningEffort::Low, "low"),
        (ReasoningEffort::Medium, "medium"),
        (ReasoningEffort::High, "high"),
        (ReasoningEffort::Xhigh, "xhigh"),
        (ReasoningEffort::Max, "xhigh"),
    ] {
        let provider = provider(configured);

        assert_eq!(provider.thinking_effort(), Some(effective));
    }
}

#[test]
fn prompt_cache_key_is_gated_on_the_model_family() {
    for (model, supported) in [
        ("gpt-5.6", true),
        ("gpt-5.6-pro", true),
        ("gpt-5.7", true),
        ("gpt-6", true),
        ("gpt-5.2", false),
        ("gpt-5", false),
        ("gpt-4.1", false),
        ("o3", false),
        ("deepseek-chat", false),
    ] {
        assert_eq!(
            supports_prompt_cache_key(model),
            supported,
            "{model} should be {supported}"
        );
    }
}

#[test]
fn build_request_sends_the_cache_key_only_when_configured() {
    let with_key = OpenAIModel::from_config(
        OpenAIModelConfig::new(
            "https://example.com",
            "secret",
            "gpt-5.6-sol",
            ReasoningEffort::Medium,
        )
        .with_prompt_cache_key("h:primary:gpt-5.6:abcd1234"),
    );
    let request = with_key.build_request(Vec::new()).unwrap();
    let value = serde_json::to_value(request).unwrap();

    assert_eq!(value["prompt_cache_key"], "h:primary:gpt-5.6:abcd1234");

    let without_key = provider(ReasoningEffort::Medium);
    let request = without_key.build_request(Vec::new()).unwrap();
    let value = serde_json::to_value(request).unwrap();

    assert!(
        value.get("prompt_cache_key").is_none(),
        "providers without a key must not send the field"
    );
}

#[test]
fn request_and_accessors_use_configured_reasoning_effort() {
    let provider = provider(ReasoningEffort::High);
    let request = provider.build_request(Vec::new()).unwrap();
    let value = serde_json::to_value(request).unwrap();

    assert_eq!(provider.name(), "gpt-5.6-sol");
    assert_eq!(provider.thinking_effort(), Some("high"));
    assert_eq!(value["model"], "gpt-5.6-sol");
    assert_eq!(value["reasoning"]["effort"], "high");
    assert_eq!(
        value["include"],
        json!([
            "reasoning.encrypted_content",
            "web_search_call.action.sources"
        ])
    );
    assert!(!value.to_string().contains("secret"));
}

#[test]
fn max_reasoning_effort_is_sent_as_xhigh() {
    let provider = provider(ReasoningEffort::Max);
    let request = provider.build_request(Vec::new()).unwrap();
    let value = serde_json::to_value(request).unwrap();

    assert_eq!(value["reasoning"]["effort"], "xhigh");
}

#[test]
fn set_thinking_effort_updates_accessor_and_subsequent_requests() {
    let provider = provider(ReasoningEffort::Medium);
    assert_eq!(provider.thinking_effort(), Some("medium"));

    provider.set_thinking_effort(ReasoningEffort::High).unwrap();
    assert_eq!(provider.thinking_effort(), Some("high"));

    let request = provider.build_request(Vec::new()).unwrap();
    let value = serde_json::to_value(request).unwrap();
    assert_eq!(value["reasoning"]["effort"], "high");
}
