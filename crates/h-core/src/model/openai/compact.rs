//! Context compaction: native compact requests and the model-summary fallback.

use async_openai::{error::OpenAIError, types::responses::OutputItem};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{OpenAIModel, convert::patch};
use crate::{
    context::Message,
    model::{Compaction, Completion},
};

pub(super) const COMPACT_PROMPT: &str = "Create a concise continuation state from the conversation. \
Preserve the current user request verbatim, decisions, constraints, exact file paths, code changes, \
relevant tool results, failures, and pending work. Clearly distinguish completed work from the next \
action the assistant must take. Never describe context compression itself as the user's task. Never \
invent tools, results, files, or decisions that are absent from the input. Do not continue the task \
or call tools. Output only the continuation state without wrapper tags.";

const SUMMARY_OPEN: &str = "<context_summary>";
const SUMMARY_CLOSE: &str = "</context_summary>";
const SUMMARY_CONTINUE: &str = "Continue the pending task using the context above.";

pub(super) fn is_unsupported_compact_error(error: &OpenAIError) -> bool {
    let OpenAIError::ApiError(response) = error else {
        return false;
    };

    matches!(
        response.status_code,
        reqwest::StatusCode::NOT_FOUND
            | reqwest::StatusCode::METHOD_NOT_ALLOWED
            | reqwest::StatusCode::NOT_IMPLEMENTED
    ) || response.api_error.code.as_deref() == Some("model_not_found")
        || response.api_error.message.contains("model_not_found")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CompactMode {
    Native,
    Model,
}

#[derive(Serialize)]
pub(super) struct CompactRequest {
    pub(super) model: String,
    pub(super) input: Vec<Value>,
}

#[derive(Serialize)]
pub(super) struct SummaryRequest {
    model: String,
    input: Vec<Value>,
    stream: bool,
}

#[derive(Deserialize)]
pub(super) struct CompactResponse {
    pub(super) output: Vec<Value>,
}

impl OpenAIModel {
    pub(super) fn build_summary_request(
        &self,
        input: Vec<Value>,
    ) -> anyhow::Result<SummaryRequest> {
        let instruction =
            serde_json::to_value(Self::input_item(Message::System(COMPACT_PROMPT.to_owned())))?;
        let mut messages = Vec::with_capacity(input.len() + 1);

        messages.push(instruction);
        messages.extend(input);

        Ok(SummaryRequest {
            model: self.config.compact_model().to_owned(),
            input: messages,
            stream: false,
        })
    }

    fn summary_state(output: Vec<Value>) -> anyhow::Result<Vec<u8>> {
        let text = output
            .into_iter()
            .filter_map(|mut item| {
                patch(&mut item);
                serde_json::from_value::<OutputItem>(item).ok()
            })
            .filter_map(|item| match Message::try_from(item) {
                Ok(Message::Assistant(text)) => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");

        if text.trim().is_empty() {
            anyhow::bail!("the compaction model returned no text");
        }

        let summary = format!(
            "{SUMMARY_OPEN}\n{}\n{SUMMARY_CLOSE}\n\n{SUMMARY_CONTINUE}",
            text.trim()
        );
        let item = serde_json::to_value(Self::input_item(Message::User(summary.into())))?;
        Ok(serde_json::to_vec(&vec![item])?)
    }

    pub(super) async fn compact_with_model(&self, input: Vec<Value>) -> anyhow::Result<Compaction> {
        let request = self.build_summary_request(input)?;
        let input_tokens =
            self.estimate_values_with(self.config.compact_model(), &request.input)?;
        let response: CompactResponse = self.client.responses().create_byot(request).await?;
        let output_tokens =
            self.estimate_values_with(self.config.compact_model(), &response.output)?;
        let state = Self::summary_state(response.output)?;
        let total_tokens = input_tokens.saturating_add(output_tokens);

        tracing::info!(
            event = "provider.context.compacted",
            provider = "openai",
            method = "model",
            model = self.config.compact_model(),
            state_bytes = state.len(),
            estimated_input_tokens = input_tokens,
            estimated_output_tokens = output_tokens,
            estimated_total_tokens = total_tokens,
        );

        Ok(Compaction::new(state, Some(total_tokens)))
    }

    pub(super) async fn complete_with_model(
        &self,
        model: &str,
        input: Vec<Value>,
    ) -> anyhow::Result<Completion> {
        let input_tokens = self.estimate_values_with(model, &input)?;
        let request = SummaryRequest {
            model: model.to_owned(),
            input,
            stream: false,
        };
        let response: CompactResponse = self.client.responses().create_byot(request).await?;
        let output_tokens = self.estimate_values_with(model, &response.output)?;
        let text = response
            .output
            .into_iter()
            .filter_map(|mut item| {
                patch(&mut item);
                serde_json::from_value::<OutputItem>(item).ok()
            })
            .filter_map(|item| match Message::try_from(item) {
                Ok(Message::Assistant(text)) => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");

        if text.trim().is_empty() {
            anyhow::bail!("the completion model returned no text");
        }

        let total_tokens = input_tokens.saturating_add(output_tokens);
        Ok(Completion {
            text,
            total_tokens: Some(total_tokens),
        })
    }
}
