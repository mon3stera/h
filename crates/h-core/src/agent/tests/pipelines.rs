//! Tests for the agent loop's extension-point waterfalls.

use super::*;

struct RecordingTool {
    calls: Arc<Mutex<Vec<Value>>>,
}

#[async_trait::async_trait]
impl DynTool for RecordingTool {
    fn name(&self) -> &str {
        "recorder"
    }

    fn description(&self) -> &str {
        "records the arguments of every call"
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    fn definition(&self) -> anyhow::Result<ToolDefinition> {
        Ok(ToolDefinition {
            name: "recorder".to_owned(),
            description: "records the arguments of every call".to_owned(),
            arguments: json!({ "type": "object" }),
        })
    }

    async fn call(&self, arguments: Value) -> anyhow::Result<ToolOutput<Value>> {
        self.calls.lock().unwrap().push(arguments);

        Ok(ToolOutput::new(json!({ "ok": true })))
    }

    fn compact(&self, _summary: &Summary) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    async fn cancel(&self, _arguments: Value) -> anyhow::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn tool_gate_middleware_can_deny_a_call() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(ToolProvider { calls: Vec::new() });

    agent.tool_registry_mut().register(RecordingTool {
        calls: calls.clone(),
    });

    let kernel = chorda::Kernel::new();
    let ctx = kernel.root_ctx();

    ctx.middleware::<AgentToolGate, _, _>(|call, _next| async move {
        ToolCallResult::failure(call.id().clone(), "denied by policy")
    });

    agent.with_kernel_ctx(ctx);

    let result = agent
        .handle_tool_call(&ToolCall::new("gate-1", "recorder", json!({})))
        .await;

    assert_eq!(
        result.into_provider_output(),
        json!({ "error": "denied by policy" }).to_string()
    );
    assert!(
        calls.lock().unwrap().is_empty(),
        "a denied call must never reach the tool"
    );

    kernel.dispose().await;
}

#[tokio::test]
async fn tool_gate_middleware_can_rewrite_arguments() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(ToolProvider { calls: Vec::new() });

    agent.tool_registry_mut().register(RecordingTool {
        calls: calls.clone(),
    });

    let kernel = chorda::Kernel::new();
    let ctx = kernel.root_ctx();

    ctx.middleware::<AgentToolGate, _, _>(|call, next| async move {
        let mut arguments = call.arguments().clone();
        arguments["injected"] = json!(true);

        let rewritten = ToolCall::new(call.id().clone(), call.name(), arguments);

        next.run(rewritten).await
    });

    agent.with_kernel_ctx(ctx);

    agent
        .handle_tool_call(&ToolCall::new(
            "gate-2",
            "recorder",
            json!({ "original": true }),
        ))
        .await;

    let calls = calls.lock().unwrap();

    assert_eq!(
        calls.as_slice(),
        [json!({ "original": true, "injected": true })],
        "the gate rewrote the arguments before execution"
    );
}

#[tokio::test]
async fn pre_request_middleware_can_rewrite_messages() {
    let input = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(CapturingProvider {
        input: input.clone(),
    });

    let kernel = chorda::Kernel::new();
    let ctx = kernel.root_ctx();

    ctx.middleware::<AgentPreRequest, _, _>(|mut messages, next| async move {
        messages.push(Message::ToolCall {
            call_id: "injected".to_owned(),
            name: "redacted".to_owned(),
            arguments: "{}".to_owned(),
        });

        next.run(messages).await
    });

    agent.with_kernel_ctx(ctx);

    let messages = vec![Message::ToolCall {
        call_id: "original".to_owned(),
        name: "search".to_owned(),
        arguments: "{}".to_owned(),
    }];

    agent.open_stream(messages, &cancellation()).await.unwrap();

    assert_eq!(
        input.lock().unwrap().len(),
        2,
        "the provider saw the rewritten request"
    );
    assert!(matches!(
        input.lock().unwrap().last(),
        Some(Message::ToolCall { call_id, .. }) if call_id == "injected"
    ));

    kernel.dispose().await;
}

#[tokio::test]
async fn post_step_reports_reach_observers() {
    let reports = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(ToolProvider { calls: Vec::new() });

    let kernel = chorda::Kernel::new();
    let ctx = kernel.root_ctx();

    let observed = reports.clone();

    ctx.middleware::<AgentPostStep, _, _>(move |report, next| {
        let reports = observed.clone();

        async move {
            reports.lock().unwrap().push(report.clone());

            next.run(report).await
        }
    });

    agent.with_kernel_ctx(ctx);

    agent
        .report_step(StepReport {
            request_index: 1,
            total_tokens: Some(120),
            usage: Some(Usage {
                input_tokens: 100,
                output_tokens: 20,
                cached_tokens: None,
                cache_write_tokens: None,
            }),
            duration_ms: 42,
        })
        .await;

    let observed = reports.lock().unwrap().clone();

    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].request_index, 1);
    assert_eq!(observed[0].total_tokens, Some(120));

    kernel.dispose().await;
}
