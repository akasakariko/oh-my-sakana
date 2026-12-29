//! Explicit, one-shot TUI side questions. There is deliberately no
//! Submitter, Session, tool registry, workspace or transcript reader here.
use std::{future::Future, pin::Pin, time::Duration};

use crate::client::{http::Client, message::Message, LlmStreamHandler};
use tokio_util::sync::CancellationToken;

/// A coarse snapshot of the visible chat. The type cannot carry free-form
/// history, a filename, tool output, reasoning, attachments or credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisibleActivity {
    UserMessage,
    AssistantMessage,
    ReadCompleted,
    SearchCompleted,
    EditCompleted,
    ToolCompleted,
}

impl VisibleActivity {
    fn label(self) -> &'static str {
        match self {
            Self::UserMessage => "user message",
            Self::AssistantMessage => "assistant message",
            Self::ReadCompleted => "file read completed",
            Self::SearchCompleted => "search completed",
            Self::EditCompleted => "edit completed",
            Self::ToolCompleted => "tool completed",
        }
    }
}

pub const MAX_ACTIVITIES: usize = 12;
pub const MAX_QUESTION_BYTES: usize = 4096;
const MAX_ANSWER_BYTES: usize = 16 * 1024;

pub type SideRequest = Pin<Box<dyn Future<Output = SideAnswer> + Send>>;

/// Only displayable text and this request's own provider-reported usage.
/// Do not invent usage if the endpoint does not report it.
pub struct SideAnswer {
    pub text: String,
    pub usage: (Option<u64>, Option<u64>),
}

impl SideAnswer {
    fn note(text: &str) -> Self {
        Self {
            text: text.into(),
            usage: (None, None),
        }
    }
}

struct Observer<'a> {
    usage: &'a mut (Option<u64>, Option<u64>),
    received: usize,
    unexpected_output: &'a mut bool,
    cancel: CancellationToken,
}

impl LlmStreamHandler for Observer<'_> {
    fn on_usage_update(&mut self, input: Option<u64>, output: Option<u64>) {
        if let Some(n) = input {
            self.usage.0 = Some(n);
        }
        if let Some(n) = output {
            self.usage.1 = Some(n);
        }
    }

    fn on_message_delta(&mut self, delta: &str) -> anyhow::Result<()> {
        self.received = self.received.saturating_add(delta.len());
        if self.received > MAX_ANSWER_BYTES {
            self.cancel.cancel();
        }
        Ok(())
    }

    fn on_response_output_kind(&mut self, kind: Option<&str>) {
        if !matches!(kind, Some("message" | "reasoning")) {
            *self.unexpected_output = true;
        }
    }

    fn on_arguments_delta(&mut self, _: &str) {
        self.cancel.cancel();
    }

    fn on_web_search_call(
        &mut self,
        _: &str,
        _: u32,
        _: &str,
        _: Option<&serde_json::Value>,
    ) -> anyhow::Result<()> {
        self.cancel.cancel();
        Ok(())
    }
}

pub(super) async fn ask(
    client: Option<Client>,
    question: String,
    activity: Vec<VisibleActivity>,
) -> SideAnswer {
    let Some(client) = client else {
        return SideAnswer::note("No provider selected for this conversation.");
    };
    let question = question.trim();
    if question.is_empty() || question.len() > MAX_QUESTION_BYTES {
        return SideAnswer::note("Enter a question of 1 to 4096 bytes.");
    }
    let start = activity.len().saturating_sub(MAX_ACTIVITIES);
    let labels = activity[start..]
        .iter()
        .map(|v| v.label())
        .collect::<Vec<_>>()
        .join(", ");
    // Neither session system prompts nor opaque prepared Responses items are
    // replayed. The user's explicitly typed question is the only free text.
    let messages = [
        Message::system(format!("Answer this independent side question in plain text. No tools are available. You cannot see the actual chat text or file contents. If details are missing, say so. Recent visible activity (categories only): [{labels}].")),
        Message::user(question),
    ];
    read_only_once(client, &messages, false)
        .await
        .unwrap_or_else(|note| note)
}

pub(super) async fn read_only_once(
    client: Client,
    messages: &[Message],
    reject_raw_tools: bool,
) -> Result<SideAnswer, SideAnswer> {
    let cancel = CancellationToken::new();
    let mut usage = (None, None);
    let mut unexpected_output = false;
    let handler = Observer {
        usage: &mut usage,
        received: 0,
        unexpected_output: &mut unexpected_output,
        cancel: cancel.clone(),
    };
    let response = tokio::time::timeout(
        Duration::from_secs(90),
        client.stream(messages, &[], handler, &cancel),
    )
    .await;
    let Ok(Ok(reply)) = response else {
        // Provider errors may themselves contain request data: never display them.
        return Err(SideAnswer {
            text: "The side request did not finish. The main turn is unaffected.".into(),
            usage,
        });
    };
    let msg = reply.message();
    let text = match msg.content.as_deref().map(str::trim) {
        Some(text)
            if !cancel.is_cancelled()
                && (!reject_raw_tools || !unexpected_output)
                && !text.is_empty()
                && text.len() <= MAX_ANSWER_BYTES
                && msg.tool_calls.as_ref().is_none_or(Vec::is_empty)
                && (!reject_raw_tools
                    || msg.response_items.iter().all(|item| {
                        matches!(
                            item.get("type").and_then(serde_json::Value::as_str),
                            Some("message" | "reasoning")
                        )
                    })) =>
        {
            text
        }
        _ => {
            return Err(SideAnswer {
                text: "No text-only side answer was returned.".into(),
                usage,
            })
        }
    };
    Ok(SideAnswer {
        text: text.into(),
        usage,
    })
}
