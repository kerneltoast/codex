//! Content-free, durable timing for individual Responses attempts.
//!
//! Observe the decoded provider stream before response interceptors. A provider's
//! completion and usage are facts about that attempt even when a later local hook
//! rejects it. Missing usage is deliberately unknown; these records never infer
//! whether an interrupted request was billed.

use crate::responses_metadata::CodexResponsesMetadata;
use crate::responses_metadata::CodexResponsesRequestKind;
use codex_api::ApiError;
use codex_api::ResponseEvent;
use codex_api::SseTelemetry;
use codex_api::TransportError;
use codex_api::WebsocketTelemetry;
use codex_diagnostics::harness::DiagnosticsLog;
use codex_diagnostics::harness::identifier;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrKind;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::TokenUsage;
use codex_response_debug_context::extract_response_debug_context_from_api_error;
use futures::StreamExt;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

mod requests;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(super) struct RequestDiagnostics(Arc<Attempt>);

/// Captured choices and the literal request baseline are distinct when an in-prompt
/// configuration update carries the selected effort. Provider diagnostics retain only
/// its configured identifier and a bounded classification, never endpoint or auth data.
pub(super) struct RequestSettingsDiagnostics<'a> {
    pub(super) model: &'a str,
    pub(super) selected_reasoning_effort: Option<&'a ReasoningEffort>,
    pub(super) request_baseline_reasoning_effort: Option<&'a ReasoningEffort>,
    pub(super) requested_pro_reasoning: Option<bool>,
    pub(super) configured_provider_id: Option<&'a str>,
    pub(super) provider: &'a ModelProviderInfo,
}

struct Attempt {
    log: DiagnosticsLog,
    identity: Value,
    started: Instant,
    counters: Mutex<Counters>,
    stop: CancellationToken,
}

#[derive(Default, serde::Serialize)]
struct Counters {
    prepared_ms: Option<u64>,
    encoded_ms: Option<u64>,
    connection_ready_ms: Option<u64>,
    opened_ms: Option<u64>,
    request_settings: Value,
    provider_timing: Value,
    encoded_request_count: u64,
    encoded_request_bytes: Option<usize>,
    connection_id: Option<String>,
    connection_age_at_request_ms: Option<u64>,
    connection_reused: Option<bool>,
    connect_duration_ms: Option<u64>,
    http_transport_attempt_count: u64,
    wire_event_count: u64,
    wire_event_bytes: u64,
    first_wire_event_ms: Option<u64>,
    last_wire_event_ms: Option<u64>,
    largest_wire_poll_ms: u64,
    event_count: u64,
    first_event_ms: Option<u64>,
    response_created_ms: Option<u64>,
    first_output_item_ms: Option<u64>,
    first_output_delta_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_text_delta_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_text_delta_ms: Option<u64>,
    last_event_ms: Option<u64>,
    largest_event_gap_ms: u64,
    output_items_added: u64,
    output_items_done: u64,
    text_delta_count: u64,
    text_delta_bytes: u64,
    reasoning_delta_count: u64,
    reasoning_delta_bytes: u64,
    tool_input_delta_count: u64,
    tool_input_delta_bytes: u64,
    incomplete_output_items: u64,
    incomplete_output_bytes: u64,
    response_id: Option<String>,
    upstream_request_id: Option<String>,
    observed_usage: Option<TokenUsage>,
    #[serde(skip)]
    terminal: bool,
}

impl Counters {
    // A terminal failure can report usage without repeating the ID announced
    // when the response was created.
    fn observe_response_id(&mut self, raw: Option<&str>) {
        if let Some(id) = raw.filter(|id| !id.is_empty()).and_then(identifier) {
            self.response_id = Some(id);
        }
    }
}

