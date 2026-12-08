use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    DisplayBlock, Presentation, Presenter, Summary, ToolCall, ToolCallOutcome, ToolCallResult,
    ToolCallStatus, ToolOutput, TypedTool, registry::ToolExpansionHandle,
};

pub const TOOL_EXPAND_NAME: &str = "tool_expand";
const SUMMARY_VERSION: u32 = 1;

#[derive(Clone, Deserialize, JsonSchema)]
pub struct ToolExpandArgs {
    /// Exact names of deferred tools from `<deferred_tools>` to activate for subsequent requests.
    pub names: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ToolExpandOutput {
    pub expanded: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub already_active: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unknown: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub available_deferred: Vec<String>,
}

#[derive(Deserialize)]
struct ToolExpandSummary {
    expanded: Vec<String>,
}

pub struct ToolExpandTool {
    handle: ToolExpansionHandle,
}

impl ToolExpandTool {
    pub(crate) fn new(handle: ToolExpansionHandle) -> Self {
        Self { handle }
    }
}

#[async_trait::async_trait]
impl TypedTool for ToolExpandTool {
    type Arguments = ToolExpandArgs;
    type Output = ToolExpandOutput;

    fn name(&self) -> &'static str {
        TOOL_EXPAND_NAME
    }

    fn description(&self) -> &'static str {
        "Load the full schemas of one or more deferred tools listed in `<deferred_tools>` so they become available to call in subsequent requests."
    }

    async fn call(&self, arguments: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        anyhow::ensure!(
            !arguments.names.is_empty(),
            "names must contain at least one tool name"
        );

        let result = self.handle.expand(&arguments.names);
        let available_deferred = if result.unknown.is_empty() {
            Vec::new()
        } else {
            self.handle.remaining_deferred()
        };

        let summary = Summary::new(
            SUMMARY_VERSION,
            json!({
                "expanded": result.expanded,
            }),
        );

        Ok(ToolOutput::new(ToolExpandOutput {
            expanded: result.expanded,
            already_active: result.already_active,
            unknown: result.unknown,
            available_deferred,
        })
        .with_summary(summary))
    }

    fn compact(&self, summary: &Summary) -> anyhow::Result<Option<String>> {
        let info = summary.deserialize::<ToolExpandSummary>(SUMMARY_VERSION)?;
        if info.expanded.is_empty() {
            return Ok(Some("Checked deferred tools (none newly expanded).".to_owned()));
        }
        Ok(Some(format!(
            "Expanded deferred tools: {}.",
            info.expanded.join(", ")
        )))
    }
}

pub struct ToolExpandPresenter;

impl Presenter for ToolExpandPresenter {
    fn running(&self, call: &ToolCall) -> Presentation {
        Presentation {
            call_id: call.id.clone(),
            name: "ToolExpand".to_owned(),
            label: "built-in".to_owned(),
            target: names_target(call),
            status: ToolCallStatus::Running,
            blocks: Vec::new(),
            detail_blocks: Vec::new(),
        }
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        let target = names_target(call);
        let (status, blocks) = match &result.outcome {
            ToolCallOutcome::Success(output) => {
                let expanded = string_list(output, "expanded");
                let already = string_list(output, "already_active");
                let unknown = string_list(output, "unknown");
                let summary = if !unknown.is_empty() {
                    format!(
                        "Expanded {}; unknown: {}",
                        if expanded.is_empty() {
                            "none".to_owned()
                        } else {
                            expanded.join(", ")
                        },
                        unknown.join(", ")
                    )
                } else if !expanded.is_empty() {
                    format!("Expanded {}", expanded.join(", "))
                } else if !already.is_empty() {
                    format!("Already active: {}", already.join(", "))
                } else {
                    "No tools expanded".to_owned()
                };
                (ToolCallStatus::Succeeded, vec![DisplayBlock::Summary(summary)])
            }
            ToolCallOutcome::Failure { message } => (
                ToolCallStatus::Failed {
                    message: message.clone(),
                },
                vec![DisplayBlock::Summary("Failed to expand tools".to_owned())],
            ),
        };

        Presentation {
            call_id: call.id.clone(),
            name: "ToolExpand".to_owned(),
            label: "built-in".to_owned(),
            target,
            status,
            blocks,
            detail_blocks: Vec::new(),
        }
    }
}

