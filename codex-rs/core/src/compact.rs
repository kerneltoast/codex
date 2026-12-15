use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use crate::Prompt;
use crate::client::ModelClientSession;
use crate::client::SamplingOptions;
use crate::client_common::ResponseEvent;
use crate::client_common::SamplingEvent;
use crate::compact::summary::ChildCompactionBudget;
use crate::compact::summary::SummaryOutput;
use crate::compact_pending_input::PendingInput;
use crate::compact_remote_v2::retained_client_items;
#[cfg(test)]
use crate::context::BaseInstructionsFragment;
use crate::context::CompactionSummary;
use crate::context::ContextualUserFragment;
use crate::context::world_state::ActiveInputContext;
use crate::context::world_state::WorldState;
#[cfg(test)]
use crate::context::world_state::WorldStateSnapshot;
use crate::context::world_state::split_prefix_updates;
use crate::context_manager::ContextManager;
use crate::context_manager::updates::merge_world_state_updates;
use crate::hook_runtime::PostCompactHookOutcome;
use crate::hook_runtime::PreCompactHookOutcome;
use crate::hook_runtime::run_post_compact_hooks;
use crate::hook_runtime::run_pre_compact_hooks;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::responses_metadata::CompactionTurnMetadata;
use crate::responses_retry::ResponsesStreamRequest;
use crate::responses_retry::ResponsesStreamRetryState;
use crate::responses_retry::handle_response_stream_error;
use crate::responses_retry::terminal_error_event;
use crate::session::CompactedHistoryInstallation;
use crate::session::CompactionPrefix;
use crate::session::FileAudioDurations;
use crate::session::PrefixCompactionInstallation;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::state::AutoCompactWindowIds;
use codex_analytics::CodexCompactionEvent;
use codex_analytics::CompactionImplementation;
use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::CompactionStatus;
use codex_analytics::CompactionStrategy;
use codex_analytics::CompactionTrigger;
use codex_analytics::now_unix_seconds;
use codex_async_utils::OrCancelExt;
use codex_context_fragments::AnnotatedContent;
use codex_context_fragments::set_annotated_content;
use codex_context_fragments::truncate_annotated_text;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::ContextCompactionItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_rollout_trace::InferenceTraceContext;
use codex_utils_output_truncation::approx_token_count;

mod foreground;
#[path = "compact_summary.rs"]
pub(crate) mod summary;
pub(crate) mod user_history;

pub use codex_prompts::SUMMARIZATION_PROMPT;
pub use codex_prompts::SUMMARY_PREFIX;
const COMPACT_USER_MESSAGE_MAX_TOKENS: usize = 20_000;

/// Thread-local policy that preserves inherited context without changing model or skill budgets.
/// Insert into `StartThreadOptions::thread_extension_init` to disable automatic compaction.
pub struct AutoCompactionDisabled;

/// Metadata for a new compaction checkpoint, kept separate from its replacement history.
///
/// `Session::replace_compacted_history` assigns missing item IDs before constructing the persisted
/// `CompactedItem`, ensuring the live and persisted histories remain identical.
pub(crate) struct CompactedHistoryMetadata {
    pub(crate) message: String,
    pub(crate) window_number: u64,
    pub(crate) window_ids: AutoCompactWindowIds,
    pub(crate) compaction_response_id: Option<String>,
    pub(crate) compaction_model_hash: Option<String>,
    pub(crate) reviewer_compaction_hash: Option<String>,
}

/// Renders the window prefix and ordinary context with their comparison baseline.
#[cfg(test)]
pub(crate) async fn build_compaction_replacement_history(
    sess: &Session,
    step_context: &StepContext,
    world_state: &WorldState,
    compacted_history: Vec<ResponseItemEnvelope>,
) -> (Vec<ResponseItemEnvelope>, WorldStateSnapshot) {
    let (updates, snapshot) = sess
        .build_initial_context_with_world_state(step_context, world_state)
        .await;
    let (prefix, context) = split_prefix_updates(updates);
    let context = merge_world_state_updates(context);
    (
        assemble_compaction_history(compacted_history, prefix, context),
        snapshot,
    )
}