/// Observe the decoded stream before a response interceptor can hold or replace events
pub(super) fn observe_provider(
    mut stream: codex_api::ResponseStream,
    diagnostics: Option<RequestDiagnostics>,
) -> impl futures::Stream<Item = Result<ResponseEvent, ApiError>> + Unpin {
    futures::stream::poll_fn(move |cx| {
        let event = stream.poll_next_unpin(cx);
        if let Some(diagnostics) = &diagnostics {
            match &event {
                Poll::Ready(Some(event)) => {
                    if event.is_err()
                        && let Some(receipt) = stream.meter.receipt()
                        && receipt.kind == codex_api::ReceiptKind::Failed
                    {
                        let mut counters = diagnostics.0.lock();
                        counters.observe_response_id(receipt.response_id.as_deref());
                        counters.observed_usage.clone_from(&receipt.token_usage);
                    }
                    diagnostics.observe(event);
                }
                Poll::Ready(None) => diagnostics.finish("eof_before_terminal"),
                Poll::Pending => {}
            }
        }
        event
    })
}

impl RequestDiagnostics {
    pub(super) fn start(
        log: Option<&DiagnosticsLog>,
        metadata: &CodexResponsesMetadata,
        settings: RequestSettingsDiagnostics<'_>,
        transport: &'static str,
        warmup: bool,
        provider_timing_requested: bool,
    ) -> Option<Self> {
        let log = log?.clone();
        let (kind, compaction) = match metadata.request_kind {
            _ if warmup => ("prewarm", None),
            Some(CodexResponsesRequestKind::Turn) => ("turn", None),
            Some(CodexResponsesRequestKind::Prewarm) => ("prewarm", None),
            Some(CodexResponsesRequestKind::Compaction(metadata)) => ("compaction", Some(metadata)),
            Some(CodexResponsesRequestKind::Memory) => ("memory", None),
            None => ("unknown", None),
        };
        let attempt = Arc::new(Attempt {
            log,
            identity: json!({
                "attempt_id": uuid::Uuid::new_v4().to_string(),
                "thread_id": metadata.thread_id,
                "turn_id": metadata.turn_id,
                "window_id": metadata.window_id,
                "window_number": metadata.window_number,
                "context_window_id": metadata.context_window_id,
                "request_kind": kind,
                "compaction": compaction,
                "model": identifier(settings.model),
                "selected_reasoning_effort": settings.selected_reasoning_effort,
                "request_baseline_reasoning_effort": settings.request_baseline_reasoning_effort,
                "requested_pro_reasoning": settings.requested_pro_reasoning,
                "configured_provider_id": settings.configured_provider_id.and_then(identifier),
                "provider_classification": provider_classification(settings.provider),
                "transport": transport,
                "warmup": warmup,
                "usage_observation": "decoded_provider_events",
                "provider_timing_requested": provider_timing_requested,
            }),
            started: Instant::now(),
            counters: Mutex::new(Counters::default()),
            stop: CancellationToken::new(),
        });
        attempt
            .log
            .record("model_request.started", attempt.identity.clone());
        // The task holds only a weak reference so dropping a request always records
        // its incomplete lifecycle. It never polls or cancels the provider stream.
        let weak = Arc::downgrade(&attempt);
        let stop = attempt.stop.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep(HEARTBEAT_INTERVAL) => {
                        let Some(attempt) = weak.upgrade() else { break };
                        let counters = attempt.lock();
                        if counters.terminal { break; }
                        attempt.snapshot("model_request.waiting", &counters, json!({}));
                    }
                }
            }
        });
        Some(Self(attempt))
    }

    // Standalone transport observations can repeat or arrive after stream completion.
    // Keep each one independently attributable without copying the whole attempt.
    pub(super) fn event(&self, name: &'static str, mut fields: Value) {
        for key in ["attempt_id", "thread_id", "turn_id"] {
            fields[key] = self.0.identity[key].clone();
        }
        fields["elapsed_ms"] = json!(millis(self.0.started.elapsed()));
        self.0.log.record(name, fields);
    }

    pub(super) fn encoded(&self, bytes: usize) {
        let mut counters = self.0.lock();
        counters.encoded_request_count += 1;
        counters.encoded_request_bytes = Some(bytes);
        counters.encoded_ms = Some(millis(self.0.started.elapsed()));
    }

    pub(super) fn prepared(&self, request: &codex_api::ResponsesApiRequest) {
        let baseline_effort = request
            .reasoning
            .as_ref()
            .and_then(|reasoning| reasoning.effort.as_ref());
        // Inspect the formatted request after unsupported updates have been removed.
        // This is the logical request, including any prefix retained by an incremental
        // WebSocket continuation; it does not assert that the provider honored it.
        let configuration_effort = request.input.iter().rev().find_map(|item| match item {
            ResponseItem::ConfigurationUpdate { reasoning } => Some(&reasoning.effort),
            _ => None,
        });
        let effective_effort = configuration_effort.or(baseline_effort);
        let effective_effort_source = if configuration_effort.is_some() {
            "configuration_update"
        } else if baseline_effort.is_some() {
            "reasoning.effort"
        } else {
            "unspecified"
        };
        let mut counters = self.0.lock();
        // Auth recovery can prepare another request before the stream opens.
        // Keep the attempt totals but don't attribute a prior send or socket to it.
        if counters.prepared_ms.is_some() {
            self.0
                .snapshot("model_request.retrying", &counters, json!({}));
            counters.encoded_ms = None;
            counters.encoded_request_bytes = None;
            counters.upstream_request_id = None;
            counters.connection_ready_ms = None;
            counters.connection_id = None;
            counters.connection_age_at_request_ms = None;
            counters.connection_reused = None;
            counters.connect_duration_ms = None;
        }
        counters.prepared_ms = Some(millis(self.0.started.elapsed()));
        counters.request_settings = json!({
            "model": identifier(&request.model),
            "reasoning_effort": baseline_effort,
            "configuration_update_effort": configuration_effort,
            "effective_reasoning_effort": effective_effort,
            "effective_reasoning_effort_source": effective_effort_source,
            "reasoning_mode": request.reasoning.as_ref().and_then(|reasoning| reasoning.mode.as_ref()),
            "service_tier": request.service_tier.as_deref().and_then(identifier),
            "input_item_count": request.input.len(),
        });
    }

    pub(super) fn connection(
        &self,
        id: Option<&str>,
        age: Option<Duration>,
        reused: bool,
        connect_duration: Option<Duration>,
    ) {
        let mut counters = self.0.lock();
        counters.connection_id = id.and_then(identifier);
        counters.connection_age_at_request_ms = age.map(millis);
        counters.connection_reused = Some(reused);
        counters.connect_duration_ms = connect_duration.map(millis);
        counters.connection_ready_ms = Some(millis(self.0.started.elapsed()));
    }

    pub(super) fn opened(&self, upstream_request_id: Option<&str>) {
        let mut counters = self.0.lock();
        counters.upstream_request_id = upstream_request_id.and_then(identifier);
        counters.opened_ms = Some(millis(self.0.started.elapsed()));
    }

    pub(super) fn observe(&self, event: &Result<ResponseEvent, ApiError>) {
        let mut counters = self.0.lock();
        if counters.terminal {
            return;
        }
        let elapsed = millis(self.0.started.elapsed());
        let gap = elapsed.saturating_sub(counters.last_event_ms.unwrap_or(0));
        counters.largest_event_gap_ms = counters.largest_event_gap_ms.max(gap);
        counters.last_event_ms = Some(elapsed);
        counters.first_event_ms.get_or_insert(elapsed);
        counters.event_count += 1;
        match event {
            Ok(ResponseEvent::Created { response_id }) => {
                counters.observe_response_id(response_id.as_deref());
                counters.response_created_ms = Some(elapsed);
            }
            Ok(ResponseEvent::OutputItemAdded(_)) => {
                counters.output_items_added += 1;
                counters.first_output_item_ms.get_or_insert(elapsed);
            }
            Ok(ResponseEvent::OutputItemDone(_)) => {
                counters.output_items_done += 1;
            }
            Ok(ResponseEvent::OutputTextDelta(delta)) => {
                counters.text_delta_count += 1;
                counters.text_delta_bytes += delta.len() as u64;
                if !delta.is_empty() {
                    counters.first_text_delta_ms.get_or_insert(elapsed);
                    counters.last_text_delta_ms = Some(elapsed);
                }
                counters.first_output_delta_ms.get_or_insert(elapsed);
            }
            Ok(ResponseEvent::ReasoningContentDelta { delta, .. })
            | Ok(ResponseEvent::ReasoningSummaryDelta { delta, .. }) => {
                counters.reasoning_delta_count += 1;
                counters.reasoning_delta_bytes += delta.len() as u64;
                counters.first_output_delta_ms.get_or_insert(elapsed);
            }
            Ok(ResponseEvent::ToolCallInputDelta { delta, .. }) => {
                counters.tool_input_delta_count += 1;
                counters.tool_input_delta_bytes += delta.len() as u64;
                counters.first_output_delta_ms.get_or_insert(elapsed);
            }
            Ok(ResponseEvent::Completed {
                response_id,
                token_usage,
                ..
            }) => {
                counters.observe_response_id(Some(response_id));
                counters.observed_usage.clone_from(token_usage);
                self.0.finish(&mut counters, "completed", json!({}));
            }
            Err(error) => {
                observe_api_error(&mut counters, error);
                self.0
                    .finish(&mut counters, "error", api_error_fields(error));
            }
            _ => {}
        }
    }

    pub(super) fn api_error(&self, error: &ApiError) {
        let mut counters = self.0.lock();
        observe_api_error(&mut counters, error);
        self.0
            .finish(&mut counters, "error", api_error_fields(error));
    }

    pub(super) fn opening_error(&self, error: &ApiError, duration: Duration) {
        let mut counters = self.0.lock();
        observe_api_error(&mut counters, error);
        let mut fields = api_error_fields(error);
        fields["connect_duration_ms"] = json!(millis(duration));
        self.0
            .snapshot("model_request.connection_failed", &counters, fields);
    }

    pub(super) fn codex_error(&self, error: &CodexErr) {
        let mut counters = self.0.lock();
        if counters.terminal {
            return;
        }
        if let CodexErrorDetails::ResponseIncomplete(incomplete) = error.details() {
            counters.observe_response_id(incomplete.response_id.as_deref());
            counters.observed_usage.clone_from(&incomplete.token_usage);
            counters.incomplete_output_items = incomplete.partial_output.len() as u64;
            counters.incomplete_output_bytes = encoded_size(&incomplete.partial_output);
        }
        self.0.finish(
            &mut counters,
            "error",
            json!({
                "error_kind": CodexErrKind::from(error),
            }),
        );
    }

    pub(super) fn finish(&self, outcome: &'static str) {
        self.0.finish(&mut self.0.lock(), outcome, json!({}));
    }

    pub(super) fn http_attempt(
        &self,
        attempt: u64,
        status: Option<u16>,
        failed: bool,
        upstream_request_id: Option<&str>,
        duration: Duration,
    ) {
        let upstream_request_id = upstream_request_id.and_then(identifier);
        let fields = json!({
            "transport_attempt": attempt,
            "http_status": status,
            "transport_failed": failed,
            "transport_duration_ms": millis(duration),
            "upstream_request_id": upstream_request_id,
        });
        {
            let mut counters = self.0.lock();
            counters.http_transport_attempt_count += 1;
            counters.upstream_request_id = upstream_request_id;
        }
        self.event("model_request.http_transport_attempt", fields);
    }

    fn wire_event(&self, bytes: usize, duration: Duration) {
        let mut counters = self.0.lock();
        if counters.terminal {
            return;
        }
        let elapsed = millis(self.0.started.elapsed());
        counters.first_wire_event_ms.get_or_insert(elapsed);
        counters.last_wire_event_ms = Some(elapsed);
        counters.wire_event_count += 1;
        counters.wire_event_bytes += bytes as u64;
        counters.largest_wire_poll_ms = counters.largest_wire_poll_ms.max(millis(duration));
    }

    fn wire_receive_failure(&self, duration: Duration) {
        let mut counters = self.0.lock();
        if counters.terminal {
            return;
        }
        counters.largest_wire_poll_ms = counters.largest_wire_poll_ms.max(millis(duration));
        self.0.snapshot(
            "model_request.wire_receive_failure",
            &counters,
            json!({
                "poll_duration_ms": millis(duration),
            }),
        );
    }

    fn provider_timing(&self, text: &str) {
        // These numeric phases are already consumed by the built-in runtime
        // metrics parser. Unknown fields (including identifiers or bodies) are
        // not copied; absence is not a measurement of zero backend time.
        const FIELDS: [&str; 6] = [
            "responses_duration_excl_engine_and_client_tool_time_ms",
            "engine_service_total_ms",
            "engine_iapi_ttft_total_ms",
            "engine_service_ttft_total_ms",
            "engine_iapi_tbt_across_engine_calls_ms",
            "engine_service_tbt_across_engine_calls_ms",
        ];
        if text.len() > 256 * 1024 {
            self.event(
                "model_request.provider_timing_unavailable",
                json!({"reason": "event_size_limit"}),
            );
            return;
        }
        let Ok(event) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let Some(metrics) = event.get("timing_metrics").and_then(Value::as_object) else {
            return;
        };
        let selected = FIELDS
            .into_iter()
            .filter_map(|key| {
                metrics
                    .get(key)
                    .filter(|value| value.is_number())
                    .map(|value| (key.to_owned(), value.clone()))
            })
            .collect::<serde_json::Map<_, _>>();
        if !selected.is_empty() {
            let timing = Value::Object(selected);
            self.0.lock().provider_timing = timing.clone();
            self.event(
                "model_request.provider_timing",
                json!({"provider_timing": timing}),
            );
        }
    }
}

