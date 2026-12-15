use codex_protocol::items::HookPromptItem;
use codex_protocol::items::parse_hook_prompt_fragment;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ContentItemProvenance;
use codex_protocol::models::ResponseItem;

use super::AgentMessageBoardNotification;
use super::ContextualUserFragment;
use super::GuardianBudgetOmission;
use super::GuardianRetainedInstructions;
use super::InternalModelContextFragment;
use super::RecommendedPluginsInstructions;
use super::SubagentNotification;
use super::TurnAborted;
use super::UnsupportedMedia;
use super::UserGoalUpdate;
use super::UserInstructions;
use super::UserShellCommand;
use super::world_state::AdditionalContextState;
use super::world_state::EnvironmentsState;
use crate::image_preparation::ImagePreparationError;

const CONTEXTUAL_USER_FRAGMENT_MATCHERS: &[fn(&str) -> bool] = &[
    UserInstructions::matches_text,
    EnvironmentsState::matches_text,
    AdditionalContextState::matches_user_text,
    AgentMessageBoardNotification::matches_text,
    codex_skills_extension::is_skill_prompt_fragment,
    UserShellCommand::matches_text,
    TurnAborted::matches_text,
    SubagentNotification::matches_text,
    InternalModelContextFragment::matches_text,
    // compatibility for user-role recommendation messages in existing rollouts
    RecommendedPluginsInstructions::matches_text,
    is_legacy_warning,
    is_review_output,
];

// Review mode records the reviewer's answer in a user-role message
fn is_review_output(text: &str) -> bool {
    let text = text.trim();
    text.starts_with("<user_action>")
        && text.ends_with("</user_action>")
        && text.contains("<action>review</action>")
}

// Older rollouts stored these harness warnings as user messages.
fn is_legacy_warning(text: &str) -> bool {
    let text = text.trim();
    text.starts_with("Warning: The maximum number of unified exec processes you can keep open is")
        || (text.starts_with("Warning: apply_patch was requested via ")
            && text.ends_with("Use the apply_patch tool instead of exec_command."))
        || text.starts_with(
            "Warning: Your account was flagged for potentially high-risk cyber activity",
        )
}

/// Hidden runtime context is not user authorization. Explicit user goal edits are.
pub(crate) fn is_guardian_context_message(item: &ResponseItem) -> bool {
    let ResponseItem::Message {
        role,
        content,
        internal_chat_message_metadata_passthrough: metadata,
        ..
    } = item
    else {
        return false;
    };
    if role != "user"
        || has_attributed_user_input(item)
        || UserGoalUpdate::message_text(item).is_some()
    {
        return false;
    }
    if content.iter().any(is_contextual_user_fragment) || super::CompactionSummary::is_item(item) {
        return true;
    }
    let Some(metadata) = metadata else {
        return false;
    };
    // Some older messages lack a kind or a source. Keep the legacy fallback for
    // uniformly user or unknown sources, not mixed input or attributed host
    // text.
    if content.is_empty() {
        return false;
    }
    if let Some(parts) = metadata.content_item_metadata.as_deref()
        && !parts.is_empty()
        && (parts.len() != content.len()
            || !matches!(
                parts[0].provenance,
                ContentItemProvenance::User | ContentItemProvenance::Unknown
            )
            || parts
                .iter()
                .any(|part| part.provenance != parts[0].provenance))
    {
        return true;
    }
    metadata.content_item_kinds.as_ref().is_some_and(|kinds| {
        kinds.len() == content.len()
            && kinds.iter().all(|kind| {
                matches!(
                    kind.0.as_str(),
                    GuardianRetainedInstructions::KIND | GuardianBudgetOmission::KIND
                )
            })
    })
}

pub(crate) const ATTACHMENT_DESCRIPTION: &str = "attachments.description";

pub(crate) fn user_part(kind: &ContentItemKind, part: &ContentItem) -> bool {
    matches!(
        (kind.as_str(), part),
        (
            "user.text" | codex_history::HEARTBEAT_CONTENT_KIND,
            ContentItem::InputText { .. }
        ) | ("user.image", ContentItem::InputImage { .. })
            | ("user.audio", ContentItem::InputAudio { .. })
    )
}

pub(crate) fn attachment_notice(
    kind: &ContentItemKind,
    part: &ContentItem,
    source: &ContentItemProvenance,
) -> bool {
    matches!(source, ContentItemProvenance::Harness { hook: false })
        && matches!(part, ContentItem::InputText { .. })
        && matches!(
            kind.as_str(),
            ATTACHMENT_DESCRIPTION
                | "images.unavailable"
                | ImagePreparationError::KIND
                | UnsupportedMedia::IMAGE_KIND
                | UnsupportedMedia::AUDIO_KIND
        )
}

