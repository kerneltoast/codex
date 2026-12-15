//! Builds summary checkpoints while preserving pending input and retained media

use super::*;

pub(crate) fn build_capped_child_history(
    active: &ActiveInputContext<'_>,
    items: &[ResponseItemEnvelope],
    summary: ResponseItem,
    budget: ChildCompactionBudget,
    max_retained: usize,
    audio_durations: &FileAudioDurations,
    should_retain: impl Fn(&ResponseItemEnvelope) -> bool,
) -> Vec<ResponseItemEnvelope> {
    let mut remaining = budget
        .retained_tokens(estimate_item_token_count(&summary) as usize)
        .min(max_retained);
    let pending = PendingInput::reserve(items, true, &mut remaining, audio_durations);
    let selected = select_retained_items(
        items,
        |position, item| !pending.contains(position) && should_retain(item),
        ResponseItemEnvelope::is_always_retained,
        remaining,
        RetainedImageBudget::CappedWindow,
        audio_durations,
    );
    pending.finish(active, items, selected, summary)
}

/// The selected summary replaces sampled conversation text. Keep the
/// client retention contract, media, and input not yet seen by regular inference.
pub(crate) fn build_structured_compacted_history(
    active: &ActiveInputContext<'_>,
    items: &[ResponseItemEnvelope],
    summary: ResponseItem,
    should_retain_client: impl Fn(&ResponseItemEnvelope) -> bool,
    separate_conversation_budget: Option<usize>,
    child_budget: Option<ChildCompactionBudget>,
    image_budget: RetainedImageBudget,
    audio_durations: &FileAudioDurations,
) -> (Vec<ResponseItemEnvelope>, usize) {
    let mut remaining = separate_conversation_budget.unwrap_or(RETAINED_MESSAGE_TOKEN_BUDGET);
    let image_budget = if let Some(budget) = child_budget {
        remaining =
            remaining.min(budget.retained_tokens(estimate_item_token_count(&summary) as usize));
        RetainedImageBudget::CappedWindow
    } else {
        image_budget
    };
    let pending = PendingInput::reserve(
        items,
        child_budget.is_some(),
        &mut remaining,
        audio_durations,
    );
    let mut projected = std::borrow::Cow::Borrowed(items);
    for (position, envelope) in items.iter().enumerate() {
        if !CompactionSummary::is_item(&envelope.item)
            && !should_retain_client(envelope)
            && !pending.contains(position)
            && matches!(&envelope.item, ResponseItem::Message { role, content, .. }
                if role == "user" && content.iter().any(|part| matches!(part,
                    ContentItem::InputImage { .. } | ContentItem::InputAudio { .. })))
        {
            // Text-only contextual fragments must keep their classification until
            // selection; an empty projection can look like unseen user input.
            media::retain_message_media(&mut projected.to_mut()[position], Default::default());
        }
    }
    // Local root compaction has a separate allowance for client context
    let separate = child_budget.is_none() && separate_conversation_budget.is_some();
    let keep_client = |item: &ResponseItemEnvelope| {
        !CompactionSummary::is_item(&item.item) && should_retain_client(item)
    };
    let mut selected = select_retained_items(
        &projected,
        |position, item| {
            if pending.contains(position) || CompactionSummary::is_item(&item.item) {
                return false;
            }
            if keep_client(item) {
                return !separate;
            }
            matches!(&item.item, ResponseItem::Message { role, content, .. }
                if role == "user" && content.iter().any(|part| matches!(part,
                    ContentItem::InputImage { .. } | ContentItem::InputAudio { .. })))
        },
        ResponseItemEnvelope::is_always_retained,
        remaining,
        image_budget,
        audio_durations,
    );
    if separate {
        selected.extend(select_retained_items(
            &projected,
            |position, item| keep_client(item) && !pending.contains(position),
            ResponseItemEnvelope::is_always_retained,
            RETAINED_MESSAGE_TOKEN_BUDGET,
            RetainedImageBudget::Disabled,
            audio_durations,
        ));
    }
    let retained = pending.finish(active, items, selected, summary);
    let retained_images = retained
        .iter()
        .map(|envelope| retained_input_image_count(&envelope.item))
        .sum();
    (retained, retained_images)
}