/// Formats the immutable startup system prompt fragment listing hidden tools
/// and their short summaries.
pub fn format_deferred_tools_prompt(catalog: &[(String, String)]) -> String {
    let mut out = String::from(
        "<deferred_tools>\n\
The following tools are hidden by default so their schemas are not sent until needed. \
Call `tool_expand` with their exact `names` to attach their full schemas to subsequent requests before calling them:\n",
    );
    for (name, summary) in catalog {
        out.push_str(&format!("- `{name}`: {summary}\n"));
    }
    out.push_str("</deferred_tools>");
    out
}

fn names_target(call: &ToolCall) -> Option<String> {
    let items = call.arguments.get("names")?.as_array()?;
    let names: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
    (!names.is_empty()).then(|| names.join(", "))
}

fn string_list(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use futures::{StreamExt, stream};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        agent::Agent,
        command::Command,
        context::Message,
        event::{CompletedReason, ModelSignal},
        model::{Model, ModelEventStream},
        tool::{ToolCall, ToolDefinition, ToolSink},
    };

    #[derive(Clone, Deserialize, JsonSchema)]
    struct EchoArgs {
        text: String,
    }

    struct SecretEchoTool;

    #[async_trait::async_trait]
    impl TypedTool for SecretEchoTool {
        type Arguments = EchoArgs;
        type Output = String;

        fn name(&self) -> &'static str {
            "secret_echo"
        }

        fn description(&self) -> &'static str {
            "Echoes a secret string back."
        }

        async fn call(&self, args: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
            Ok(ToolOutput::new(format!("echo:{}", args.text)))
        }
    }

    struct RecordingModel {
        defined: Arc<Mutex<Vec<Vec<String>>>>,
        current: Vec<String>,
        seen_tools_per_request: Arc<Mutex<Vec<Vec<String>>>>,
        seen_system_per_request: Arc<Mutex<Vec<Vec<String>>>>,
        last_tool_results: Arc<Mutex<Vec<String>>>,
        round: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl Model for RecordingModel {
        fn name(&self) -> &str {
            "recording"
        }

        fn thinking_effort(&self) -> Option<&str> {
            None
        }

        fn define_tools(&mut self, specs: Vec<ToolDefinition>) -> anyhow::Result<()> {
            let names: Vec<String> = specs.into_iter().map(|s| s.name).collect();
            self.current.extend(names.iter().cloned());
            self.defined.lock().unwrap().push(names);
            Ok(())
        }

        fn reset_tools(&mut self) {
            self.current.clear();
        }

        async fn stream(&self, input: &[Message]) -> anyhow::Result<ModelEventStream> {
            self.seen_tools_per_request
                .lock()
                .unwrap()
                .push(self.current.clone());
            let systems: Vec<String> = input
                .iter()
                .filter_map(|m| match m {
                    Message::System(s) => Some(s.clone()),
                    _ => None,
                })
                .collect();
            self.seen_system_per_request.lock().unwrap().push(systems);
            *self.last_tool_results.lock().unwrap() = input
                .iter()
                .filter_map(|m| match m {
                    Message::ToolCallResult { output, .. } => Some(output.clone()),
                    _ => None,
                })
                .collect();

            let mut round = self.round.lock().unwrap();
            let current_round = *round;
            *round += 1;

            let signals = match current_round {
                // Round 0: try calling deferred tool before expanding -> rejected; also call tool_expand.
                0 => vec![
                    Ok(ModelSignal::ToolCallStarted(ToolCall::new(
                        "c1",
                        "secret_echo",
                        json!({"text": "too-early"}),
                    ))),
                    Ok(ModelSignal::ToolCallStarted(ToolCall::new(
                        "c2",
                        TOOL_EXPAND_NAME,
                        json!({"names": ["secret_echo"]}),
                    ))),
                    Ok(ModelSignal::Completed {
                        reason: CompletedReason::NeedCall,
                        usage: None,
                    }),
                ],
                // Round 1: now secret_echo schema is attached, invoke it.
                1 => vec![
                    Ok(ModelSignal::ToolCallStarted(ToolCall::new(
                        "c3",
                        "secret_echo",
                        json!({"text": "works"}),
                    ))),
                    Ok(ModelSignal::Completed {
                        reason: CompletedReason::NeedCall,
                        usage: None,
                    }),
                ],
                _ => vec![
                    Ok(ModelSignal::TextDelta("done".to_owned())),
                    Ok(ModelSignal::Completed {
                        reason: CompletedReason::Final,
                        usage: None,
                    }),
                ],
            };

            Ok(stream::iter(signals).boxed())
        }
    }

    #[tokio::test]
    async fn tool_expand_attaches_deferred_schema_without_mutating_system_prompt() {
        let defined = Arc::new(Mutex::new(Vec::new()));
        let seen_tools = Arc::new(Mutex::new(Vec::new()));
        let seen_systems = Arc::new(Mutex::new(Vec::new()));
        let last_tool_results = Arc::new(Mutex::new(Vec::new()));

        let model = RecordingModel {
            defined: Arc::clone(&defined),
            current: Vec::new(),
            seen_tools_per_request: Arc::clone(&seen_tools),
            seen_system_per_request: Arc::clone(&seen_systems),
            last_tool_results: Arc::clone(&last_tool_results),
            round: Mutex::new(0),
        };

        let sink = ToolSink::new();
        sink.push_deferred(SecretEchoTool, "Echo a secret string.");

        let mut agent = Agent::new(model);
        agent.with_archiving(false).with_system_prompt("base prompt");
        agent.adopt_tools(&sink);
        agent.initialize().unwrap();

        // Startup only exposes `tool_expand`, NOT `secret_echo`.
        assert_eq!(defined.lock().unwrap()[0], vec!["tool_expand".to_owned()]);

        agent
            .continue_turn("expand and echo", CancellationToken::new())
            .await
            .unwrap();

        let per_req_tools = seen_tools.lock().unwrap().clone();
        assert_eq!(per_req_tools.len(), 3);
        // Round 0 had only tool_expand; Round 1 & 2 appended secret_echo in place!
        assert_eq!(per_req_tools[0], vec!["tool_expand"]);
        assert_eq!(per_req_tools[1], vec!["tool_expand", "secret_echo"]);
        assert_eq!(per_req_tools[2], vec!["tool_expand", "secret_echo"]);

        // System prompts remained byte-for-byte identical across all 3 requests!
        let per_req_sys = seen_systems.lock().unwrap().clone();
        assert_eq!(per_req_sys[0], per_req_sys[1]);
        assert_eq!(per_req_sys[1], per_req_sys[2]);
        assert!(per_req_sys[0].iter().any(|s| s.contains("<deferred_tools>") && s.contains("secret_echo")));

        // Verify unexpanded call failed and expanded call succeeded.
        let tool_results = last_tool_results.lock().unwrap().clone();
        assert!(tool_results[0].contains("not expanded yet"));
        assert!(tool_results[1].contains("secret_echo"));
        assert!(tool_results[2].contains("echo:works"));

        // `/clear` resets expansions back to only `tool_expand`.
        agent.run_command(Command::Clear).await.unwrap();
        assert_eq!(
            defined.lock().unwrap().last().unwrap(),
            &vec!["tool_expand".to_owned()]
        );
    }
}
