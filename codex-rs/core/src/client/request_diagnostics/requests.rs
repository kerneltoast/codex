//! Record setup failures as well as attempts that return a provider stream

use super::RequestDiagnostics;
use super::RequestSettingsDiagnostics;
use crate::client::ModelClient;
use crate::client::ModelClientSession;
use crate::client::OpenedModelResponse;
use crate::client::ResponsesHttpExecutor;
use crate::client::ResponsesTurnState;
use crate::client::SamplingOptions;
use crate::client::WebsocketStreamOutcome;
use crate::client_common::Prompt;
use crate::responses_metadata::CodexResponsesMetadata;
use async_channel::Sender;
use codex_diagnostics::harness::DiagnosticsLog;
use codex_login::AuthOwner;
use codex_otel::SessionTelemetry;
use codex_protocol::error::Result;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::protocol::Event as ProtocolEvent;
use codex_protocol::protocol::W3cTraceContext;
use codex_rollout_trace::InferenceTraceContext;
use std::sync::Arc;

impl RequestDiagnostics {
    fn attach(self, opened: &mut OpenedModelResponse) {
        self.opened(opened.stream.upstream_request_id.as_deref());
        opened.tracking.diagnostics = Some(self);
    }
}

impl ModelClient {
    pub fn with_harness_diagnostics(mut self, codex_home: impl AsRef<std::path::Path>) -> Self {
        self.harness_diagnostics = Some(DiagnosticsLog::new(codex_home));
        self
    }

    pub(in crate::client) fn include_responses_timing_metrics(&self) -> bool {
        self.state.include_timing_metrics
            || (self.harness_diagnostics.is_some() && self.state.provider.info().is_openai())
    }

    pub(in crate::client) fn diagnostic_settings<'a>(
        &'a self,
        model_info: &'a ModelInfo,
        sampling: &'a SamplingOptions,
    ) -> RequestSettingsDiagnostics<'a> {
        RequestSettingsDiagnostics {
            model: &model_info.slug,
            selected_reasoning_effort: sampling.selected_reasoning_effort.as_ref(),
            request_baseline_reasoning_effort: sampling.reasoning_effort.as_ref(),
            requested_pro_reasoning: self.requested_pro_reasoning,
            configured_provider_id: self.configured_provider_id.as_deref(),
            provider: self.state.provider.info(),
        }
    }
}

impl ResponsesHttpExecutor<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn stream_responses_http(
        &self,
        turn_state: &mut ResponsesTurnState,
        expected_auth_owner: Option<AuthOwner>,
        event_sender: Option<&Sender<ProtocolEvent>>,
        prompt: &Arc<Prompt>,
        model_info: &ModelInfo,
        session_telemetry: &SessionTelemetry,
        sampling: SamplingOptions,
        responses_metadata: &CodexResponsesMetadata,
        inference_trace: &InferenceTraceContext,
    ) -> Result<OpenedModelResponse> {
        let diagnostics = RequestDiagnostics::start(
            self.client.harness_diagnostics.as_ref(),
            responses_metadata,
            self.client.diagnostic_settings(model_info, &sampling),
            "responses_http",
            false,
            false,
        );
        let mut result = self
            .stream_responses_http_inner(
                turn_state,
                expected_auth_owner,
                event_sender,
                prompt,
                model_info,
                session_telemetry,
                sampling,
                responses_metadata,
                inference_trace,
                diagnostics.as_ref(),
            )
            .await;
        if let Some(diagnostics) = diagnostics {
            match &mut result {
                Ok(opened) => diagnostics.attach(opened),
                Err(error) => diagnostics.codex_error(error),
            }
        }
        result
    }
}

impl ModelClientSession {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::client) async fn stream_responses_websocket(
        &mut self,
        prompt: &Arc<Prompt>,
        model_info: &ModelInfo,
        session_telemetry: &SessionTelemetry,
        sampling: SamplingOptions,
        responses_metadata: &CodexResponsesMetadata,
        warmup: bool,
        request_trace: Option<W3cTraceContext>,
        inference_trace: &InferenceTraceContext,
    ) -> Result<WebsocketStreamOutcome> {
        let diagnostics = RequestDiagnostics::start(
            self.client.harness_diagnostics.as_ref(),
            responses_metadata,
            self.client.diagnostic_settings(model_info, &sampling),
            "responses_websocket",
            warmup,
            self.client.include_responses_timing_metrics(),
        );
        let mut result = self
            .stream_responses_websocket_inner(
                prompt,
                model_info,
                session_telemetry,
                sampling,
                responses_metadata,
                warmup,
                request_trace,
                inference_trace,
                diagnostics.as_ref(),
            )
            .await;
        if let Some(diagnostics) = diagnostics {
            match &mut result {
                Ok(WebsocketStreamOutcome::Stream(opened)) => diagnostics.attach(opened),
                Ok(WebsocketStreamOutcome::FallbackToHttp) => {
                    diagnostics.finish(if warmup {
                        "prewarm_not_sent"
                    } else {
                        "fallback_to_http"
                    });
                }
                Err(error) => diagnostics.codex_error(error),
            }
        }
        result
    }
}
