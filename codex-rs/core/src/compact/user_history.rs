//! Keep selected source messages separate from both the generated handoff and
//! live user input.

use crate::context::AnsweredQuestion;
use crate::context::ContextualUserFragment;
use crate::context::is_user_authorization_message;
use crate::context_manager::ContextManager;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_history::UserHistoryMarker;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::USER_MESSAGE_BEGIN;
use codex_protocol::turn_input::TurnInput;
use codex_protocol::turn_input::TurnInputRequest;
use codex_protocol::user_input::UserInput;

fn may_have_appended_stdin(text: &str) -> bool {
    // With "-" as the prompt, exec reads stdin instead of appending it.
    // Skip a delimiter immediately after "-" but not one further on.
    let text = text.strip_prefix("-\n").unwrap_or(text);
    text.strip_suffix("\n</stdin>")
        .and_then(|body| body.split_once("\n\n<stdin>\n"))
        .is_some_and(|(_, data)| !data.trim().is_empty())
}

pub(crate) fn is_client_text(request: &TurnInputRequest) -> bool {
    let TurnInput::UserInput { content, .. } = &request.input else {
        return false;
    };
    // A delegation or automation can submit ordinary text to a root
    // thread. Check the submission, not the turn it ends up steering.
    let start = &request.start;
    if start.parent_turn_id.is_some()
        || start.root_turn_id.is_some()
        || start.initiating_agent_path.is_some()
        || !start.inherited_client_metadata.is_empty()
        || !matches!(
            start.turn_trigger.as_deref(),
            None | Some(
                "user"
                    | "queue"
                    | "exec"
                    | "composer"
                    | "composer_queue"
                    | "composer_queue_run_now"
            )
        )
    {
        return false;
    }
    // A confirmed continuation can submit text supplied by the server
    let metadata = &request.responsesapi_client_metadata;
    if [&metadata.replacement, &metadata.patch]
        .into_iter()
        .flatten()
        .any(|map| map.contains_key("misalignment_override"))
    {
        return false;
    }
    // An async reply quotes the assistant's question. On interruption
    // the composer can restore it alongside another draft.
    let (reply, _) = AnsweredQuestion::type_markers();
    let mut found = false;
    for part in content {
        match part {
            UserInput::Skill { .. } | UserInput::Mention { .. } => {}
            UserInput::Text { text, .. } => {
                // Clients can prepend open files and selected code to this
                // same text part. Don't copy or try to split such an envelope.
                if text.contains(USER_MESSAGE_BEGIN) || text.contains(reply) {
                    return false;
                }
                // With a positional prompt, exec appends piped data to the
                // same text part. A paragraph taken out of the data block
                // can read like an instruction from the user.
                if start.turn_trigger.as_deref() == Some("exec") && may_have_appended_stdin(text) {
                    return false;
                }
                found = true;
            }
            _ => return false,
        }
    }
    found
}

fn is_user_input(item: &ResponseItem, metadata: Option<&CodexHarnessMetadata>) -> bool {
    is_user_authorization_message(item)
        || (matches!(item, ResponseItem::Message { role, .. } if role == "user")
            && (crate::context_manager::is_user_turn_boundary(item)
                || metadata
                    .is_some_and(|meta| meta.client_authored || meta.user_input_order.is_some())))
}

/// Check the original order before projection. For example, rejecting an
/// audio-only correction can remove the entire message from the request.
pub(crate) fn latest_gap(history: &ContextManager) -> Option<u64> {
    let mut cutoff = history.latest_reply_order();
    let mut unknown_order = false;
    for entry in history.annotated_items().iter().rev() {
        // An older writer can append an automatic turn without a user
        // prompt. Its tools could take a reply without recording the
        // boundary, even through a nested call with an unrelated name.
        if matches!(
            entry.item,
            ResponseItem::FunctionCall { .. } | ResponseItem::CustomToolCall { .. }
        ) && entry.metadata.as_ref().and_then(|m| m.user_history)
            != Some(UserHistoryMarker::TrackedCall)
        {
            unknown_order = true;
        }
        if !is_user_input(&entry.item, entry.metadata.as_ref()) {
            continue;
        }
        let Some(meta) = entry
            .metadata
            .as_ref()
            .filter(|m| !m.inherited_user_message)
        else {
            unknown_order = true;
            continue;
        };
        let Some(order) = meta.user_input_order else {
            unknown_order = true;
            continue;
        };
        if unknown_order
            || !matches!(
                meta.user_history,
                Some(UserHistoryMarker::Prompt | UserHistoryMarker::Quotation)
            )
        {
            cutoff = cutoff.max(Some(order));
        }
    }
    cutoff
}

/// Projecting out unavailable audio can remove an entire correction but
/// leave an older, pending prompt. Keep the prompt without making it a
/// source of historical wording once a regular request has sampled it.
pub(crate) fn preserve_exclusions(
    original: &ContextManager,
    replacement: &mut [ResponseItemEnvelope],
) {
    if let Some(cutoff) = latest_gap(original) {
        for meta in replacement
            .iter_mut()
            .filter_map(|entry| entry.metadata.as_mut())
        {
            if meta.user_history == Some(UserHistoryMarker::Prompt)
                && meta.user_input_order.is_none_or(|order| order <= cutoff)
            {
                meta.user_history = None;
            }
        }
    }
}
