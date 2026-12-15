use super::ContextualUserFragment;
use codex_history::ResponseItemEnvelope;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::input_text;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompactionSummary {
    summary: String,
}

impl CompactionSummary {
    pub(crate) const KIND: &str = codex_context_fragments::COMPACTION_SUMMARY_KIND;

    pub(crate) fn is_item(item: &ResponseItem) -> bool {
        let ResponseItem::Message {
            role,
            content,
            internal_chat_message_metadata_passthrough: metadata,
            ..
        } = item
        else {
            return false;
        };
        if let Some(kinds) = metadata
            .as_ref()
            .and_then(|metadata| metadata.content_item_kinds.as_deref())
        {
            match kinds {
                [kind] if kind.0 == Self::KIND => return true,
                [] => {}
                [kind] if matches!(kind.0.as_str(), "" | "unknown") => {}
                _ => return false,
            }
        }
        // Only unclassified older checkpoints need text-based recognition
        role == "user"
            && matches!(content.as_slice(), [ContentItem::InputText { text }] if crate::compact::is_summary_message(text))
    }

    pub(crate) fn envelope(item: ResponseItem) -> ResponseItemEnvelope {
        let mut envelope = ResponseItemEnvelope::new(item);
        envelope.metadata.get_or_insert_default().compaction_output = true;
        envelope
    }

    pub(crate) fn new(summary: impl Into<String>) -> Self {
        Self {
            summary: summary.into(),
        }
    }
}

impl ContextualUserFragment for CompactionSummary {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind(Self::KIND.to_string())
    }

    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("", "")
    }

    fn body(&self) -> ContentItem {
        input_text(self.summary.clone())
    }
}
