//! Content-free evidence selection and admission records, correlated with owner/reviewer threads

use codex_diagnostics::harness::DiagnosticsLog;
use codex_extension_api::ConversationHistorySnapshot;
use codex_guardian_context::CollectedContext;
use codex_guardian_context::ComposedContext;
use codex_guardian_context::ConversationTranscriptEntryKind;
use codex_guardian_context::SectionHistory;
use codex_guardian_reviewer::GuardianContextMode;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use serde_json::Value;
use serde_json::json;

use crate::context::UserGoalUpdate;

fn record(log: &DiagnosticsLog, event: &str, scope: &Value, details: Value) {
    let mut fields = scope.as_object().cloned().unwrap_or_default();
    if let Value::Object(details) = details {
        fields.extend(details);
    }
    log.record(event, Value::Object(fields));
}

// Only the origin may refer to an equal, independently observed source. Never
// reconstruct a missing delivery proof from the original message's identity.
fn compact_origin(entry: &mut Value) {
    let source = &entry["source"];
    if source.is_null() {
        return;
    }
    let origin = entry.get("origin").unwrap_or(entry);
    let same_source = entry["origin"]["source"] == *source;
    let same_ids = ["message_id", "turn_id"]
        .into_iter()
        .all(|key| origin[key].is_string() && origin[key] == source["id"][key]);
    // Selected originals carry the IDs directly. Candidates and deliveries
    // keep them in the origin, which may differ from the delivery source.
    let record = if entry.get("origin").is_some() {
        &mut entry["origin"]
    } else {
        entry
    };
    let Some(origin) = record.as_object_mut() else {
        return;
    };
    if same_source {
        origin.remove("source");
        origin.insert("source_matches_entry".into(), Value::Bool(true));
    }
    if same_ids {
        origin.remove("message_id");
        origin.remove("turn_id");
        origin.insert("ids_match_entry_source".into(), Value::Bool(true));
    }
}

fn record_parts(
    log: &DiagnosticsLog,
    scope: &Value,
    event: &str,
    field: &str,
    entries: &[impl serde::Serialize],
) {
    for (part, chunk) in entries.chunks(64).enumerate() {
        let mut details = json!({
            "part": part,
            "parts": entries.len().div_ceil(64),
            (field): chunk,
        });
        if let Some(entries) = details[field].as_array_mut() {
            entries.iter_mut().for_each(compact_origin);
        }
        record(log, event, scope, details);
    }
}

