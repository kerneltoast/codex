//! Keep input that ordinary inference hasn't seen on the far side of the
//! summary. The compactor doesn't acknowledge it for the receiving model.

use std::collections::BTreeMap;

use crate::compact_remote_history::newest_history_item_groups;
use crate::compact_remote_v2::is_client_authored_developer_message;
use crate::compact_remote_v2::retain_message_media;
use crate::context::CompactionSummary;
use crate::context::UserGoalUpdate;
use crate::context::world_state::ActiveInputContext;
use crate::context_manager::ContextManager;
use crate::context_manager::estimate_item_token_count;
use crate::context_manager::has_unsampled_media;
use crate::context_manager::project_media;
use crate::context_manager::sampled_through;
use crate::session::FileAudioDurations;
use codex_history::ResponseItemEnvelope;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;

pub(crate) const MAX_RETAINED_AGENT_MESSAGE_TOKENS: i64 = 10_000;

pub(crate) struct PendingInput {
    first_unseen: usize,
    retained: BTreeMap<usize, ResponseItemEnvelope>,
}

impl PendingInput {
    // Charge whole inputs and their resize notices before selecting optional
    // material. The completed replacement still has to fit the next window.
    pub(crate) fn reserve(
        items: &[ResponseItemEnvelope],
        capped_child: bool,
        remaining: &mut usize,
        audio_durations: &FileAudioDurations,
    ) -> Self {
        let sampled = sampled_through(items);
        let mut pending = Self {
            first_unseen: items.len(),
            retained: BTreeMap::new(),
        };
        for mut group in newest_history_item_groups(items, ResponseItemEnvelope::is_always_retained)
        {
            let source = group.source;
            let keep = if Self::required(source, sampled, capped_child) {
                pending.first_unseen = group.source_position;
                pending_copy(source)
            } else if sampled_item(source, sampled)
                && pending_media(source)
                && !(capped_child
                    && source
                        .metadata
                        .as_ref()
                        .is_some_and(|m| m.inherited_user_message))
            {
                // The model saw the caption but not all the attachments. Keep
                // the unseen media before the summary without repeating the old
                // request.
                let mut copy = source.clone();
                if !source.has_explicit_retention_pin() {
                    let seen = source
                        .metadata
                        .as_ref()
                        .map(|m| m.sampled_user_media)
                        .unwrap_or_default();
                    retain_message_media(&mut copy, seen);
                    if seen.images {
                        group.attached_notice = None;
                    }
                }
                copy
            } else {
                continue;
            };
            let cost = crate::compact_remote_history::HistoryItemGroup {
                source: &keep,
                ..group
            }
            .estimated_token_count(audio_durations);
            *remaining = remaining.saturating_sub(usize::try_from(cost).unwrap_or(usize::MAX));
            group.keep(&mut pending.retained, keep);
        }
        pending
    }

    pub(crate) fn finish(
        self,
        active: &ActiveInputContext<'_>,
        items: &[ResponseItemEnvelope],
        mut selected: BTreeMap<usize, ResponseItemEnvelope>,
        summary: ResponseItem,
    ) -> Vec<ResponseItemEnvelope> {
        // Positions distinguish occurrences even if the client reused an ID
        selected.extend(self.retained);
        active.retain(items, &mut selected);
        let tail = selected.split_off(&self.first_unseen);
        selected
            .into_values()
            .chain(std::iter::once(CompactionSummary::envelope(summary)))
            .chain(tail.into_values())
            .collect()
    }

    pub(crate) fn contains(&self, position: usize) -> bool {
        self.retained.contains_key(&position)
    }

