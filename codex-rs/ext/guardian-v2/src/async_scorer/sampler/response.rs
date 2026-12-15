//! Owns an in-flight classifier stream and its exclusive transport lease.
//! Normal completion reuses the lease. Dropped work delegates interruption and
//! bounded draining to the transport, which confirms whether the socket is reusable.
//! Cancellation before dispatch also returns the unused socket to the pool.
//! The lease bounds cleanup tasks with the same permits as active classifications.

use std::sync::Arc;
use std::time::Duration;

use super::ClassifierUsage;
use codex_api::ApiError;
use codex_api::ReceiptKind;
use codex_api::ResponseEvent;
use codex_api::ResponseInterrupt;
use codex_api::ResponseReceipt;
use codex_api::ResponseStream;
use codex_extension_api::ExtensionMetrics;

use super::connection_pool::ConnectionLease;
use super::execution::record_token_usage;

pub(super) struct PendingResponse {
    response: Option<(ResponseStream, ConnectionLease)>,
    metrics: Option<Arc<dyn ExtensionMetrics>>,
    usage: Option<Arc<ClassifierUsage>>,
}

impl PendingResponse {
    pub(super) fn new(
        stream: ResponseStream,
        lease: ConnectionLease,
        metrics: Option<Arc<dyn ExtensionMetrics>>,
        usage: Option<Arc<ClassifierUsage>>,
    ) -> Self {
        Self {
            response: Some((stream, lease)),
            metrics,
            usage,
        }
    }

    pub(super) async fn next(&mut self) -> Option<Result<ResponseEvent, ApiError>> {
        let stream = &mut self.response.as_mut()?.0;
        let event = stream.rx_event.recv().await?;
        if matches!(event, Ok(ResponseEvent::Completed { .. }) | Err(_))
            && let Some(receipt) = stream.meter.receipt()
        {
            record_terminal_usage(self.metrics.take().as_deref(), self.usage.take(), &receipt);
        }
        Some(event)
    }

    pub(super) async fn reuse(mut self) {
        if let Some((_, lease)) = self.response.take() {
            lease.reuse().await;
        }
    }
}

impl Drop for PendingResponse {
    fn drop(&mut self) {
        let Some((mut stream, lease)) = self.response.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // Interrupt before scheduling cleanup so the transport can skip
        // undispatched work even if the cleanup task hasn't started yet.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        if let Some(interrupt) = stream.interrupt.take() {
            let _ = interrupt.send(ResponseInterrupt::Cancel { deadline });
        } else {
            // HTTP has no interrupt handshake. Drain only buffered events.
            stream.rx_event.close();
        }
        let metrics = self.metrics.take();
        let usage = self.usage.take();
        runtime.spawn(async move {
            while let Some(event) = stream.rx_event.recv().await {
                if matches!(event, Ok(ResponseEvent::Completed { .. }) | Err(_)) {
                    break;
                }
            }
            // Closing a full queue can discard a terminal event after the
            // decoder has read the usage. Share the interrupt deadline and take
            // only the work that next() hasn't already accounted for.
            if (metrics.is_some() || usage.is_some())
                && let Ok(Some(receipt)) =
                    tokio::time::timeout_at(deadline, stream.meter.finish()).await
            {
                record_terminal_usage(metrics.as_deref(), usage, &receipt);
            }
            // The transport retires failed streams before reporting an error. Clean EOF
            // also leaves an unused socket reusable when cancellation preceded dispatch.
            lease.reuse().await;
        });
    }
}

fn record_terminal_usage(
    metrics: Option<&dyn ExtensionMetrics>,
    recorder: Option<Arc<ClassifierUsage>>,
    receipt: &ResponseReceipt,
) {
    let incomplete_error = receipt.kind.delivery_kind() != ReceiptKind::Completed;
    if !incomplete_error {
        record_token_usage(metrics, receipt.token_usage.as_ref());
    }
    if let (Some(classifier), Some(response_id), Some(usage)) = (
        recorder,
        receipt.response_id.as_ref(),
        receipt.token_usage.as_ref(),
    ) {
        // The classifier's receiver keeps thread shutdown waiting for the write
        // without delaying the review decision.
        let response_id = response_id.clone();
        let usage = usage.clone();
        let attribution = codex_protocol::protocol::GuardianResponseAttribution {
            parent_turn_id: classifier.parent_turn_id.clone(),
            model: super::MODEL.to_owned(),
            incomplete_error,
        };
        tokio::spawn(async move {
            classifier
                .thread
                .record_guardian_usage(attribution, response_id, usage)
                .await;
        });
    }
}