impl WebsocketTelemetry for RequestDiagnostics {
    fn on_ws_request(&self, duration: Duration, error: Option<&ApiError>, connection_reused: bool) {
        let mut fields = error.map(api_error_fields).unwrap_or_else(|| json!({}));
        fields["send_duration_ms"] = json!(millis(duration));
        fields["send_failed"] = json!(error.is_some());
        fields["connection_reused"] = json!(connection_reused);
        fields["connection_id"] = json!(self.0.lock().connection_id);
        self.event("model_request.websocket_send", fields);
    }

    fn on_ws_receive_failure(&self, duration: Duration) {
        self.wire_receive_failure(duration);
    }

    fn on_ws_text_event(&self, text: &str, kind: Option<&str>, duration: Duration) {
        self.wire_event(text.len(), duration);
        if kind == Some("responsesapi.websocket_timing") {
            self.provider_timing(text);
        }
    }
}

impl SseTelemetry for RequestDiagnostics {
    fn on_sse_poll(
        &self,
        result: &Result<
            Option<
                Result<
                    eventsource_stream::Event,
                    eventsource_stream::EventStreamError<TransportError>,
                >,
            >,
            tokio::time::error::Elapsed,
        >,
        duration: Duration,
    ) {
        match result {
            Ok(Some(Ok(event))) => {
                self.wire_event(event.data.len(), duration);
                if event.event == "responsesapi.websocket_timing" {
                    self.provider_timing(&event.data);
                }
            }
            Ok(None) => self.event(
                "model_request.wire_eof",
                json!({"poll_duration_ms": millis(duration)}),
            ),
            _ => self.wire_receive_failure(duration),
        }
    }
}

