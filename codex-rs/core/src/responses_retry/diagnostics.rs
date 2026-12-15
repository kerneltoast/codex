//! Records retry decisions and interrupted waits without changing retry policy

use super::ResponsesStreamRequest;
use super::ResponsesStreamRetryState;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_diagnostics::harness::DiagnosticsLog;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrKind;
use serde_json::Value;
use serde_json::json;
use std::time::Duration;

pub(super) struct RetryDiagnostics {
    log: DiagnosticsLog,
    fields: Value,
    started: std::time::Instant,
    wait_started: Option<std::time::Instant>,
    terminal: bool,
}

impl RetryDiagnostics {
    pub(super) fn new(
        sess: &Session,
        turn: &TurnContext,
        request: ResponsesStreamRequest,
        error: &CodexErr,
        state: &ResponsesStreamRetryState,
        max_retries: u64,
    ) -> Self {
        let this = Self {
            log: DiagnosticsLog::new(&turn.config.codex_home),
            fields: json!({
                "retry_id": uuid::Uuid::new_v4().to_string(),
                "thread_id": sess.thread_id,
                "turn_id": turn.sub_id,
                "request_kind": match request {
                    ResponsesStreamRequest::Sampling => "turn",
                    ResponsesStreamRequest::RemoteCompactionV2(_)
                    | ResponsesStreamRequest::LocalCompaction(_) => "compaction",
                },
                "error_kind": CodexErrKind::from(error),
                "stream_retries_before": state.retries,
                "capacity_retries_before": state.capacity_retries,
                "connection_retries_before": state.connection_retries,
                "max_stream_retries": max_retries,
                "provider_retry_after_present": error.retry_after().is_some(),
            }),
            started: std::time::Instant::now(),
            wait_started: None,
            terminal: false,
        };
        this.record("model_retry.started");
        this
    }

    pub(super) fn scheduled(&mut self, reason: &str, delay: Duration) {
        self.fields["reason"] = json!(reason);
        self.fields["scheduled_backoff_ms"] = json!(delay.as_millis() as u64);
        self.wait_started = Some(std::time::Instant::now());
        self.record("model_retry.scheduled");
    }

    fn record(&self, event: &str) {
        let mut fields = self.fields.clone();
        fields["elapsed_ms"] = json!(self.started.elapsed().as_millis() as u64);
        fields["actual_wait_ms"] = json!(
            self.wait_started
                .map(|started| started.elapsed().as_millis() as u64)
        );
        self.log.record(event, fields);
    }

    pub(super) fn finished(&mut self, outcome: &str) {
        if !self.terminal {
            self.terminal = true;
            self.fields["outcome"] = json!(outcome);
            self.record("model_retry.finished");
        }
    }
}

impl Drop for RetryDiagnostics {
    fn drop(&mut self) {
        self.finished("dropped_before_retry");
    }
}
