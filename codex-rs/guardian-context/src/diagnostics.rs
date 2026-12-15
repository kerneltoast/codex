//! Describe surviving host records without turning provenance into proof of delivery

use crate::ComposedContext;
use crate::ConversationTranscriptEntryKind;
use crate::composition::SectionContent;
use crate::composition::SectionDelivery;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

impl ConversationTranscriptEntryKind {
    pub(crate) fn diagnostic_author(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Developer => "developer",
            Self::ToolOutput(_) | Self::SelectedExecOutput | Self::NodeReplToolOutput(_) => "tool",
            _ => "assistant",
        }
    }
}

/// Original host identity for diagnostics only. This never establishes delivery,
/// completeness, or authorization, and does not enter the model prompt.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct DiagnosticOrigin {
    pub author: &'static str,
    pub message_id: Option<String>,
    pub turn_id: Option<String>,
    pub source: Option<codex_history::RetainedSource>,
}

impl DiagnosticOrigin {
    pub(crate) fn from_item(
        item: &codex_protocol::models::ResponseItem,
        source: Option<&codex_history::RetainedSource>,
        author: &'static str,
    ) -> Option<Self> {
        let message_id = item.id().map(|id| id.as_str().to_owned());
        let turn_id = item.turn_id().map(str::to_owned);
        (message_id.is_some() || turn_id.is_some() || source.is_some()).then(|| Self {
            author,
            message_id,
            turn_id,
            source: source.cloned(),
        })
    }

    pub(crate) fn from_retained(
        message: &codex_history::RetainedUserMessage,
        source: Option<&codex_history::RetainedSource>,
        author: &'static str,
    ) -> Self {
        Self {
            author,
            message_id: message.message_id.clone(),
            turn_id: (!message.turn_id.is_empty()).then(|| message.turn_id.clone()),
            source: source.cloned(),
        }
    }
}

/// Host-rendered transcript positions that survived request preparation or admission.
/// This contains no evidence text and never infers authorization from its contents.
#[derive(Clone, serde::Serialize)]
pub struct TranscriptDiagnosticEntry {
    pub section: &'static str,
    pub record_index: Option<usize>,
    pub author: &'static str,
    pub delivered_bytes: usize,
    /// Original identity, independent of instruction deduplication and truncation
    pub origin: Option<DiagnosticOrigin>,
    /// Completeness-sensitive delivery proof; never inferred from diagnostic origin
    pub source: Option<codex_history::RetainedSource>,
}

fn line_identity(text: &str) -> Option<(usize, &'static str)> {
    let (index, header) = text.trim_start().strip_prefix('[')?.split_once(']')?;
    let index = index.parse::<usize>().ok()?;
    let (label, _) = header.trim_start().split_once(':')?;
    let author = match label {
        "user" | "Retained source order" => "user",
        "assistant" | "reasoning" => "assistant",
        "developer" => "developer",
        label if label.ends_with(" call") => "assistant",
        label if label.ends_with(" result") => "tool",
        _ => "other",
    };
    Some((index, author))
}

impl ComposedContext {
    /// Describes selected transcript and retained-instruction deliveries.
    /// Diagnostic origins survive shortening independently of delivery proof.
    /// Line-mode identity is read only from the host's leading record header, never its body.
    pub fn diagnostic_transcript(&self) -> Vec<TranscriptDiagnosticEntry> {
        let mut entries = Vec::new();
        for section in &self.sections {
            if section.id == "retained_user_instructions" {
                if let SectionDelivery::UserContent(items) = &section.delivery {
                    for item in items {
                        let Some(origin) = &item.diagnostic_origin else {
                            continue;
                        };
                        entries.push(TranscriptDiagnosticEntry {
                            section: section.id,
                            record_index: None,
                            author: origin.author,
                            delivered_bytes: item.content.evidence_bytes(),
                            origin: Some(origin.clone()),
                            source: item.source.clone(),
                        });
                    }
                }
                continue;
            }
            if section.id != "conversation_transcript" {
                continue;
            }
            match &section.delivery {
                SectionDelivery::DeveloperEntries(_) => {}
                SectionDelivery::UserContent(items) => {
                    for item in items {
                        let identity = match &item.content {
                            SectionContent::Transcript(record) => {
                                Some(record.diagnostic_identity())
                            }
                            SectionContent::Other(ContentItem::InputText { text }) => {
                                line_identity(text)
                            }
                            _ => None,
                        };
                        let (record_index, author) = match identity {
                            Some((index, author)) => (Some(index), author),
                            // Elastic Line caps can shorten the host header itself.
                            // Keep its observed origin without parsing the evidence body.
                            None => match &item.diagnostic_origin {
                                Some(origin) => (None, origin.author),
                                None => continue,
                            },
                        };
                        entries.push(TranscriptDiagnosticEntry {
                            section: section.id,
                            record_index,
                            author,
                            delivered_bytes: item.content.evidence_bytes(),
                            origin: item.diagnostic_origin.clone(),
                            source: item.source.clone(),
                        });
                    }
                }
                SectionDelivery::Message(message) => {
                    entries.push(TranscriptDiagnosticEntry {
                        section: section.id,
                        record_index: None,
                        author: match &message.content.item {
                            ResponseItem::AgentMessage { .. }
                            | ResponseItem::FunctionCall { .. } => "assistant",
                            _ => "other",
                        },
                        delivered_bytes: crate::budget::ByteCount::item(&message.content.item),
                        origin: message.diagnostic_origin.clone(),
                        source: message.source.clone(),
                    });
                }
            }
        }
        entries
    }
}