    fn required(envelope: &ResponseItemEnvelope, sampled: u64, capped_child: bool) -> bool {
        // Don't decode content we've already delivered to ordinary inference
        if sampled_item(envelope, sampled)
            || envelope
                .metadata
                .as_ref()
                .is_some_and(|m| m.compaction_output)
            || CompactionSummary::is_item(&envelope.item)
            || capped_child
                && envelope
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.inherited_user_message)
        {
            return false;
        }
        match &envelope.item {
            // A failed pre-turn compaction can record a delegated task before
            // ordinary sampling. Use the host's delivery record, not the text.
            ResponseItem::FunctionCallOutput {
                call_id: None,
                name: Some(_),
                ..
            } => {
                envelope.is_always_retained()
                    && envelope
                        .metadata
                        .as_ref()
                        .is_some_and(|m| m.sender_user_messages.is_some())
            }
            ResponseItem::AgentMessage { .. } => {
                capped_child
                    || estimate_item_token_count(&envelope.item)
                        <= MAX_RETAINED_AGENT_MESSAGE_TOKENS
            }
            ResponseItem::Message { role, .. } if role == "user" => {
                crate::context::has_user_classification(&envelope.item)
                    || crate::context::attachment_feedback(&envelope.item)
                    || UserGoalUpdate::message_text(&envelope.item).is_some()
                    || match crate::event_mapping::parse_turn_item(&envelope.item) {
                        Some(TurnItem::UserMessage(_)) => {
                            crate::context::is_user_authorization_message(&envelope.item)
                        }
                        Some(TurnItem::HookPrompt(_)) => true,
                        _ => false,
                    }
            }
            _ => capped_child && is_client_authored_developer_message(envelope),
        }
    }
}

// An ordinary user part doesn't turn an adjacent hook or other private context
// into a pending instruction. Keep attachment feedback with the upload, and
// don't infer a source for old unclassified text.
fn pending_copy(source: &ResponseItemEnvelope) -> ResponseItemEnvelope {
    let mut copy = source.clone();
    let ResponseItem::Message {
        role,
        content,
        internal_chat_message_metadata_passthrough: Some(meta),
        ..
    } = &source.item
    else {
        return copy;
    };
    if role != "user"
        || source.has_explicit_retention_pin()
        || crate::context::has_user_classification(&source.item)
    {
        return copy;
    }
    let Some(parts) = meta.content_item_metadata.as_deref() else {
        return copy;
    };
    use codex_protocol::models::ContentItemProvenance;
    if parts.len() != content.len()
        || !parts
            .iter()
            .any(|p| p.provenance == ContentItemProvenance::User)
    {
        return copy;
    }
    let Some(mut input) = codex_context_fragments::to_annotated_content(&mut copy.item) else {
        return copy;
    };
    let mut sources = parts.iter();
    input.retain(|part| {
        sources.next().is_some_and(|m| {
            matches!(
                m.provenance,
                ContentItemProvenance::User | ContentItemProvenance::Unknown
            ) || crate::context::attachment_notice(part.kind(), part.content(), &m.provenance)
        })
    });
    codex_context_fragments::set_annotated_content(&mut copy.item, input);
    copy.metadata
        .get_or_insert_default()
        .mark_retained_sources_incomplete();
    copy
}

fn sampled_item(envelope: &ResponseItemEnvelope, sampled: u64) -> bool {
    envelope
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.history_sequence)
        .is_some_and(|sequence| sequence <= sampled)
}

fn user_media(item: &ResponseItem) -> bool {
    let ResponseItem::Message { role, content, .. } = item else {
        return false;
    };
    role == "user"
        && content.iter().any(|part| {
            matches!(
                part,
                ContentItem::InputImage { .. } | ContentItem::InputAudio { .. }
            )
        })
}

pub(crate) fn pending_media(entry: &ResponseItemEnvelope) -> bool {
    !entry.metadata.as_ref().is_some_and(|m| m.compaction_output)
        && has_unsampled_media(entry)
        && (crate::context::has_user_classification(&entry.item)
            || crate::context::is_user_authorization_message(&entry.item))
}

// The summary writer may not support media the next model needs. Normalize
// calls, rejected files, and sampled context in the working copy, but don't
// replace pending media with the writer's notices until we build its prompt.
// Otherwise a notice can also hide the user origin of the adjacent text.
pub(crate) fn compaction_input(
    mut history: ContextManager,
    modalities: &[InputModality],
) -> Vec<ResponseItemEnvelope> {
    history.normalize_history(&[InputModality::Image, InputModality::Audio]);
    history.project_file_audio_for_prompt();
    let mut items = history.into_annotated_items();
    project_media(
        modalities,
        items
            .iter_mut()
            .filter(|entry| !pending_media(entry))
            .map(|entry| &mut entry.item),
    );
    items
}

pub(crate) fn project_writer_media(modalities: &[InputModality], input: &mut [ResponseItem]) {
    project_media(modalities, input.iter_mut().filter(|item| user_media(item)));
}