// Even when none of the user's attachments survived preparation, the receiving
// model still needs to know why the input is missing.
pub(crate) fn attachment_feedback(item: &ResponseItem) -> bool {
    let ResponseItem::Message {
        role,
        content,
        internal_chat_message_metadata_passthrough: Some(meta),
        ..
    } = item
    else {
        return false;
    };
    let (Some(kinds), Some(parts)) = (&meta.content_item_kinds, &meta.content_item_metadata) else {
        return false;
    };
    role == "user"
        && !content.is_empty()
        && kinds.len() == content.len()
        && parts.len() == content.len()
        && content
            .iter()
            .enumerate()
            .all(|(i, part)| attachment_notice(&kinds[i], part, &parts[i].provenance))
}

/// Count older user input even if it predates explicit source metadata
pub(crate) fn has_user_classification(item: &ResponseItem) -> bool {
    let ResponseItem::Message {
        role,
        content,
        internal_chat_message_metadata_passthrough: Some(meta),
        ..
    } = item
    else {
        return false;
    };
    let Some(kinds) = meta.content_item_kinds.as_deref() else {
        return false;
    };
    let sources = meta.content_item_metadata.as_deref();
    if role != "user"
        || kinds.len() != content.len()
        || sources.is_some_and(|parts| parts.len() != content.len())
    {
        return false;
    }
    // An unavailable attachment can leave a harness notice between two parts of
    // the user's input. Count the turn without attributing the notice to the
    // user or treating a notice alone as a user prompt.
    let mut found = false;
    for (i, (kind, part)) in kinds.iter().zip(content).enumerate() {
        let source = sources.map(|parts| &parts[i].provenance);
        if source.is_some_and(|source| attachment_notice(kind, part, source)) {
            continue;
        }
        if !matches!(
            source,
            None | Some(ContentItemProvenance::User | ContentItemProvenance::Unknown)
        ) || !user_part(kind, part)
        {
            return false;
        }
        found = true;
    }
    found
}

// A message can include a host notice. Only the positively attributed parts may
// override the markers used to recognize older context.
pub(crate) fn has_attributed_user_input(item: &ResponseItem) -> bool {
    let ResponseItem::Message {
        internal_chat_message_metadata_passthrough: Some(meta),
        ..
    } = item
    else {
        return false;
    };
    has_user_classification(item)
        && meta.content_item_metadata.as_ref().is_some_and(|parts| {
            parts
                .iter()
                .all(|part| part.provenance != ContentItemProvenance::Unknown)
        })
}

/// A literal harness fragment doesn't change the source of the message. Require
/// aligned, affirmative attribution before overriding a marker.
pub(crate) fn has_user_provenance(item: &ResponseItem) -> bool {
    has_user_classification(item)
        && matches!(item, ResponseItem::Message {
            internal_chat_message_metadata_passthrough: Some(meta), ..
        } if meta.content_item_metadata.as_ref().is_some_and(|parts| {
            parts.iter().all(|part| part.provenance == ContentItemProvenance::User)
        }))
}

/// Uses host annotations rather than text markers to identify user authorization changes.
pub(crate) fn is_user_authorization_message(item: &ResponseItem) -> bool {
    let ResponseItem::Message {
        role,
        content,
        internal_chat_message_metadata_passthrough,
        ..
    } = item
    else {
        return false;
    };
    role == "user"
        && internal_chat_message_metadata_passthrough
            .as_ref()
            .and_then(|metadata| metadata.content_item_kinds.as_ref())
            .is_none_or(|kinds| {
                // Unknown, incomplete, and legacy messages remain conservative.
                kinds.is_empty()
                    || kinds.len() != content.len()
                    || kinds.iter().any(|kind| {
                        kind.0.starts_with("user.")
                            || matches!(
                                kind.0.as_str(),
                                "" | "unknown"
                                    // Media preparation can replace real user input.
                                    | ImagePreparationError::KIND
                                    | UnsupportedMedia::IMAGE_KIND
                                    | UnsupportedMedia::AUDIO_KIND
                            )
                    })
            })
}

fn is_standard_contextual_user_text(text: &str) -> bool {
    CONTEXTUAL_USER_FRAGMENT_MATCHERS
        .iter()
        .any(|matches_text| matches_text(text))
}

pub(crate) fn is_contextual_user_fragment(content_item: &ContentItem) -> bool {
    let ContentItem::InputText { text } = content_item else {
        return false;
    };
    is_contextual_user_text(text)
}

pub(crate) fn is_contextual_user_text(text: &str) -> bool {
    parse_hook_prompt_fragment(text).is_some() || is_standard_contextual_user_text(text)
}

pub(crate) fn parse_visible_hook_prompt_message(
    id: Option<&str>,
    content: &[ContentItem],
) -> Option<HookPromptItem> {
    let mut fragments = Vec::new();

    for content_item in content {
        let ContentItem::InputText { text } = content_item else {
            return None;
        };
        if let Some(fragment) = parse_hook_prompt_fragment(text) {
            fragments.push(fragment);
            continue;
        }
        if is_standard_contextual_user_text(text) {
            continue;
        }
        return None;
    }

    if fragments.is_empty() {
        return None;
    }

    Some(HookPromptItem::from_fragments(id, fragments))
}

#[cfg(test)]
#[path = "contextual_user_message_tests.rs"]
mod tests;
