//! Settle each request's API usage before delivery can discard a terminal event

use super::ResponseDelivery;
use super::Settlement;
use crate::api_cost::ApiCostRequest;
use crate::client::response_tracking::Dispatch;
use crate::client_common::SamplingOutput;
use crate::client_common::sampling_output;
use codex_api::ApiError;
use codex_api::ReceiptKind;
use codex_api::ResponseEvent;
use codex_api::ResponseMeter;
use codex_api::ResponseReceipt;
use codex_protocol::ApiResponseCost;
use codex_protocol::ResponseUsageMetadata;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::protocol::TokenUsage;
use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use std::sync::Arc;
use std::sync::OnceLock;
use tokio::sync::oneshot;

fn is_usage_rejection(error: &CodexErr) -> bool {
    matches!(
        error.details(),
        CodexErrorDetails::UsageLimitReached(_)
            | CodexErrorDetails::GatewaySpendLimitExceeded { .. }
            | CodexErrorDetails::QuotaExceeded
            | CodexErrorDetails::APISpendLimitExceeded(_)
            | CodexErrorDetails::UsageNotIncluded
    ) || matches!(error.details(), CodexErrorDetails::RetryLimit(err)
        if err.status == http::StatusCode::TOO_MANY_REQUESTS)
}

enum ProviderOutcome {
    Rejected,
    Unreported,
    Receipt(Shared<BoxFuture<'static, ()>>),
}

async fn post_usage(
    settlement: Option<&Settlement>,
    id: &str,
    usage: Option<&TokenUsage>,
    cost: ApiResponseCost,
    incomplete: bool,
) {
    if let Some((session, turn)) = settlement {
        session
            .record_response_token_usage(
                turn,
                /*sampling_settings*/ None,
                id,
                usage,
                Some(cost),
                incomplete,
            )
            .await;
    }
}

async fn post_receipt(
    settlement: Option<&Settlement>,
    request: &ApiCostRequest,
    id: &str,
    receipt: &ResponseReceipt,
) {
    let usage = receipt.token_usage.as_ref();
    post_usage(
        settlement,
        receipt.response_id.as_deref().unwrap_or(id),
        usage,
        request.estimate(usage, receipt.usage_metadata.as_ref()),
        receipt.kind.delivery_kind() != ReceiptKind::Completed,
    )
    .await;
}

#[derive(Default)]
pub(super) struct ApiUsage {
    upload: Option<oneshot::Receiver<()>>,
    intercepted: Option<Arc<OnceLock<ProviderOutcome>>>,
    meter: ResponseMeter,
    request: Option<ApiCostRequest>,
    tracking_id: String,
    recorded: bool,
    may_have_run: bool,
}

impl ApiUsage {
    fn delivered_cost(
        &self,
        id: Option<&str>,
        usage: Option<&TokenUsage>,
        metadata: Option<&ResponseUsageMetadata>,
        kind: ReceiptKind,
    ) -> Option<ApiResponseCost> {
        let request = self.request.as_ref()?;
        let Some(receipt) = self.meter.receipt() else {
            return self
                .intercepted
                .is_none()
                .then(|| request.estimate(usage, metadata));
        };
        let raw = receipt.usage_metadata.as_ref();
        if self.intercepted.is_some() {
            // An extension can synthesize a completion or replace a ServerModel
            // event. Price only the provider's own usage, using the response
            // headers if the event omits the model.
            if !self.recorded
                || receipt.response_id.as_deref() != id
                || receipt.kind.delivery_kind() != kind
                || receipt.token_usage.as_ref() != usage
                || metadata.and_then(|m| m.service_tier.as_ref())
                    != raw.and_then(|m| m.service_tier.as_ref())
                || metadata.and_then(|m| m.metadata.as_ref())
                    != raw.and_then(|m| m.metadata.as_ref())
                || metadata
                    .and_then(|m| m.response_model.as_ref())
                    .is_some_and(|m| Some(m) != raw.and_then(|r| r.response_model.as_ref()))
            {
                return None;
            }
        }
        Some(request.estimate(usage, raw))
    }
}

impl ResponseDelivery {
    pub(super) fn owns_api_usage(&self) -> bool {
        self.settlement.is_some()
            && (self.api_usage.request.is_some() || self.api_usage.intercepted.is_some())
    }

