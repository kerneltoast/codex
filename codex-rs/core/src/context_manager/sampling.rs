//! Tracks the prefix included in normal inference, independently of later history appends.
//! These checkpoints are harness metadata; compaction and replay never acknowledge new input.

use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_history::SampledUserMedia;
use codex_history::UserMediaReceipts;
use codex_protocol::models::AudioReference;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use std::collections::BTreeMap;

fn user_media(entry: &ResponseItemEnvelope) -> impl Iterator<Item = &ContentItem> + Clone {
    let parts: &[_] = match &entry.item {
        ResponseItem::Message { role, content, .. } if role == "user" => content,
        _ => &[],
    };
    parts.iter().filter(|part| {
        matches!(
            part,
            ContentItem::InputAudio { .. } | ContentItem::InputImage { .. }
        )
    })
}

pub(crate) fn has_unsampled_media(entry: &ResponseItemEnvelope) -> bool {
    let delivered = entry
        .metadata
        .as_ref()
        .map(|m| m.sampled_user_media)
        .unwrap_or_default();
    user_media(entry).any(|part| match part {
        ContentItem::InputAudio { .. } => !delivered.audio,
        ContentItem::InputImage { .. } => !delivered.images,
        _ => false,
    })
}

// Match sequences, not file or item IDs that can recur in a later request. A
// text-only model can see the caption but not the recording. Conversely, an
// unsupported image shouldn't keep a delivered recording pinned.
pub(crate) fn projected_user_media(
    history: &super::ContextManager,
    prompt: &[ResponseItemEnvelope],
) -> UserMediaReceipts {
    let mut pending = BTreeMap::new();
    for entry in history.annotated_items() {
        if let Some(meta) = &entry.metadata
            && let Some(sequence) = meta.history_sequence
            && has_unsampled_media(entry)
        {
            pending
                .entry(sequence)
                .and_modify(|item| *item = None)
                .or_insert(Some(entry));
        }
    }
    if pending.is_empty() {
        return UserMediaReceipts::new();
    }
    let rejected = history.rejected_audio_file_ids();
    let audio = |part: &&ContentItem| matches!(part, ContentItem::InputAudio { .. });
    let image = |part: &&ContentItem| matches!(part, ContentItem::InputImage { .. });
    prompt
        .iter()
        .filter_map(|entry| {
            let sequence = entry.metadata.as_ref()?.history_sequence?;
            // An unnumbered row can replay at the same position as a numbered
            // upload. Text alone can't consume the upload's slot.
            let sent = user_media(entry);
            sent.clone().next()?;
            let source = pending.remove(&sequence)??;
            let prior = source.metadata.as_ref()?.sampled_user_media;
            let mut seen = prior;
            let attachments = user_media(source).filter(|part| match part {
                ContentItem::InputAudio {
                    audio: AudioReference::File { file_id },
                } => !rejected.contains(file_id),
                _ => true,
            });
            if !seen.audio && sent.clone().any(|part| audio(&part)) {
                seen.audio = attachments
                    .clone()
                    .filter(audio)
                    .eq(sent.clone().filter(audio));
            }
            if !seen.images && sent.clone().any(|part| image(&part)) {
                seen.images = attachments.filter(image).eq(sent.filter(image));
            }
            (seen != prior).then_some((sequence, seen))
        })
        .collect()
}

pub(super) fn matching_media<'a>(
    items: &'a mut [ResponseItemEnvelope],
    receipts: &'a UserMediaReceipts,
) -> impl Iterator<Item = (u64, &'a mut CodexHarnessMetadata, SampledUserMedia)> {
    items.iter_mut().filter_map(|item| {
        let sequence = item.metadata.as_ref()?.history_sequence?;
        let receipt = *receipts.get(&sequence)?;
        user_media(item).next()?;
        Some((sequence, item.metadata.as_mut()?, receipt))
    })
}

#[derive(Debug, Clone, Default)]
pub(super) struct SamplingProgress {
    pub(super) last_sequence: u64,
    sampled_through: u64,
}

impl SamplingProgress {
    pub(super) fn record(&mut self, envelope: &mut ResponseItemEnvelope) {
        let metadata = envelope.metadata.get_or_insert_default();
        let sequence = metadata
            .history_sequence
            .get_or_insert_with(|| self.last_sequence.strict_add(/* rhs */ 1));
        self.last_sequence = self.last_sequence.max(*sequence);
        self.sampled_through = self
            .sampled_through
            .max(metadata.sampled_through_sequence.unwrap_or_default());
        metadata.sampled_through_sequence = Some(self.sampled_through);
    }

    /// Never persist a receipt against a number invented during replay
    pub(super) fn replay(&mut self, envelope: &mut ResponseItemEnvelope) {
        if envelope
            .metadata
            .as_ref()
            .and_then(|m| m.history_sequence)
            .is_none()
            && user_media(envelope).next().is_some()
        {
            envelope
                .metadata
                .get_or_insert_default()
                .provisional_media_sequence = true;
        }
        self.record(envelope);
    }

    pub(super) fn restore(items: &mut [ResponseItemEnvelope]) -> Self {
        let mut progress = Self::default();
        for metadata in items.iter().filter_map(|item| item.metadata.as_ref()) {
            progress.last_sequence = progress
                .last_sequence
                .max(metadata.history_sequence.unwrap_or_default());
            progress.sampled_through = progress
                .sampled_through
                .max(metadata.sampled_through_sequence.unwrap_or_default());
        }
        progress.last_sequence = progress.last_sequence.max(progress.sampled_through);
        // Legacy inputs have no delivery proof. Give them distinct identities and keep
        // them pending until a normal request includes them; never guess from output order.
        for envelope in items {
            if envelope
                .metadata
                .as_ref()
                .and_then(|m| m.history_sequence)
                .is_none()
            {
                progress.replay(envelope);
            }
        }
        progress
    }

    pub(super) fn checkpoint(&mut self, items: &mut [ResponseItemEnvelope]) {
        // The replacement stores the sequence with the corresponding item
        for envelope in items.iter_mut() {
            let meta = envelope.metadata.get_or_insert_default();
            meta.provisional_media_sequence = false;
            if meta.history_sequence.is_none() {
                self.record(envelope);
            }
        }
        if let Some(first) = items.first_mut() {
            first
                .metadata
                .get_or_insert_default()
                .sampled_through_sequence = Some(self.sampled_through);
        }
    }
}

pub(crate) fn sampled_through(items: &[ResponseItemEnvelope]) -> u64 {
    items
        .iter()
        .filter_map(|item| {
            item.metadata
                .as_ref()
                .and_then(|metadata| metadata.sampled_through_sequence)
        })
        .max()
        .unwrap_or_default()
}
