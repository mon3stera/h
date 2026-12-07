//! Per-turn bookkeeping: request counters and token tallies
//! ([`TurnMetrics`]), and the tool calls buffered from one provider
//! response ([`ResponseBatch`]).

use crate::{context::Message, event::Usage, tool::ToolCall};

#[derive(Default)]
pub(super) struct TurnMetrics {
    pub(super) provider_requests: usize,
    pub(super) text_delta_count: usize,
    pub(super) text_delta_bytes: usize,
    pub(super) tool_call_count: usize,
    pub(super) unsupported_signal_count: usize,
    pub(super) completion_reason: &'static str,
    settled_tokens: Option<usize>,
    request_tokens: Option<RequestTokens>,
    pub(super) total_tokens: Option<usize>,
    /// The provider-reported usage of the in-flight request, replacing the
    /// local estimates when the request settles.
    pub(super) usage: Option<Usage>,
}

struct RequestTokens {
    input: Option<usize>,
    output: Option<usize>,
    messages: Vec<Message>,
    buf: String,
}

impl TurnMetrics {
    pub(super) fn new() -> Self {
        Self {
            settled_tokens: Some(0),
            total_tokens: Some(0),
            ..Self::default()
        }
    }

    pub(super) fn start_request(&mut self, input: Option<usize>) {
        debug_assert!(self.request_tokens.is_none());
        self.request_tokens = Some(RequestTokens {
            input,
            output: Some(0),
            messages: Vec::new(),
            buf: String::new(),
        });
        self.refresh_total();
    }

    pub(super) fn append_output(&mut self, text: &str) {
        if let Some(request) = self.request_tokens.as_mut() {
            request.buf.push_str(text);
        }
    }

    pub(super) fn push_output(&mut self, message: Message) {
        let Some(request) = self.request_tokens.as_mut() else {
            return;
        };

        request.finish_buf();
        request.messages.push(message);
    }

    pub(super) fn output(&self) -> Option<Vec<Message>> {
        self.request_tokens.as_ref().map(RequestTokens::output)
    }

    pub(super) fn set_output_tokens(&mut self, output: Option<usize>) {
        if let Some(request) = self.request_tokens.as_mut() {
            request.output = output;
            self.refresh_total();
        }
    }

    /// Carries the provider's exact usage of the in-flight request into its
    /// settlement, replacing the locally estimated request and output counts.
    pub(super) fn set_usage(&mut self, usage: Option<Usage>) {
        self.usage = usage;
    }

    pub(super) fn finish_request(&mut self) {
        let total = self.total_tokens;

        if self.request_tokens.take().is_none() {
            return;
        }

        self.settled_tokens = match self.usage.take() {
            Some(usage) => self.settled_tokens.map(|settled| {
                settled
                    .saturating_add(usage.input_tokens)
                    .saturating_add(usage.output_tokens)
            }),
            None => total,
        };
        self.total_tokens = self.settled_tokens;
    }

    pub(super) fn add_tokens(&mut self, tokens: Option<usize>) {
        self.settled_tokens = match (self.settled_tokens, tokens) {
            (Some(total), Some(tokens)) => Some(total.saturating_add(tokens)),
            _ => None,
        };
        self.refresh_total();
    }

    fn refresh_total(&mut self) {
        self.total_tokens = match (&self.request_tokens, self.settled_tokens) {
            (Some(request), Some(settled)) => match (request.input, request.output) {
                (Some(input), Some(output)) => {
                    Some(settled.saturating_add(input).saturating_add(output))
                }
                _ => None,
            },
            (Some(_), None) => None,
            (None, settled) => settled,
        };
    }
}

impl RequestTokens {
    fn finish_buf(&mut self) {
        let text = std::mem::take(&mut self.buf);

        if !text.trim().is_empty() {
            self.messages.push(Message::Assistant(text));
        }
    }

    fn output(&self) -> Vec<Message> {
        let mut messages = self.messages.clone();

        if !self.buf.trim().is_empty() {
            messages.push(Message::Assistant(self.buf.clone()));
        }

        messages
    }
}

#[derive(Default)]
pub(super) struct ResponseBatch {
    tool_calls: Vec<ToolCall>,
}

impl ResponseBatch {
    pub(super) fn push(&mut self, call: ToolCall) {
        self.tool_calls.push(call);
    }

    pub(super) fn take(&mut self) -> Vec<ToolCall> {
        std::mem::take(&mut self.tool_calls)
    }
}
