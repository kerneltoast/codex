//! Keep provider usage independent of output delivery and interception

use super::ResponseEvent;
use super::ResponsesEventError;
use super::ResponsesStreamEvent;
use super::process_responses_event;
use super::response_usage;
use super::response_usage_metadata;
use crate::ApiError;
use codex_protocol::ResponseUsageMetadata;
use codex_protocol::protocol::TokenUsage;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceiptKind {
    Completed,
    Interrupted,
    Incomplete,
    Failed,
}

impl ReceiptKind {
    /// An interrupted response can report usage and yield a completion to
    /// continue the turn. It doesn't confirm delivery of attachments.
    pub fn delivery_kind(self) -> Self {
        match self {
            Self::Interrupted => Self::Completed,
            kind => kind,
        }
    }
}

#[derive(Debug)]
pub struct ResponseReceipt {
    pub kind: ReceiptKind,
    pub response_id: Option<String>,
    pub token_usage: Option<TokenUsage>,
    pub usage_metadata: Option<ResponseUsageMetadata>,
}

type Report = Option<Arc<ResponseReceipt>>;

/// The decoder can finish before the consumer gets to the terminal event. Keep
/// only the receipt, not a second copy of the output or the error.
#[derive(Clone, Default)]
pub struct ResponseMeter(Option<watch::Receiver<Report>>);

impl ResponseMeter {
    pub fn receipt(&self) -> Report {
        self.0.as_ref()?.borrow().clone()
    }

    /// Wait for an outstanding decode or for its producer to exit
    pub async fn finish(&self) -> Report {
        let mut reports = self.0.clone()?;
        if reports.borrow().is_none() {
            let _ = reports.changed().await;
        }
        reports.borrow().clone()
    }
}

pub(crate) struct ReceiptPublisher {
    reports: watch::Sender<Report>,
    initial_model: Option<String>,
}

impl ReceiptPublisher {
    pub(crate) fn new(initial_model: Option<String>) -> (Self, ResponseMeter) {
        let (reports, rx) = watch::channel(None);
        (
            Self {
                reports,
                initial_model,
            },
            ResponseMeter(Some(rx)),
        )
    }

    // A terminal frame can also advertise metadata. Publish the receipt before
    // sending even the first notification, since a full output channel can
    // block that send until cancellation.
    pub(crate) fn decode(
        &self,
        event: ResponsesStreamEvent,
        model: Option<&str>,
    ) -> Result<Option<ResponseEvent>, ResponsesEventError> {
        let failed = match event.kind() {
            "response.failed" => event.response.as_ref(),
            "response.incomplete" => event.response.as_ref().filter(|response| {
                response
                    .get("incomplete_details")
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str)
                    == Some("content_filter")
            }),
            _ => None,
        }
        .and_then(failed_receipt);
        let interrupted = event.kind() == "response.incomplete";
        let decoded = process_responses_event(event);
        let mut receipt = match &decoded {
            Ok(Some(ResponseEvent::Completed {
                response_id,
                token_usage,
                usage_metadata,
                ..
            })) => ResponseReceipt {
                kind: if interrupted {
                    ReceiptKind::Interrupted
                } else {
                    ReceiptKind::Completed
                },
                response_id: Some(response_id.clone()),
                token_usage: token_usage.clone(),
                usage_metadata: usage_metadata.clone(),
            },
            Err(ResponsesEventError::Api(ApiError::ResponseIncomplete(error))) => ResponseReceipt {
                kind: ReceiptKind::Incomplete,
                response_id: error.response_id.clone(),
                token_usage: error.token_usage.clone(),
                usage_metadata: error.usage_metadata.clone(),
            },
            _ => match failed {
                Some(receipt) => receipt,
                None => return decoded,
            },
        };
        if let Some(model) = model
            .or(self.initial_model.as_deref())
            .filter(|model| !model.is_empty())
        {
            receipt
                .usage_metadata
                .get_or_insert_default()
                .response_model
                .get_or_insert_with(|| model.to_owned());
        }

        // A response awaiting an interrupt acknowledgement may have already
        // completed. A cleanup failure can't replace that completion.
        self.reports.send_if_modified(|slot| {
            if slot.is_some() {
                return false;
            }
            *slot = Some(Arc::new(receipt));
            true
        });
        decoded
    }
}

fn failed_receipt(response: &Value) -> Option<ResponseReceipt> {
    let usage = response_usage(response)?;
    // A failure can include optional usage outside the error itself. Ignore
    // invalid counts rather than record a negative cost.
    if usage.input_tokens < 0
        || usage.output_tokens < 0
        || usage.cached_input_tokens < 0
        || usage.cache_write_input_tokens < 0
        || usage
            .cached_input_tokens
            .checked_add(usage.cache_write_input_tokens)?
            > usage.input_tokens
        || !(0..=usage.output_tokens).contains(&usage.reasoning_output_tokens)
        || usage.input_tokens.checked_add(usage.output_tokens)? > usage.total_tokens
    {
        return None;
    }
    Some(ResponseReceipt {
        kind: ReceiptKind::Failed,
        response_id: response
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        token_usage: Some(usage),
        usage_metadata: Some(response_usage_metadata(response)),
    })
}
