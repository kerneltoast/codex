//! Records compaction generation, checkpoint installation, and cancellation phases

use crate::responses_metadata::CompactionTurnMetadata;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_diagnostics::harness::DiagnosticsLog;
use codex_diagnostics::harness::identifier;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrKind;
use serde_json::Value;
use serde_json::json;
use std::time::Instant;

/// Separate server generation from local checkpoint work without retaining either
/// the input context or the summary. Drop covers cancellation during either phase.
pub(super) struct CompactionDiagnostics {
    log: DiagnosticsLog,
    identity: Value,
    started: Instant,
    installation_started: Option<Instant>,
    terminal: bool,
}

impl CompactionDiagnostics {
    pub(super) fn new(
        sess: &Session,
        turn: &TurnContext,
        compaction_id: &str,
        metadata: CompactionTurnMetadata,
        prepared: bool,
    ) -> Self {
        let this = Self {
            log: DiagnosticsLog::new(&turn.config.codex_home),
            identity: json!({
                "thread_id": sess.thread_id,
                "turn_id": turn.sub_id,
                "compaction_id": compaction_id,
                "model": identifier(&turn.model_info().slug),
                "compaction": metadata,
                "prepared_candidate": prepared,
            }),
            started: Instant::now(),
            installation_started: None,
            terminal: false,
        };
        this.record("compaction.started", json!({}));
        this
    }

    pub(super) fn summary_ready(
        &mut self,
        response_id: &str,
        usage: Option<&codex_protocol::protocol::TokenUsage>,
        fit: Option<&crate::compact_remote_history::HistoryFit>,
    ) {
        self.identity["response_id"] = json!(identifier(response_id));
        self.identity["usage_known"] = json!(usage.is_some());
        self.identity["observed_usage"] = json!(usage);
        if let Some(fit) = fit {
            self.identity["rewritten_outputs"] = json!(fit.trimmed.0);
            self.identity["estimated_tokens_removed"] = json!(fit.trimmed.1);
            self.identity["sequenced_last_output_clipped"] = json!(fit.clipped_output.is_some());
        }
        self.record("compaction.summary_ready", json!({}));
        self.installation_started = Some(Instant::now());
    }

    pub(super) fn record(&self, event: &str, extra: Value) {
        let mut fields = self.identity.clone();
        fields["elapsed_ms"] = json!(self.started.elapsed().as_millis() as u64);
        fields["installation_ms"] = json!(
            self.installation_started
                .map(|started| started.elapsed().as_millis() as u64)
        );
        if let (Value::Object(base), Value::Object(extra)) = (&mut fields, extra) {
            base.extend(extra);
        }
        self.log.record(event, fields);
    }

    pub(super) fn failed(&mut self, error: &CodexErr) {
        self.identity["error_kind"] = json!(CodexErrKind::from(error));
        self.finished("error");
    }

    pub(super) fn finished(&mut self, outcome: &str) {
        if !self.terminal {
            self.terminal = true;
            self.record("compaction.finished", json!({"outcome": outcome}));
        }
    }
}

impl Drop for CompactionDiagnostics {
    fn drop(&mut self) {
        self.finished("dropped_before_completion");
    }
}
