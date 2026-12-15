//! Recover instructions that older checkpoints omitted for size. A message ID
//! locates candidates, not necessarily the right revision.

use super::ContextManager;
use crate::context::is_guardian_context_message;
use crate::event_mapping::user_message_parts;
use codex_history::ConflictingUserSource;
use codex_history::ResponseItemEnvelope;
use codex_history::RetainedContextOrder;
use codex_history::RetainedSourceRole;
use codex_history::RetainedUserMessage;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_utils_string::approx_token_count;
use codex_utils_string::plan_token_truncation;

// The writer drops the middle on UTF-8 boundaries and adds the notice outside
// the budget. Try only the budgets that can produce this length and compare the
// entire rendering, not the spelling of the notice.
fn is_truncated_copy(original: &str, copy: &str) -> bool {
    let Some(longest) = plan_token_truncation(original, 0) else {
        return false;
    };
    let upper = approx_token_count(copy);
    let lower = upper.saturating_sub(approx_token_count(&longest.marker));
    (lower..=upper).any(|budget| {
        plan_token_truncation(original, budget).is_some_and(|edit| {
            copy.strip_prefix(&original[..edit.removed.start])
                .and_then(|rest| rest.strip_prefix(&edit.marker))
                == Some(&original[edit.removed.end..])
        })
    })
}

// Remote compaction can end on a part boundary or shorten the last retained
// part. When charging media, it keeps a suffix instead.
fn is_remote_projection(original: &ResponseItem, copy: &ResponseItem) -> bool {
    let ResponseItem::Message { content, .. } = original else {
        return false;
    };
    fn parts(message: &ResponseItem) -> Vec<&str> {
        user_message_parts(message)
            .into_iter()
            .flatten()
            .filter_map(|(_, part)| match part {
                ContentItem::InputText { text } if !text.is_empty() => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }
    let full = parts(original);
    let kept = parts(copy);
    let matches = |from: &str, to: &str| from == to || is_truncated_copy(from, to);
    if let Some((last, head)) = kept.split_last()
        && let Some([boundary, ..]) = full.strip_prefix(head)
        && matches(boundary, last)
    {
        return true;
    }
    content.iter().any(|part| {
        matches!(
            part,
            ContentItem::InputAudio { .. } | ContentItem::InputImage { .. }
        )
    }) && kept.split_first().is_some_and(|(first, tail)| {
        full.strip_suffix(tail)
            .and_then(|parts| parts.last())
            .is_some_and(|boundary| matches(boundary, first))
    })
}

impl ContextManager {
    pub(crate) fn guardian_source_matches(
        entry: &ResponseItemEnvelope,
        message: &RetainedUserMessage,
        order: RetainedContextOrder,
        revision: Option<&ResponseItemId>,
    ) -> bool {
        let Some(id) = message.message_id.as_deref().filter(|id| !id.is_empty()) else {
            return false;
        };
        let item = &entry.item;
        let metadata = entry.metadata.as_ref();
        if !item.is_user_message()
            || item.id().map(ResponseItemId::as_str) != Some(id)
            || item.turn_id().unwrap_or_default() != message.turn_id
            || metadata.is_some_and(|m| m.compaction_output)
            || metadata.is_some_and(|m| m.inherited_user_message)
                != matches!(order, RetainedContextOrder::Inherited(_))
        {
            return false;
        }
        if let RetainedContextOrder::Local(expected) = order
            && metadata
                .and_then(|m| m.user_input_order)
                .is_some_and(|n| n != expected)
        {
            return false;
        }
        metadata
            .and_then(|m| m.retained_source.as_ref())
            .is_none_or(|source| {
                source.id.role == RetainedSourceRole::User
                    && source.id.message_id == id
                    && source.id.turn_id == message.turn_id
                    && revision.is_none_or(|v| *v == source.revision)
            })
    }

    // Some old backups and windows carry no revisions at all. Allow that
    // fallback only if neither copy has a version for this source. Filtering
    // out a different revision first could promote an unversioned lookalike.
    pub(crate) fn guardian_user_excerpt<'a>(
        message: &RetainedUserMessage,
        order: RetainedContextOrder,
        revision: Option<&ResponseItemId>,
        backup: impl Iterator<Item = &'a ResponseItemEnvelope>,
        window: &'a [ResponseItemEnvelope],
    ) -> Result<Option<String>, ConflictingUserSource> {
        let source = |entry: &'a ResponseItemEnvelope| {
            entry
                .metadata
                .as_ref()
                .and_then(|m| m.retained_source.as_ref())
        };
        let legacy = |entry: &ResponseItemEnvelope| {
            entry
                .metadata
                .as_ref()
                .is_none_or(|m| m.user_input_order.is_none() && m.retained_source.is_none())
        };
        let mut versioned = false;
        let mut different_revision = false;
        let mut candidate = |entry: &'a ResponseItemEnvelope| {
            if !Self::guardian_source_matches(entry, message, order, None) {
                return None;
            }
            if let (Some(expected), Some(found)) = (revision, source(entry)) {
                versioned = true;
                if found.revision != *expected {
                    different_revision = true;
                    return None;
                }
            }
            let text = Self::guardian_user_text(&entry.item).filter(|text| !text.is_empty())?;
            Some((entry, text))
        };
        let mut originals = backup.filter_map(&mut candidate).collect::<Vec<_>>();
        let mut copies = window.iter().filter_map(candidate).collect::<Vec<_>>();
        if versioned {
            originals.retain(|(entry, _)| source(entry).is_some());
            copies.retain(|(entry, _)| source(entry).is_some());
            if different_revision && originals.is_empty() && copies.is_empty() {
                return Err(ConflictingUserSource);
            }
        }
        let Some((entry, original)) = originals.pop() else {
            let Some((_, text)) = copies.pop() else {
                return Ok(None);
            };
            if copies.iter().any(|(_, copy)| copy != &text) {
                return Err(ConflictingUserSource);
            }
            return Ok(Some(text));
        };
        if !originals.iter().all(|(_, text)| text == &original) {
            return Err(ConflictingUserSource);
        }
        for (copy, text) in copies {
            if text == original {
                continue;
            }
            if source(copy).is_some_and(|s| s.complete) {
                return Err(ConflictingUserSource);
            }
            // Old windows could keep an unmarked prefix. Only let a backup
            // extend it when neither copy carries a source or order and the
            // backup really exceeded the old record limit.
            if legacy(entry)
                && legacy(copy)
                && original.len() > RetainedUserMessage::FIXED_RECORD_BYTES
                && original.starts_with(&text)
            {
                continue;
            }
            let same_revision = source(entry)
                .zip(source(copy))
                .is_some_and(|(a, b)| a.revision == b.revision);
            if !is_truncated_copy(&original, &text)
                && !(same_revision && is_remote_projection(&entry.item, &copy.item))
            {
                return Err(ConflictingUserSource);
            }
        }
        // Local clipping inserts a separate harness part, so the result isn't
        // eligible as original instructions. Check its slices against the
        // backup without ever using that part as user evidence.
        for copy in window {
            if !Self::guardian_source_matches(copy, message, order, revision)
                || !source(copy).is_some_and(|s| !s.complete)
                || !is_guardian_context_message(&copy.item)
                || user_message_parts(&copy.item).is_none()
            {
                continue;
            }
            let ResponseItem::Message { content, .. } = &copy.item else {
                continue;
            };
            let clipped = content
                .iter()
                .filter_map(|part| match part {
                    ContentItem::InputText { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>();
            if !is_truncated_copy(&original, &clipped) {
                return Err(ConflictingUserSource);
            }
        }
        Ok(Some(original))
    }
}