/// Chunk the manifest so a long original transcript cannot overflow one diagnostic event
pub(super) fn record_selection(
    log: &DiagnosticsLog,
    scope: Value,
    snapshot: &dyn ConversationHistorySnapshot,
    selected: &dyn SectionHistory,
    sections: &CollectedContext,
    uses_parent_checkpoint: bool,
) {
    let user_sources = selected
        .items_with_sources()
        .enumerate()
        .filter_map(|(index, (item, source, _metadata))| {
            if !crate::context::is_user_authorization_message(item) {
                return None;
            }
            let ResponseItem::Message { content, .. } = item else {
                return None;
            };
            let text_bytes: usize = content
                .iter()
                .map(|part| match part {
                    ContentItem::InputText { text } | ContentItem::OutputText { text, .. } => {
                        text.len()
                    }
                    _ => 0,
                })
                .sum();
            let mut entry = json!({
                "review_order": index,
                "message_id": item.id(),
                "turn_id": item.turn_id(),
                "source": source,
                "kind": if UserGoalUpdate::message_text(item).is_some() {
                    "explicit_goal_update"
                } else {
                    "original_user_message"
                },
                "text_bytes": text_bytes,
            });
            compact_origin(&mut entry);
            Some(entry)
        })
        .collect::<Vec<_>>();
    record(
        log,
        "guardian.context",
        &scope,
        json!({
            "stage": "selected_originals",
            "history_version": snapshot.history_version(),
            "review_history_version": snapshot.review_history_version(),
            "context_mode": GuardianContextMode::from_history(snapshot).as_str(),
            "uses_parent_checkpoint": uses_parent_checkpoint,
            "current_model_items": snapshot.items().count(),
            "selected_review_items": selected.items().count(),
            "selected_user_sources": user_sources.len(),
            "collected_transcript_entries": sections.transcript_entries().len(),
            "collected_user_entries": sections.transcript_entries().iter().filter(|entry| {
                matches!(entry.kind, ConversationTranscriptEntryKind::User)
            }).count(),
            "recent_retained_user_messages": selected.retained_context().map(|context| {
                context.ordered_entries().filter(|(_, entry)| matches!(entry, codex_history::RetainedContextEntry::UserMessage(_))).count()
            }),
            "recent_retained_user_messages_complete": selected.retained_context().map(codex_history::RetainedContext::user_messages_complete),
            "original_retention": snapshot.review_history_retention(),
            "history_coverage": "bounded; prior checkpoint omissions may be unknown",
        }),
    );
    for (part, sources) in user_sources.chunks(64).enumerate() {
        record(
            log,
            "guardian.context_sources",
            &scope,
            json!({
                "part": part,
                "parts": user_sources.len().div_ceil(64),
                "source_count": user_sources.len(),
                "sources": sources,
            }),
        );
    }
    let candidates = sections
        .transcript_entries()
        .iter()
        .enumerate()
        .filter(|(_, entry)| matches!(entry.kind, ConversationTranscriptEntryKind::User))
        .map(|(index, entry)| {
            json!({
                "record_index": index + 1,
                "original_bytes": entry.original_bytes,
                "origin": entry.diagnostic_origin,
                "source": entry.retained_source.as_ref().map(|source| &source.source),
            })
        })
        .collect::<Vec<_>>();
    record_parts(
        log,
        &scope,
        "guardian.context_candidates",
        "entries",
        &candidates,
    );
}

/// Captured after selection or final budget admission; no prompt text is serialized
pub(super) struct ContextDiagnostics {
    summary: Value,
    entries: Vec<codex_guardian_context::TranscriptDiagnosticEntry>,
    reductions: Vec<Value>,
}

pub(super) fn capture_context(context: &ComposedContext) -> ContextDiagnostics {
    let entries = context.diagnostic_transcript();
    let summary = json!({
        "estimated_input_tokens": context.estimated_tokens(),
        "transcript_entries": entries.iter().filter(|entry| entry.section == "conversation_transcript").count(),
        "user_transcript_entries": entries.iter().filter(|entry| entry.section == "conversation_transcript" && entry.author == "user").count(),
        "retained_instruction_entries": entries.iter().filter(|entry| entry.section == "retained_user_instructions").count(),
        "reduction_count": context.truncations.len(),
        "section_costs": context.section_costs().map(|(name, cost)| {
            json!({"section": name, "measurements": cost.measurements()})
        }).collect::<Vec<_>>(),
    });
    let reductions = context.truncations.iter().map(|observation| json!({
            "component": observation.component,
            "source": observation.source,
            "origin": observation.diagnostic_origin,
            "original_bytes": observation.original_bytes,
            "retained_bytes": observation.retained_bytes,
            "disposition": if observation.retained_bytes == 0 { "omitted" } else { "truncated" },
        })).collect::<Vec<_>>();
    ContextDiagnostics {
        summary,
        entries,
        reductions,
    }
}

pub(super) fn record_context(log: &DiagnosticsLog, scope: Value, context: ContextDiagnostics) {
    record(
        log,
        "guardian.context",
        &scope,
        json!({"context": context.summary}),
    );
    record_parts(
        log,
        &scope,
        "guardian.context_delivered",
        "entries",
        &context.entries,
    );
    record_parts(
        log,
        &scope,
        "guardian.context_reductions",
        "reductions",
        &context.reductions,
    );
}