#[cfg(test)]
fn assemble_compaction_history(
    compacted_history: Vec<ResponseItemEnvelope>,
    prefix: Vec<ResponseItem>,
    context: Vec<ResponseItem>,
) -> Vec<ResponseItemEnvelope> {
    let history = insert_initial_context_before_last_real_user_or_summary(
        compacted_history,
        context.into_iter().map(ResponseItemEnvelope::new).collect(),
    );
    prefix
        .into_iter()
        .map(ResponseItemEnvelope::new)
        .chain(history)
        .collect()
}

pub(crate) async fn run_inline_auto_compact_task(
    sess: Arc<Session>,
    step_context: Arc<StepContext>,
    replacement_step_context: Arc<StepContext>,
    world_state: Arc<WorldState>,
    reason: CompactionReason,
    phase: CompactionPhase,
) -> CodexResult<bool> {
    run_compact_task_inner(
        sess,
        step_context,
        replacement_step_context,
        world_state,
        CompactionTurnMetadata::new(
            CompactionTrigger::Auto,
            reason,
            CompactionImplementation::Responses,
            phase,
        ),
    )
    .await
}

pub(crate) async fn run_compact_task(
    sess: Arc<Session>,
    step_context: Arc<StepContext>,
    world_state: Arc<WorldState>,
) -> CodexResult<()> {
    run_compact_task_inner(
        sess.clone(),
        Arc::clone(&step_context),
        step_context,
        world_state,
        CompactionTurnMetadata::new(
            CompactionTrigger::Manual,
            CompactionReason::UserRequested,
            CompactionImplementation::Responses,
            CompactionPhase::StandaloneTurn,
        ),
    )
    .await?;
    Ok(())
}

async fn run_compact_task_inner(
    sess: Arc<Session>,
    step_context: Arc<StepContext>,
    replacement_step_context: Arc<StepContext>,
    world_state: Arc<WorldState>,
    compaction_metadata: CompactionTurnMetadata,
) -> CodexResult<bool> {
    let turn_context = Arc::clone(&step_context.turn);
    let trigger = compaction_metadata.trigger();
    let reason = compaction_metadata.reason();
    let phase = compaction_metadata.phase();
    let attempt = CompactionAnalyticsAttempt::begin(
        sess.as_ref(),
        turn_context.as_ref(),
        trigger,
        reason,
        CompactionImplementation::Responses,
        phase,
    )
    .await;
    let pre_compact_outcome = run_pre_compact_hooks(&sess, &turn_context, trigger).await;
    match pre_compact_outcome {
        PreCompactHookOutcome::Continue => {}
        PreCompactHookOutcome::Stopped => {
            let error = CodexErr::TurnAborted;
            attempt
                .track(
                    sess.as_ref(),
                    CompactionStatus::Interrupted,
                    Some(&error),
                    CompactionAnalyticsDetails::default(),
                )
                .await;
            return Err(error);
        }
    }
    let result = run_compact_task_inner_impl(
        Arc::clone(&sess),
        step_context,
        replacement_step_context,
        world_state,
        compaction_metadata,
    )
    .await;
    let status = compaction_status_from_result(&result);
    let codex_error = result.as_ref().err();
    if result.is_ok() {
        let post_compact_outcome = run_post_compact_hooks(&sess, &turn_context, trigger).await;
        if let PostCompactHookOutcome::Stopped = post_compact_outcome {
            attempt
                .track(
                    sess.as_ref(),
                    status,
                    codex_error,
                    CompactionAnalyticsDetails::default(),
                )
                .await;
            return Err(CodexErr::TurnAborted);
        }
    }
    attempt
        .track(
            sess.as_ref(),
            status,
            codex_error,
            CompactionAnalyticsDetails::default(),
        )
        .await;
    // Keep an installed checkpoint and its analytics. An inline stop hands control
    // back to the root if the deadline permits its final answer.
    let result = sess.finish_compaction(&turn_context, phase, result.map(|_| true));
    if let Err(err) = &result
        && !matches!(phase, CompactionPhase::PostTurn)
        && !matches!(err.details(), CodexErrorDetails::Interrupted)
        && !crate::tasks::ends_turn_as_interrupted(err)
    {
        sess.track_turn_codex_error(turn_context.as_ref(), err);
        // Pre-turn failures are reported after preserving the incoming prompt.
        if !matches!(phase, CompactionPhase::PreTurn) {
            let event = EventMsg::Error(terminal_error_event(err, /*message_prefix*/ None));
            sess.send_event(&turn_context, event).await;
        }
    }
    result
}