impl Attempt {
    fn lock(&self) -> std::sync::MutexGuard<'_, Counters> {
        self.counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn finish(&self, counters: &mut Counters, outcome: &'static str, extra: Value) {
        if counters.terminal {
            return;
        }
        counters.terminal = true;
        self.stop.cancel();
        let mut extra = extra;
        extra["outcome"] = json!(outcome);
        self.snapshot("model_request.finished", counters, extra);
    }

    // Heartbeats and terminal records stand alone even if rotation removed the start.
    // Normal stream progress updates only the in-memory counters between snapshots.
    fn snapshot(&self, event: &str, counters: &Counters, extra: Value) {
        let elapsed_ms = millis(self.started.elapsed());
        let mut fields = json!(counters);
        fields["elapsed_ms"] = json!(elapsed_ms);
        fields["provider_timing_available"] = json!(!counters.provider_timing.is_null());
        fields["usage_known"] = json!(counters.observed_usage.is_some());
        fields["last_wire_event_age_ms"] = json!(
            counters
                .last_wire_event_ms
                .map(|last| elapsed_ms.saturating_sub(last))
        );
        fields["last_event_age_ms"] = json!(
            counters
                .last_event_ms
                .map(|last| elapsed_ms.saturating_sub(last))
        );
        fields["largest_event_gap_ms"] = json!(
            counters
                .largest_event_gap_ms
                .max(elapsed_ms.saturating_sub(counters.last_event_ms.unwrap_or(0)))
        );
        if let (Value::Object(snapshot), Value::Object(identity)) = (&mut fields, &self.identity) {
            snapshot.extend(identity.clone());
            if let Value::Object(extra) = extra {
                snapshot.extend(extra);
            }
        }
        self.log.record(event, fields);
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        // Cancellation while connecting, an opened stream that was never delivered,
        // and a dropped consumer must leave a terminal record even without usage.
        self.finish(&mut self.lock(), "dropped_before_terminal", json!({}));
    }
}

