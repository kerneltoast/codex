use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::ReasoningItem;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::items::WebSearchItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ContentItemProvenance;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ReasoningItemContent;
use codex_protocol::models::ReasoningItemReasoningSummary;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::WebSearchAction;
use codex_protocol::models::is_closing_media_label;
use codex_protocol::models::is_opening_media_label;
use codex_protocol::protocol::APPS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::CATALOG_APPS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::COLLABORATION_MODE_OPEN_TAG;
use codex_protocol::protocol::CONTEXT_WINDOW_GUIDANCE_OPEN_TAG;
use codex_protocol::protocol::CONTEXT_WINDOW_OPEN_TAG;
use codex_protocol::protocol::ENVIRONMENTS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::MULTI_AGENT_MODE_OPEN_TAG;
use codex_protocol::protocol::PLUGINS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::REALTIME_CONVERSATION_OPEN_TAG;
use codex_protocol::protocol::SKILLS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::TOOLS_OPEN_TAG;
use codex_protocol::user_input::UserInput;
use tracing::warn;
use uuid::Uuid;

use crate::context::APPROVED_COMMAND_PREFIX_SAVED_MESSAGE_PREFIX;
use crate::context::is_contextual_user_fragment;
use crate::context::parse_visible_hook_prompt_message;
use crate::web_search::web_search_action_detail;

const CONTEXTUAL_DEVELOPER_PREFIXES: &[&str] = &[
    "<permissions instructions>",
    APPROVED_COMMAND_PREFIX_SAVED_MESSAGE_PREFIX,
    "<model_switch>",
    "<managed_developer_instructions>",
    "<persistent_mode>",
    APPS_INSTRUCTIONS_OPEN_TAG,
    CATALOG_APPS_INSTRUCTIONS_OPEN_TAG,
    COLLABORATION_MODE_OPEN_TAG,
    "<multi_agent_role>",
    MULTI_AGENT_MODE_OPEN_TAG,
    ENVIRONMENTS_INSTRUCTIONS_OPEN_TAG,
    "<git_attribution>",
    PLUGINS_INSTRUCTIONS_OPEN_TAG,
    REALTIME_CONVERSATION_OPEN_TAG,
    SKILLS_INSTRUCTIONS_OPEN_TAG,
    TOOLS_OPEN_TAG,
    "<personality_spec>",
    // Keep recognizing token-budget wrappers persisted by older versions.
    "<token_budget>",
    CONTEXT_WINDOW_OPEN_TAG,
    CONTEXT_WINDOW_GUIDANCE_OPEN_TAG,
    "<rollout_budget>",
];

pub(crate) fn is_contextual_user_message_content(message: &[ContentItem]) -> bool {
    message.iter().any(is_contextual_user_fragment)
}

/// Classifies each fragment for rollback. A catalog heading can change while its
/// harness-owned kind stays stable. Older messages only carry the literal text.
pub(crate) fn contextual_dev_fragments<'a>(
    message: &'a [ContentItem],
    kinds: &'a [ContentItemKind],
) -> impl Iterator<Item = bool> + 'a {
    message.iter().enumerate().map(|(index, item)| {
        kinds
            .get(index)
            .is_some_and(|kind| kind.0 == crate::context::SAVED_PREFIX_KIND)
            || is_contextual_dev_fragment(item)
    })
}

fn is_contextual_dev_fragment(content_item: &ContentItem) -> bool {
    let ContentItem::InputText { text } = content_item else {
        return false;
    };

    let trimmed = text.trim_start();
    CONTEXTUAL_DEVELOPER_PREFIXES.iter().any(|prefix| {
        trimmed
            .get(..prefix.len())
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix))
    })
}

pub(crate) fn is_media_label(message: &[ContentItem], index: usize) -> bool {
    let ContentItem::InputText { text } = &message[index] else {
        return false;
    };
    message
        .get(index + 1)
        .is_some_and(|part| is_opening_media_label(text, part))
        || index
            .checked_sub(1)
            .and_then(|i| message.get(i))
            .is_some_and(|part| is_closing_media_label(text, part))
}