async fn run_compact_task_inner_impl(
    sess: Arc<Session>,
    step_context: Arc<StepContext>,
    replacement_step_context: Arc<StepContext>,
    world_state: Arc<WorldState>,
    compaction_metadata: CompactionTurnMetadata,
) -> CodexResult<()> {
    let step_context = sess.capture_latest_reasoning_effort(&step_context).await?;
    let turn_context = Arc::clone(&step_context.turn);
    let budget = ChildCompactionBudget::for_step(&replacement_step_context);
    if let Some(budget) = budget {
        budget.check_window()?;
    }
    let mut request = crate::hook_runtime::sampling::SamplingRequest::new(
        codex_hooks::SamplingKind::ForegroundCompaction,
    );
    let compaction_item = TurnItem::ContextCompaction(ContextCompactionItem::new());
    let defer_start = sess.defer_compaction_start(&turn_context, compaction_metadata.phase());
    if !defer_start {
        sess.emit_turn_item_started(&turn_context, &compaction_item)
            .await;
    }
    let (mut history, request_effort) = sess.capture_compaction_history(&step_context).await;
    let prefix = CompactionPrefix::capture(&history, sess.services.model_client.auth_owner());
    let responses_metadata = sess
        .compaction_responses_metadata(&step_context, compaction_metadata)
        .await;
    let mut writer =
        foreground::LocalSummary::prepare(&sess, &step_context, &world_state, &mut history, budget)
            .await;
    let mut retry_state = ResponsesStreamRetryState::default();
    // Reuse the routing and WebSocket state across retries of this request
    let mut client_session = sess.services.model_client.new_session();
    let ((summary_text, selection), response_id) = loop {
        let result = drain_to_completed(
            &mut request,
            &sess,
            &step_context,
            &mut client_session,
            &responses_metadata,
            &writer.prompt,
            request_effort.as_ref(),
        )
        .await;
        if !request.output_started()
            && let Err(error) = &result
            && writer.retry_audio(error.details(), turn_context.history_sequence_at_start)
        {
            client_session.discard_websocket_continuation("audio_retry");
            continue;
        }
        match result {
            Ok(response) => {
                let summary = writer.request.finish(
                    response.output,
                    &response.response_id,
                    &sess,
                    &turn_context,
                )?;
                break (summary, response.response_id);
            }
            Err(e) if matches!(e.details(), CodexErrorDetails::ContextWindowExceeded) => {
                if request.output_started() || !writer.omit_optional_context() {
                    return Err(e);
                }
                client_session.discard_websocket_continuation("compaction_reuse_overflow");
            }
            Err(e) => {
                handle_response_stream_error(
                    &mut retry_state,
                    e,
                    &mut client_session,
                    &sess,
                    &step_context,
                    ResponsesStreamRequest::LocalCompaction(compaction_metadata.phase()),
                )
                .or_cancel(&step_context.turn_cancellation)
                .await??;
            }
        }
    };

    let mut summary = ContextualUserFragment::into(CompactionSummary::new(&summary_text));
    summary.set_turn_id_if_missing(&turn_context.sub_id);
    let custom = !writer.request.uses_structured_history();
    let new_history = foreground::replacement(&sess, &history, summary, custom, budget);
    let rendered = world_state.render_full_with_host_roster().await;
    // The completed summary keeps its original request effort. The replacement window
    // starts with any newer effort accepted while that summary was being generated.
    let replacement_step_context = sess
        .capture_latest_reasoning_effort(&replacement_step_context)
        .await?;
    let (updates, world_state_baseline) = sess
        .assemble_initial_context(
            &replacement_step_context,
            rendered,
            /*next_window*/ None,
        )
        .await;
    let (prefix_context, context) = split_prefix_updates(updates);
    let model_info = turn_context.model_info();
    let replacement_plan = selection
        .prepare_local(
            &sess,
            &replacement_step_context,
            &new_history,
            &history.file_audio_durations,
        )
        .await;
    let installed = sess
        .replace_compacted_history(
            new_history,
            replacement_step_context.to_turn_context_item(),
            world_state_baseline,
            /*rejected_audio_file_ids*/ Default::default(),
            CompactedHistoryInstallation::Prefix(PrefixCompactionInstallation {
                prefix,
                message: if custom { summary_text } else { String::new() },
                retained_images: None,
                replacement_plan,
                clipped_output: None,
                prefix_context,
                initial_context: merge_world_state_updates(context)
                    .into_iter()
                    .map(ResponseItemEnvelope::new)
                    .collect(),
                prepared: false,
                window_prefix_ids: world_state.window_prefix_ids().collect(),
                reset_world_state_sections: world_state
                    .full_context_excluded_section_ids()
                    .collect(),
                model_info,
                compaction_response_id: response_id,
                reviewer_compaction_hash: None,
                turn_context: &turn_context,
                started_item: defer_start.then_some(&compaction_item),
            }),
        )
        .await?;
    if !installed {
        return Err(CodexErr::TurnAborted);
    }
    sess.recompute_compacted_usage(&replacement_step_context)
        .await;

    sess.emit_turn_item_completed(&turn_context, compaction_item)
        .await;
    Ok(())
}