    pub(in crate::client) fn with_api_cost(mut self, request: Option<ApiCostRequest>) -> Self {
        if request.is_some() {
            self.api_usage.request = request;
            self.api_usage.tracking_id = format!("unreported-api-{}", uuid::Uuid::new_v4());
        }
        self
    }

    pub(in crate::client) fn track_dispatch(&mut self, dispatch: Dispatch, meter: ResponseMeter) {
        self.api_usage.meter = meter;
        match dispatch {
            Dispatch::Direct => {}
            Dispatch::WebSocket(upload) => self.api_usage.upload = Some(upload),
            // A rejection of the GET doesn't settle the POST that led to it
            Dispatch::RedirectedGet => self.api_usage.may_have_run = true,
        }
    }

    // An interceptor can replace or consume the terminal event. Start saving
    // the receipt first and keep another handle to the same write. Dropping the
    // stream mustn't cancel it between updating the session and appending the
    // receipt.
    pub(in crate::client) fn settle_before_interception(
        &mut self,
        stream: codex_extension_api::ModelResponseStream,
    ) -> codex_extension_api::ModelResponseStream {
        let Some(request) = self.api_usage.request.clone() else {
            return stream;
        };
        let meter = self.api_usage.meter.clone();
        let mut target = Some((
            self.settlement.clone(),
            request,
            self.api_usage.tracking_id.clone(),
        ));
        let outcome = Arc::new(OnceLock::new());
        self.api_usage.intercepted = Some(Arc::clone(&outcome));
        let mut started = self.api_usage.may_have_run;
        stream
            .then(move |event| {
                let terminal = match &event {
                    Ok(ResponseEvent::Completed { .. }) | Err(_) => true,
                    Ok(item) => {
                        started |= !matches!(sampling_output(item), SamplingOutput::Status);
                        false
                    }
                };
                let mut posted = None;
                if terminal && let Some((settlement, request, id)) = target.take() {
                    let result = if let Some(receipt) = meter.receipt() {
                        let write = async move {
                            post_receipt(settlement.as_ref(), &request, &id, &receipt).await;
                        }
                        .boxed()
                        .shared();
                        posted = Some(write.clone());
                        ProviderOutcome::Receipt(write)
                    } else if !started
                        && event.as_ref().is_err_and(|err| {
                            matches!(
                                err,
                                ApiError::QuotaExceeded
                                    | ApiError::SpendLimitExceeded(_)
                                    | ApiError::UsageNotIncluded
                            ) || crate::client::api_error_http_status(err) == Some(429)
                        })
                    {
                        ProviderOutcome::Rejected
                    } else {
                        ProviderOutcome::Unreported
                    };
                    let _ = outcome.set(result);
                }
                async move {
                    if let Some(write) = posted {
                        write.await;
                    }
                    event
                }
            })
            .boxed()
    }

    async fn finish_interception(&mut self) {
        match self
            .api_usage
            .intercepted
            .as_deref()
            .and_then(OnceLock::get)
        {
            Some(ProviderOutcome::Receipt(write)) => {
                write.clone().await;
                self.api_usage.recorded = true;
            }
            Some(ProviderOutcome::Rejected) => self.api_usage.request = None,
            Some(ProviderOutcome::Unreported) | None => {}
        }
    }

    pub(in crate::client) fn observe_api_output(
        &mut self,
        event: &Result<ResponseEvent, ApiError>,
    ) {
        let state = &mut self.api_usage;
        if !state.may_have_run
            && state.request.is_some()
            && let Ok(item) = event
        {
            state.may_have_run = !matches!(sampling_output(item), SamplingOutput::Status);
        }
    }