fn observe_api_error(counters: &mut Counters, error: &ApiError) {
    if let Some(id) = extract_response_debug_context_from_api_error(error).request_id {
        counters.upstream_request_id = identifier(&id);
    }
    if let ApiError::ResponseIncomplete(incomplete) = error {
        counters.observe_response_id(incomplete.response_id.as_deref());
        counters.observed_usage.clone_from(&incomplete.token_usage);
        counters.incomplete_output_items = incomplete.partial_output.len() as u64;
        counters.incomplete_output_bytes = encoded_size(&incomplete.partial_output);
    }
}

fn api_error_fields(error: &ApiError) -> Value {
    // Classifications are fixed labels; never copy an arbitrary provider message
    let kind = match error {
        ApiError::Stream(message) | ApiError::Retryable { message, .. }
            if message.contains("websocket connection limit reached") =>
        {
            "websocket_connection_lifetime_limit"
        }
        ApiError::Stream(message) if message.contains("idle") || message.contains("timed out") => {
            "stream_timeout"
        }
        ApiError::Transport(_) => "transport",
        ApiError::Api { .. } => "api",
        ApiError::Stream(_) => "stream",
        ApiError::WebsocketMessageTooLarge => "websocket_message_too_large",
        ApiError::ResponseIncomplete(_) => "response_incomplete",
        ApiError::ContentFilter => "content_filter",
        ApiError::ContextWindowExceeded => "context_window_exceeded",
        ApiError::QuotaExceeded => "quota_exceeded",
        ApiError::SpendLimitExceeded(_) => "spend_limit_exceeded",
        ApiError::UsageNotIncluded => "usage_not_included",
        ApiError::SessionBudgetExceeded => "session_budget_exceeded",
        ApiError::Retryable { .. } => "retryable",
        ApiError::RateLimitExceeded { .. } | ApiError::RateLimit(_) => "rate_limit",
        ApiError::InvalidRequest { .. } => "invalid_request",
        ApiError::AccessProgramNotEnabled { .. } => "access_program_not_enabled",
        ApiError::StrongSessionRequired { .. } => "strong_session_required",
        ApiError::InvalidAudioInput { .. } => "invalid_audio_input",
        ApiError::ModelNotFound { .. } => "model_not_found",
        ApiError::InvalidPrompt { .. } => "invalid_prompt",
        ApiError::InferenceHookDenied { .. } => "inference_hook_denied",
        ApiError::ContentPolicyViolation { .. } => "content_policy_violation",
        ApiError::CyberPolicy { .. } => "cyber_policy",
        ApiError::BioPolicy { .. } => "bio_policy",
        ApiError::MisalignmentPolicyViolation { .. } => "misalignment_policy_violation",
        ApiError::FlexUnavailable => "flex_unavailable",
        ApiError::PolicyCapacityUnavailable { .. } => "policy_capacity_unavailable",
        ApiError::ServerOverloaded { .. } => "server_overloaded",
    };
    let status = match error {
        ApiError::Api { status, .. }
        | ApiError::Transport(codex_api::TransportError::Http { status, .. }) => {
            Some(status.as_u16())
        }
        _ => None,
    };
    json!({ "error_kind": kind, "http_status": status })
}

fn provider_classification(provider: &ModelProviderInfo) -> &'static str {
    if provider.is_openai() {
        "openai"
    } else if provider.is_amazon_bedrock_runtime() {
        "amazon_bedrock_runtime"
    } else if provider.is_amazon_bedrock() {
        "amazon_bedrock"
    } else if provider.is_gcp() {
        "gcp"
    } else {
        "custom"
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn encoded_size(value: &impl serde::Serialize) -> u64 {
    #[derive(Default)]
    struct Count(u64);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len() as u64);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count::default();
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}