pub(crate) struct CompactionAnalyticsAttempt {
    thread_id: String,
    turn_id: String,
    trigger: CompactionTrigger,
    reason: CompactionReason,
    implementation: CompactionImplementation,
    phase: CompactionPhase,
    active_context_tokens_before: i64,
    started_at: u64,
    start_instant: Instant,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct CompactionAnalyticsDetails {
    pub(crate) active_context_tokens_before: Option<i64>,
    pub(crate) retained_image_count: Option<usize>,
    pub(crate) compaction_summary_tokens: Option<i64>,
    pub(crate) cached_input_tokens: Option<i64>,
    pub(crate) cache_write_input_tokens: Option<i64>,
}

impl CompactionAnalyticsAttempt {
    pub(crate) async fn begin(
        sess: &Session,
        turn_context: &TurnContext,
        trigger: CompactionTrigger,
        reason: CompactionReason,
        implementation: CompactionImplementation,
        phase: CompactionPhase,
    ) -> Self {
        let active_context_tokens_before = sess.get_total_token_usage().await;
        Self {
            thread_id: sess.thread_id.to_string(),
            turn_id: turn_context.sub_id.clone(),
            trigger,
            reason,
            implementation,
            phase,
            active_context_tokens_before,
            started_at: now_unix_seconds(),
            start_instant: Instant::now(),
        }
    }

    pub(crate) async fn track(
        self,
        sess: &Session,
        status: CompactionStatus,
        codex_error: Option<&CodexErr>,
        details: CompactionAnalyticsDetails,
    ) {
        let CompactionAnalyticsDetails {
            active_context_tokens_before,
            retained_image_count,
            compaction_summary_tokens,
            cached_input_tokens,
            cache_write_input_tokens,
        } = details;
        let active_context_tokens_before =
            active_context_tokens_before.unwrap_or(self.active_context_tokens_before);
        let active_context_tokens_after = sess.get_total_token_usage().await;
        sess.services
            .analytics_events_client
            .track_compaction(CodexCompactionEvent {
                thread_id: self.thread_id,
                turn_id: self.turn_id,
                trigger: self.trigger,
                reason: self.reason,
                implementation: self.implementation,
                phase: self.phase,
                strategy: CompactionStrategy::Memento,
                status,
                codex_error_kind: codex_error.map(Into::into),
                codex_error_http_status_code: codex_error
                    .and_then(CodexErr::http_status_code_value),
                usage_limit_window_minutes: codex_error.and_then(|error| match error.details() {
                    CodexErrorDetails::UsageLimitReached(error) => error.limit_window_minutes,
                    _ => None,
                }),
                active_context_tokens_before,
                active_context_tokens_after,
                retained_image_count,
                compaction_summary_tokens,
                cached_input_tokens,
                cache_write_input_tokens,
                started_at: self.started_at,
                completed_at: now_unix_seconds(),
                duration_ms: Some(
                    u64::try_from(self.start_instant.elapsed().as_millis()).unwrap_or(u64::MAX),
                ),
            });
    }
}

pub(crate) fn compaction_status_from_result<T>(result: &CodexResult<T>) -> CompactionStatus {
    match result {
        Ok(_) => CompactionStatus::Completed,
        Err(err)
            if matches!(
                err.details(),
                CodexErrorDetails::Interrupted | CodexErrorDetails::SessionBudgetExceeded
            ) || crate::tasks::ends_turn_as_interrupted(err) =>
        {
            CompactionStatus::Interrupted
        }
        Err(_) => CompactionStatus::Failed,
    }
}

pub fn content_items_to_text(content: &[ContentItem]) -> Option<String> {
    let mut pieces = Vec::new();
    for item in content {
        match item {
            ContentItem::InputText { text } | ContentItem::OutputText { text, .. } => {
                if !text.is_empty() {
                    pieces.push(text.as_str());
                }
            }
            ContentItem::InputImage { .. } | ContentItem::InputAudio { .. } => {}
        }
    }
    if pieces.is_empty() {
        None
    } else {
        Some(pieces.join("\n"))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CompactedUserMessage<'a> {
    // Flattened text is only for budgeting and recognizing summaries. The
    // output is built from original parts, never reconstructed from this text.
    // Borrow from the history snapshot until selected output is materialized.
    message: String,
    original: &'a ResponseItem,
    harness_metadata: Option<&'a CodexHarnessMetadata>,
}

#[cfg(test)]
pub(crate) fn collect_user_messages(items: &[ResponseItem]) -> Vec<CompactedUserMessage<'_>> {
    items
        .iter()
        .filter_map(|item| compacted_user_message(item, /*harness_metadata*/ None))
        .collect()
}

fn annotated_user_messages(
    items: &[ResponseItemEnvelope],
) -> impl DoubleEndedIterator<Item = (usize, CompactedUserMessage<'_>)> {
    items.iter().enumerate().filter_map(|(position, envelope)| {
        let message = compacted_user_message(&envelope.item, envelope.metadata.as_ref())?;
        Some((position, message))
    })
}

fn compacted_user_message<'a>(
    item: &'a ResponseItem,
    harness_metadata: Option<&'a CodexHarnessMetadata>,
) -> Option<CompactedUserMessage<'a>> {
    let Some(TurnItem::UserMessage(user)) = crate::event_mapping::parse_turn_item(item) else {
        return None;
    };
    let message = user.message();
    if CompactionSummary::is_item(item) {
        return None;
    }
    Some(CompactedUserMessage {
        message,
        original: item,
        harness_metadata,
    })
}