// The role also carries context and hook output. A known user part doesn't make
// adjacent notices or private context user instructions. Keep the original
// indices for callers that copy the annotations.
pub(crate) fn user_message_parts(
    item: &ResponseItem,
) -> Option<impl Iterator<Item = (usize, &ContentItem)> + Clone> {
    let ResponseItem::Message {
        role,
        content,
        internal_chat_message_metadata_passthrough: metadata,
        ..
    } = item
    else {
        return None;
    };
    if role != "user" || crate::context::CompactionSummary::is_item(item) {
        return None;
    }
    let kinds = metadata
        .as_ref()
        .and_then(|m| m.content_item_kinds.as_deref())
        .filter(|p| !p.is_empty());
    let sources = metadata
        .as_ref()
        .and_then(|m| m.content_item_metadata.as_deref())
        .filter(|p| !p.is_empty());
    if kinds.is_some_and(|p| p.len() != content.len())
        || sources.is_some_and(|p| p.len() != content.len())
    {
        return None;
    }
    if crate::context::UserGoalUpdate::message_text(item).is_some() {
        return None;
    }
    // A truncation notice has its own source even in a legacy message. Keep the
    // remaining unclassified parts on the historical path.
    let has_user = sources.is_some_and(|parts| {
        parts
            .iter()
            .any(|part| part.provenance == ContentItemProvenance::User)
    });
    let contextual = is_contextual_user_message_content(content);
    let parts = content.iter().enumerate().filter(move |&(i, part)| {
        let kind = kinds.map(|kinds| &kinds[i]);
        let user_kind = kind.is_some_and(|kind| crate::context::user_part(kind, part));
        let unknown = kind.is_none_or(|kind| matches!(kind.as_str(), "" | "unknown"));
        match sources.map(|sources| &sources[i].provenance) {
            Some(ContentItemProvenance::User) => user_kind || unknown && !contextual,
            None | Some(ContentItemProvenance::Unknown) => {
                !has_user && (user_kind || unknown && !contextual) && !is_media_label(content, i)
            }
            _ => false,
        }
    });
    // A client can submit an empty turn. Don't synthesize one when projecting a
    // nonempty message leaves only host-generated parts.
    (content.is_empty() || parts.clone().next().is_some()).then_some(parts)
}

fn parse_user_message<'a>(
    parts: impl Iterator<Item = (usize, &'a ContentItem)>,
) -> UserMessageItem {
    let mut content: Vec<UserInput> = Vec::new();

    for (_, content_item) in parts {
        match content_item {
            ContentItem::InputText { text } => {
                content.push(UserInput::Text {
                    text: text.clone(),
                    // Model input content does not carry UI element ranges.
                    text_elements: Vec::new(),
                });
            }
            ContentItem::InputImage { image, detail } => {
                content.push(UserInput::Image {
                    image: image.clone(),
                    detail: *detail,
                });
            }
            ContentItem::InputAudio { audio } => {
                content.push(UserInput::Audio {
                    audio: audio.clone(),
                });
            }
            ContentItem::OutputText { text, .. } => {
                warn!("Output text in user message: {}", text);
            }
        }
    }

    UserMessageItem::new(&content)
}

fn parse_agent_message(
    id: Option<&str>,
    message: &[ContentItem],
    phase: Option<MessagePhase>,
) -> AgentMessageItem {
    let mut content: Vec<AgentMessageContent> = Vec::new();
    for content_item in message.iter() {
        match content_item {
            ContentItem::InputText { text } | ContentItem::OutputText { text, .. } => {
                content.push(AgentMessageContent::Text { text: text.clone() });
            }
            _ => {
                warn!(
                    "Unexpected content item in agent message: {:?}",
                    content_item
                );
            }
        }
    }
    let id = id
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    AgentMessageItem {
        moderation: None,
        id,
        content,
        phase,
        memory_citation: None,
        delivery: None,
        questions: None,
    }
}

pub fn parse_turn_item(item: &ResponseItem) -> Option<TurnItem> {
    match item {
        ResponseItem::Message {
            role,
            content,
            id,
            phase,
            ..
        } => match role.as_str() {
            "user" => {
                if let Some(parts) = user_message_parts(item) {
                    return Some(TurnItem::UserMessage(parse_user_message(parts)));
                }
                if !codex_protocol::items::can_contain_hook_prompt(item) {
                    return None;
                }
                parse_visible_hook_prompt_message(id.as_deref(), content).map(TurnItem::HookPrompt)
            }
            "assistant" => Some(TurnItem::AgentMessage(parse_agent_message(
                id.as_deref(),
                content,
                phase.clone(),
            ))),
            "system" => None,
            _ => None,
        },
        ResponseItem::Reasoning {
            id,
            summary,
            content,
            ..
        } => {
            let summary_text = summary
                .iter()
                .map(|entry| match entry {
                    ReasoningItemReasoningSummary::SummaryText { text } => text.clone(),
                })
                .collect();
            let raw_content = content
                .clone()
                .unwrap_or_default()
                .into_iter()
                .map(|entry| match entry {
                    ReasoningItemContent::ReasoningText { text }
                    | ReasoningItemContent::Text { text } => text,
                })
                .collect();
            Some(TurnItem::Reasoning(ReasoningItem {
                id: id.as_deref().unwrap_or_default().to_string(),
                summary_text,
                raw_content,
            }))
        }
        ResponseItem::WebSearchCall { id, action, .. } => {
            let (action, query) = match action {
                Some(action) => (action.clone(), web_search_action_detail(action)),
                None => (WebSearchAction::Other, String::new()),
            };
            Some(TurnItem::WebSearch(WebSearchItem {
                id: id.as_deref().unwrap_or_default().to_string(),
                query,
                action,
                results: None,
            }))
        }
        ResponseItem::ImageGenerationCall {
            id,
            status,
            revised_prompt,
            result,
            ..
        } => Some(TurnItem::ImageGeneration(
            codex_protocol::items::ImageGenerationItem {
                id: id.as_deref()?.to_string(),
                status: status.clone(),
                revised_prompt: revised_prompt.clone(),
                result: result.clone(),
                saved_path: None,
            },
        )),
        _ => None,
    }
}

#[cfg(test)]
#[path = "event_mapping_tests.rs"]
mod tests;
