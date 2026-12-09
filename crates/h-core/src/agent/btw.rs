//! A one-shot answer on the active context, outside the main turn pipeline.

use std::future::Future;

use futures::StreamExt;
use tokio::sync::mpsc::Sender;

use super::Agent;
use crate::{
    context::Message,
    event::{AgentViewEvent, CompletedReason, ModelSignal},
    model::Model,
};

impl<P: Model> Agent<P> {
    /// Capture the settled, model-facing context before the next main turn can
    /// change it. The owned job has no access to the agent, tools, or plugins.
    pub(super) fn btw_job(
        &self,
        question: String,
        updates: Sender<AgentViewEvent>,
    ) -> impl Future<Output = ()> + Send + 'static {
        let snapshot = (!updates.is_closed()).then(|| {
            let provider = self.provider.without_builtin_tools()?.ok_or_else(|| {
                anyhow::anyhow!("the current model does not support tool-free side questions")
            })?;
            let mut messages = self.projected_messages(false);
            messages.push(Message::User(
                format!("Answer this side question using only the conversation above and what you already know. Do not perform actions. If the context is insufficient, say so.\n\n{question}").into(),
            ));
            Ok::<_, anyhow::Error>((provider, messages))
        });

        async move {
            let Some(snapshot) = snapshot else {
                return;
            };
            let result = tokio::select! {
                biased;
                _ = updates.closed() => return,
                result = async {
                    let (provider, messages) = snapshot?;
                    run_snapshot(provider.as_ref(), &messages, &updates).await
                } => result,
            };

            let (completed, error) = match result {
                Ok(()) => (true, None),
                Err(error) => (false, Some(error.to_string())),
            };
            let _ = updates
                .send(AgentViewEvent::TurnFinished { completed, error })
                .await;
        }
    }
}

async fn run_snapshot(
    provider: &dyn Model,
    messages: &[Message],
    updates: &Sender<AgentViewEvent>,
) -> anyhow::Result<()> {
    updates.send(AgentViewEvent::TurnStart).await?;
    let mut stream = provider.stream(messages).await?;
    let mut has_text = false;
    while let Some(signal) = stream.next().await {
        match signal? {
            ModelSignal::TextDelta(delta) => {
                has_text |= !delta.trim().is_empty();
                updates.send(AgentViewEvent::TextDelta(delta)).await?;
            }
            ModelSignal::Completed {
                reason: CompletedReason::Final,
                ..
            } => {
                anyhow::ensure!(has_text, "the model returned no text");
                updates.send(AgentViewEvent::Completed).await?;
                return Ok(());
            }
            ModelSignal::Completed {
                reason: CompletedReason::NeedCall,
                ..
            }
            | ModelSignal::ToolCallStarted(_)
            | ModelSignal::ToolCallCompleted(_)
            | ModelSignal::Search(_) => anyhow::bail!("side questions cannot call tools"),
            ModelSignal::Reasoning(_) | ModelSignal::Unsupported => {}
        }
    }
    anyhow::bail!("the model stream ended before completing the answer")
}