pub(crate) fn is_summary_message(message: &str) -> bool {
    [SUMMARY_PREFIX, codex_prompts::LEGACY_SUMMARY_PREFIX]
        .iter()
        .any(|prefix| {
            message
                .strip_prefix(prefix)
                .is_some_and(|text| text.starts_with('\n'))
        })
}

pub(crate) fn is_real_user_or_agent_message(item: &ResponseItem) -> bool {
    if let ResponseItem::AgentMessage { content, .. } = item {
        return !matches!(
            content.first(),
            Some(AgentMessageInputContent::InputText { text })
                if text.starts_with("Message Type: FINAL_ANSWER\n")
        );
    }
    matches!(item, ResponseItem::Message { role, .. } if role == "user")
        && !CompactionSummary::is_item(item)
        && matches!(
            crate::event_mapping::parse_turn_item(item),
            Some(TurnItem::UserMessage(_))
        )
}

/// Inserts canonical initial context into compacted replacement history at the
/// model-expected boundary.
///
/// Placement rules:
/// - Prefer immediately before the last real user, agent message, or retained standalone output.
/// - If no real user messages remain, insert before the compaction summary so
///   the summary stays last.
/// - If there are no user messages, insert before the last compaction item so
///   that item remains last (remote compaction may return only compaction items).
/// - If there are no user messages or compaction items, append the context.
pub(crate) fn insert_initial_context_before_last_real_user_or_summary(
    mut compacted_history: Vec<ResponseItemEnvelope>,
    initial_context: Vec<ResponseItemEnvelope>,
) -> Vec<ResponseItemEnvelope> {
    let mut last_user_or_summary_index = None;
    let mut last_real_user_index = None;
    for (i, item) in compacted_history.iter().enumerate().rev() {
        if crate::compact_retained_tool_outputs::is_retained_tool_output(item)
            || is_real_user_or_agent_message(&item.item)
        {
            last_real_user_index = Some(i);
            break;
        }
        // Older summaries have a user role and may lack a content kind
        if CompactionSummary::is_item(&item.item)
            || matches!(
                crate::event_mapping::parse_turn_item(&item.item),
                Some(TurnItem::UserMessage(_))
            )
        {
            last_user_or_summary_index.get_or_insert(i);
        }
    }
    let last_compaction_index = compacted_history
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, item)| {
            matches!(
                &item.item,
                ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
            )
            .then_some(i)
        });
    let insertion_index = last_real_user_index
        .or(last_user_or_summary_index)
        .or(last_compaction_index);

    // Re-inject canonical context from the current session since we stripped it
    // from the pre-compaction history. Prefer placing it before the last real
    // user message; if there is no real user message left, place it before the
    // summary or compaction item so the compaction item remains last.
    if let Some(insertion_index) = insertion_index {
        compacted_history.splice(insertion_index..insertion_index, initial_context);
    } else {
        compacted_history.extend(initial_context);
    }

    compacted_history
}