    pub(in crate::client) async fn record_terminal_api_usage(
        &mut self,
        event: &mut Result<ResponseEvent, ApiError>,
    ) {
        let (response_id, usage, metadata, incomplete) = match event {
            Ok(ResponseEvent::Completed {
                response_id,
                token_usage,
                usage_metadata,
                ..
            }) => (
                Some(response_id.as_str()),
                token_usage.as_ref(),
                usage_metadata,
                false,
            ),
            Err(ApiError::ResponseIncomplete(error)) => (
                error.response_id.as_deref(),
                error.token_usage.as_ref(),
                &mut error.usage_metadata,
                true,
            ),
            _ => return,
        };
        if self.api_usage.intercepted.is_some() {
            self.finish_interception().await;
        }
        let kind = if incomplete {
            ReceiptKind::Incomplete
        } else {
            ReceiptKind::Completed
        };
        let cost = self
            .api_usage
            .delivered_cost(response_id, usage, metadata.as_ref(), kind);
        if cost.is_some() || metadata.is_some() {
            // Never accept a provider's claim to have computed our local estimate
            metadata.get_or_insert_default().api_cost = cost;
        }
        if self.api_usage.intercepted.is_some() {
            return;
        }
        if let Some(cost) = metadata.as_ref().and_then(|m| m.api_cost.clone()) {
            post_usage(
                self.settlement.as_ref(),
                response_id.unwrap_or(&self.api_usage.tracking_id),
                usage,
                cost,
                incomplete,
            )
            .await;
        }
        self.api_usage.recorded = true;
    }

    pub(in crate::client) async fn settle_api_error(&mut self, error: &CodexErr) {
        // An interceptor can fail before polling the provider. Don't infer
        // anything from that error about the provider's response.
        if self
            .api_usage
            .intercepted
            .as_deref()
            .is_some_and(|o| o.get().is_none())
        {
            return;
        }
        if self.api_usage.intercepted.is_none()
            && !self.api_usage.may_have_run
            && self.api_usage.meter.receipt().is_none()
            && is_usage_rejection(error)
        {
            self.api_usage.request = None;
            return;
        }
        self.finish_api_usage(/*stream_dropped*/ false).await;
    }

    pub(in crate::client) async fn settle_missing_api_usage(&mut self) {
        self.finish_api_usage(/*stream_dropped*/ true).await;
    }

    async fn finish_api_usage(&mut self, stream_dropped: bool) {
        if self.api_usage.recorded {
            return;
        }
        self.finish_interception().await;
        let Some(request) = &self.api_usage.request else {
            return;
        };
        if self.api_usage.recorded {
            self.notify_api_cost().await;
            return;
        }
        // The driver can reject an oversized request locally or lose its
        // receiver before sending. Only a possible write needs a receipt.
        if let Some(sent) = self.api_usage.upload.take()
            && sent.await.is_err()
        {
            self.api_usage.request = None;
            return;
        }
        // Cancellation can overtake a queued terminal event. Release the
        // receiver before waiting for the decoder. Use the interrupt
        // handshake's one-second limit in case an extension kept a reader
        // alive.
        let meter = &self.api_usage.meter;
        let receipt = if stream_dropped {
            tokio::time::timeout(std::time::Duration::from_secs(1), meter.finish())
                .await
                .unwrap_or_else(|_| meter.receipt())
        } else {
            meter.receipt()
        };
        if let Some(receipt) = receipt {
            post_receipt(
                self.settlement.as_ref(),
                request,
                &self.api_usage.tracking_id,
                &receipt,
            )
            .await;
            self.notify_api_cost().await;
        } else {
            self.record_missing_api_usage(request, &self.api_usage.tracking_id)
                .await;
        }
        self.api_usage.recorded = true;
    }

    pub(in crate::client) async fn settle_undelivered_api_usage(&mut self) {
        if self.api_usage.recorded && self.api_usage.request.is_some() {
            self.notify_api_cost().await;
        } else {
            self.settle_missing_api_usage().await;
        }
    }

    pub(in crate::client) async fn record_missing_api_usage(
        &self,
        request: &ApiCostRequest,
        tracking_id: &str,
    ) {
        let mut cost = request.estimate(None, None);
        cost.unavailable_reason = Some("final response usage unavailable".to_owned());
        post_usage(self.settlement.as_ref(), tracking_id, None, cost, false).await;
        self.notify_api_cost().await;
    }

    async fn notify_api_cost(&self) {
        if let Some((session, turn)) = &self.settlement {
            session.send_token_count_event(turn).await;
        }
    }
}