pub(crate) fn build_compacted_history(
    history: &ContextManager,
    summary_text: &str,
) -> Vec<ResponseItemEnvelope> {
    build_compacted_history_with_limit(
        &ActiveInputContext::from_history(history),
        history.annotated_items(),
        summary_text,
        COMPACT_USER_MESSAGE_MAX_TOKENS,
        &history.file_audio_durations,
    )
}

fn build_compacted_history_with_limit(
    active: &ActiveInputContext<'_>,
    items: &[ResponseItemEnvelope],
    summary_text: &str,
    max_tokens: usize,
    audio_durations: &FileAudioDurations,
) -> Vec<ResponseItemEnvelope> {
    // Checkpoints without replacement items predate the sampling boundary. Use
    // the original retention policy to reconstruct them.
    let mut selected = retained_local_messages(items, max_tokens, audio_durations, None);
    active.retain(items, &mut selected);
    let mut history: Vec<_> = selected.into_values().collect();

    let summary_text = if summary_text.is_empty() {
        "(no summary available)".to_string()
    } else {
        summary_text.to_string()
    };

    history.push(CompactionSummary::envelope(ContextualUserFragment::into(
        CompactionSummary::new(summary_text),
    )));

    history
}

fn retained_local_messages(
    items: &[ResponseItemEnvelope],
    max_tokens: usize,
    audio_durations: &FileAudioDurations,
    pending: Option<&PendingInput>,
) -> BTreeMap<usize, ResponseItemEnvelope> {
    // An injected user message can qualify under both budgets. Its position
    // identifies the occurrence even if another message has the same client ID.
    let mut selected = retained_client_items(
        items,
        audio_durations,
        |envelope| envelope.is_always_retained() && !CompactionSummary::is_item(&envelope.item),
        /*window_features*/ None,
    );
    if max_tokens > 0 {
        let mut remaining = max_tokens;
        for (position, message) in annotated_user_messages(items).rev() {
            if remaining == 0 {
                break;
            }
            let tokens = approx_token_count(&message.message);
            let ResponseItem::Message {
                id,
                content,
                internal_chat_message_metadata_passthrough,
                ..
            } = message.original
            else {
                continue;
            };
            // A user already selected by retained_client_items is explicitly pinned.
            if selected.contains_key(&position)
                || pending.is_some_and(|input| input.contains(position))
            {
                continue;
            }
            let mut harness_metadata = message.harness_metadata.cloned();
            if let Some(metadata) = &mut harness_metadata {
                metadata.file_audio_transcripts.clear();
                metadata.inline_audio_transcripts.clear();
            }
            let Some(parts) = crate::event_mapping::user_message_parts(message.original) else {
                continue;
            };
            let preserve_content = tokens <= remaining
                && parts.clone().count() == content.len()
                && content
                    .iter()
                    .all(|part| matches!(part, ContentItem::InputText { .. }));
            let mut item = ResponseItem::Message {
                status: None,
                encrypted_content: None,
                id: id.clone(),
                role: "user".to_owned(),
                content: if preserve_content {
                    content.clone()
                } else {
                    Vec::new()
                },
                phase: None,
                internal_chat_message_metadata_passthrough:
                    internal_chat_message_metadata_passthrough.clone(),
            };
            if !preserve_content {
                // Select text and its annotations by the same source index.
                // Do not clone discarded images/audio or infer their text's source.
                let metadata = internal_chat_message_metadata_passthrough.as_ref();
                let mut parts: Vec<_> = parts
                    // Older clients attributed local file labels to the user.
                    // Drop the labels before removing the adjacent media.
                    .filter(|(index, _)| !crate::event_mapping::is_media_label(content, *index))
                    .filter_map(|(index, part)| {
                        let ContentItem::InputText { text } = part else {
                            return None;
                        };
                        let kind = metadata
                            .and_then(|metadata| metadata.content_item_kinds.as_ref())
                            .and_then(|kinds| kinds.get(index))
                            .cloned()
                            .unwrap_or_else(|| ContentItemKind("unknown".to_string()));
                        let source = metadata
                            .and_then(|metadata| metadata.content_item_metadata.as_ref())
                            .and_then(|sources| sources.get(index))
                            .cloned()
                            .unwrap_or_default();
                        Some(AnnotatedContent::text(text, kind, source))
                    })
                    .collect();
                if parts.is_empty() {
                    // Preserve the existing empty-text fallback for media-only input.
                    parts.push(AnnotatedContent::new(
                        ContentItem::InputText {
                            text: String::new(),
                        },
                        ContentItemKind("unknown".to_string()),
                    ));
                }
                set_annotated_content(&mut item, truncate_annotated_text(parts, remaining));
            }
            if tokens > remaining
                && let Some(metadata) = &mut harness_metadata
            {
                metadata.mark_retained_sources_incomplete();
            }
            selected.insert(
                position,
                ResponseItemEnvelope {
                    item,
                    metadata: harness_metadata,
                },
            );
            remaining = remaining.saturating_sub(tokens);
        }
    }
    selected
}

struct CompactionResponse {
    response_id: String,
    output: SummaryOutput,
}

async fn drain_to_completed(
    request: &mut crate::hook_runtime::sampling::SamplingRequest,
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    client_session: &mut ModelClientSession,
    responses_metadata: &CodexResponsesMetadata,
    prompt: &Arc<Prompt>,
    request_effort: Option<&codex_protocol::openai_models::ReasoningEffort>,
) -> CodexResult<CompactionResponse> {
    let turn_context = step_context.turn.as_ref();
    let settings = step_context.compaction_settings();
    let mut includes_reasoning = turn_context.model_info().use_responses_lite;
    let cancellation = &step_context.turn_cancellation;
    let mut stream = request
        .open(
            sess,
            step_context,
            &turn_context.model_info().slug,
            cancellation,
            client_session.open_model_response(
                prompt,
                turn_context.model_info(),
                &turn_context.session_telemetry,
                SamplingOptions {
                    reasoning_effort: request_effort.cloned(),
                    selected_reasoning_effort: settings.effective_reasoning_effort(),
                    reasoning_summary: turn_context.reasoning_summary(),
                    service_tier: turn_context.config.service_tier.clone(),
                },
                responses_metadata,
                // Rollout tracing currently models remote compaction only; local compaction streams
                // are left untraced until the reducer has a first-class local compaction lifecycle.
                &InferenceTraceContext::disabled(),
            ),
        )
        .or_cancel(cancellation)
        .await??;
    let mut output = Vec::new();
    loop {
        let Some(SamplingEvent { event, hook_output }) = stream.next_for_turn(cancellation).await
        else {
            return Err(CodexErr::Stream(
                "stream closed before response.completed".into(),
            ));
        };
        match event {
            // Keep each attempt isolated until the response completes successfully.
            Ok(ResponseEvent::OutputItemDone(item)) => output.push(item),
            Ok(ResponseEvent::ServerReasoningIncluded(included)) => {
                includes_reasoning = included;
            }
            Ok(ResponseEvent::RateLimits(snapshot)) => {
                sess.update_rate_limits(turn_context, snapshot).await;
            }
            Ok(ResponseEvent::Completed {
                response_id,
                token_usage,
                usage_metadata,
                ..
            }) => {
                sess.record_observed_response_completed(
                    turn_context,
                    /*sampling_settings*/ None,
                    &response_id,
                    token_usage.as_ref(),
                    usage_metadata.as_ref(),
                    hook_output.api_owned,
                )
                .await;
                sess.update_token_usage_info(
                    turn_context,
                    crate::client_common::SamplingUsage {
                        provider: token_usage,
                        charge: hook_output,
                    },
                    includes_reasoning,
                )
                .await?;
                return Ok(CompactionResponse {
                    response_id,
                    output: SummaryOutput::new(output),
                });
            }
            Ok(_) => continue,
            Err(e) => {
                if let CodexErrorDetails::ResponseIncomplete(incomplete) = e.details() {
                    sess.record_incomplete_response_usage(
                        turn_context,
                        Some(&settings),
                        incomplete,
                        hook_output,
                    )
                    .await;
                    sess.send_token_count_event(turn_context).await;
                }
                return Err(e);
            }
        }
    }
}

#[cfg(test)]
#[path = "compact_tests.rs"]
mod tests;
