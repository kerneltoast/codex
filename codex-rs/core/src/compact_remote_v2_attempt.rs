//! Builds and sends foreground and speculative remote V2 compaction attempts.
//! Summary requests are tool-free and do not inherit final-answer schemas.

use codex_login::AuthOwner;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::ReasoningEffort;
use std::collections::BTreeSet;
use std::sync::Arc;

use super::CompactionRequestTransport;
use super::run_remote_compaction_request_v2;
use crate::Prompt;
use crate::client::ModelClientSession;
use crate::compact::CompactionAnalyticsDetails;
use crate::compact::summary::ChildCompactionBudget;
use crate::compact::summary::RestoredContext;
use crate::compact::summary::SummaryRequest;
use crate::compact::summary::build_summary_prompt;
use crate::compact_pending_input;
use crate::compact_remote_history::HistoryFit;
use crate::compact_remote_history::prepare_summary_request;
use crate::context::CompactionSummary;
use crate::context::ContextualUserFragment;
use crate::context::world_state::WorldState;
use crate::context_manager::ContextManager;
use crate::context_manager::rejected_audio;
use crate::context_manager::replace_unresolvable_media_files;
use crate::responses_metadata::CompactionTurnMetadata;
use crate::session::CompactionPrefix;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use codex_analytics::CompactionImplementation;
use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::CompactionTrigger;
use codex_history::CodexHarnessMetadata;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TokenUsage;
use codex_rollout_trace::CompactionTraceContext;
use tokio_util::sync::CancellationToken;
use tracing::info;

pub(super) struct RemoteCompactV2Attempt {
    /// Policy belongs to the generating request, not settings at later adoption
    pub(super) structured_summary: bool,
    pub(super) prefix: CompactionPrefix,
    pub(super) fit: HistoryFit,
    pub(super) rejected_audio_file_ids: BTreeSet<String>,
    pub(super) trace_input_history: Option<Vec<ResponseItem>>,
    pub(super) prompt_input: Vec<ResponseItem>,
    pub(super) prompt_input_metadata: Vec<Option<CodexHarnessMetadata>>,
    pub(super) compaction_output: ResponseItem,
    pub(super) selection: crate::compact::user_history::Selection,
    pub(super) compaction_response_id: String,
    pub(super) token_usage: Option<TokenUsage>,
    /// Keeps a session created for standalone compaction alive through lifecycle completion.
    pub(super) owned_client_session: Option<ModelClientSession>,
}

pub(super) enum AttemptError {
    Initial {
        error: CodexErr,
        rejected_user_history: bool,
    },
    /// An unusable answer isn't a rejection of the input
    Terminal(CodexErr),
}

impl AttemptError {
    pub(super) fn into_error(self) -> CodexErr {
        match self {
            Self::Initial { error, .. } | Self::Terminal(error) => error,
        }
    }
}

pub(super) enum RemoteCompactV2AttemptInput<'a> {
    Foreground {
        client: Option<&'a mut ModelClientSession>,
        rejected_user_history: bool,
    },
    Background(Box<BackgroundCompactionInput>),
}

pub(crate) struct BackgroundCompactionCandidate {
    pub(super) model_info: Arc<CatalogModel>,
    pub(super) cutoff_world_state: Arc<WorldState>,
    pub(super) attempt: RemoteCompactV2Attempt,
}

impl BackgroundCompactionCandidate {
    pub(crate) fn prefix(&self) -> &CompactionPrefix {
        &self.attempt.prefix
    }
}

pub(crate) struct BackgroundCompactionInput {
    prefix: CompactionPrefix,
    summary_request: SummaryRequest,
    fit: HistoryFit,
    turn_state: Option<String>,
    window: (String, u64, codex_protocol::ContextWindowId),
    prompt: Prompt,
    input: Vec<ResponseItem>,
    metadata: Vec<Option<CodexHarnessMetadata>>,
    /// Request-level cache pin captured with the history, independent of later session pins
    request_effort: Option<ReasoningEffort>,
}

async fn report_trim(
    sess: &Session,
    turn_context: &crate::session::turn_context::TurnContext,
    fit: &HistoryFit,
    analytics_details: &mut CompactionAnalyticsDetails,
) {
    let (rewritten_outputs, estimated_deleted_tokens) = fit.trimmed;
    if rewritten_outputs > 0 {
        info!(
            turn_id = %turn_context.sub_id,
            rewritten_outputs,
            "rewrote history outputs for remote compaction v2"
        );
    }
    if estimated_deleted_tokens > 0 {
        let max_local_deleted_tokens = sess.estimated_tokens_since_last_usage().await;
        analytics_details.active_context_tokens_before = analytics_details
            .active_context_tokens_before
            .map(|active_context_tokens_before| {
                active_context_tokens_before
                    .saturating_sub(estimated_deleted_tokens.min(max_local_deleted_tokens))
            });
    }
}

pub(super) async fn run_remote_compact_v2_attempt(
    request: &mut crate::hook_runtime::sampling::SamplingRequest,
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    world_state: &WorldState,
    compaction_trace: &CompactionTraceContext,
    compaction_metadata: CompactionTurnMetadata,
    analytics_details: &mut CompactionAnalyticsDetails,
    input: RemoteCompactV2AttemptInput<'_>,
    budget: Option<ChildCompactionBudget>,
) -> Result<RemoteCompactV2Attempt, AttemptError> {
    if let Some(budget) = budget {
        budget.check_window().map_err(AttemptError::Terminal)?;
    }
    // Background attempts already own a history/effort snapshot. Foreground compaction can
    // follow a long tool step, so capture a newer effort before copying its prompt history.
    let refreshed_step = match &input {
        RemoteCompactV2AttemptInput::Foreground { .. } => Some(
            sess.capture_latest_reasoning_effort(step_context)
                .await
                .map_err(|error| AttemptError::Initial {
                    error,
                    rejected_user_history: false,
                })?,
        ),
        RemoteCompactV2AttemptInput::Background(_) => None,
    };
    let step_context = refreshed_step.as_ref().unwrap_or(step_context);
    let turn_context = &step_context.turn;
    let mut owned_client_session = None;
    let (
        model_info,
        prefix,
        trace_input_history,
        summary_prompt,
        mut summary_request,
        mut fit,
        mut input,
        mut prompt_input_metadata,
        mut transport,
        captured_window,
        request_effort,
    ) = match input {
        RemoteCompactV2AttemptInput::Foreground {
            client: client_session,
            rejected_user_history,
        } => {
            let model_info = turn_context.model_info();
            let (mut history, request_effort) = sess.capture_compaction_history(step_context).await;
            let summary_request = SummaryRequest::for_turn(turn_context, budget)
                .with_restored_context(RestoredContext::from_world_state(world_state));
            let prefix =
                CompactionPrefix::capture(&history, sess.services.model_client.auth_owner());
            let tools_in_history = step_context.incremental_tools_feature().is_some()
                && history.has_tool_declarations();
            let summary_prompt = build_summary_prompt(
                Vec::new(),
                step_context,
                sess.get_prompt_base_instructions().await,
                tools_in_history,
            );
            if rejected_user_history {
                history.reject_user_quotes(history.history_version());
            }
            let (mut summary_request, fit) = prepare_summary_request(
                summary_request,
                &mut history,
                step_context,
                turn_context.model_context_window(),
                &summary_prompt,
                model_info,
            );
            if rejected_user_history {
                // The fallback model has its own allowance for ID and copy indexes
                summary_request.disable_sources();
            }
            report_trim(sess, turn_context, &fit, analytics_details).await;
            let trace_input_history = compaction_trace
                .is_enabled()
                .then(|| history.raw_items().cloned().collect());
            let items =
                compact_pending_input::compaction_input(history, &model_info.input_modalities);
            let (mut input, metadata): (Vec<_>, Vec<_>) = items
                .into_iter()
                .map(|envelope| (envelope.item, envelope.metadata))
                .unzip();
            replace_unresolvable_media_files(input.iter_mut(), sess.services.image_store.as_ref())
                .await;
            sess.services
                .executed_tool_calls
                .attach_to_compaction_prompt(&mut input);
            let client_session = client_session.unwrap_or_else(|| {
                owned_client_session.insert(sess.services.model_client.new_session())
            });
            (
                model_info,
                prefix,
                trace_input_history,
                summary_prompt,
                summary_request,
                fit,
                input,
                metadata,
                CompactionRequestTransport::Foreground(client_session, compaction_metadata.phase()),
                None,
                request_effort,
            )
        }
        RemoteCompactV2AttemptInput::Background(input) => (
            &step_context.settings.model_info,
            input.prefix.clone(),
            None,
            input.prompt,
            input.summary_request,
            input.fit,
            input.input,
            input.metadata,
            CompactionRequestTransport::Background(input.turn_state, input.prefix.auth_owner),
            Some(input.window),
            input.request_effort,
        ),
    };
    let structured_summary = summary_request.uses_structured_history();
    let mut unavailable =
        rejected_audio::unavailable_file_audio(&input, sess.services.image_store.as_ref()).await;
    let durations = if crate::compact_audio::applies(turn_context, &model_info.input_modalities) {
        Some(crate::session::file_audio::snapshot(sess).await)
    } else {
        None
    };
    // If the preferred file has expired, older recordings omitted for space
    // may fit again. Keep the original pairs only for a budgeted file retry.
    let over_budget = durations
        .as_deref()
        .filter(|d| crate::compact_audio::request_exceeds_budget(&input, d));
    let mut untrimmed = over_budget
        .filter(|_| {
            input
                .iter()
                .any(|item| item.file_audio_ids().next().is_some())
        })
        .map(|_| (input.clone(), prompt_input_metadata.clone()));
    rejected_audio::project_compaction_audio(
        &mut input,
        &mut prompt_input_metadata,
        &unavailable,
        over_budget,
    );
    let mut responses_metadata = match captured_window {
        Some(window) => {
            sess.compaction_responses_metadata_for_window(step_context, compaction_metadata, window)
        }
        None => {
            sess.compaction_responses_metadata(step_context, compaction_metadata)
                .await
        }
    };
    // A model switch can leave the sampling step on Lite and the compactor on a different model
    if model_info.use_responses_lite {
        responses_metadata.tool_namespaces_info =
            step_context.tool_router.tool_namespaces_info().cloned();
    }
    // The file may disappear after the availability check, or the store may
    // defer validation to Responses. Retry only an unambiguously rejected ID.
    let mut retried_file = false;
    let mut audio_retries = 0;
    // A smaller retry can fail for an unrelated reason. A subsequent
    // model switch must still honor the original context rejection.
    let mut rejected_user_history = false;
    let ((summary, selection), response_id, token_usage) = loop {
        let (prompt, user_history) = {
            let mut prompt = summary_prompt.clone();
            prompt.input = input.clone();
            compact_pending_input::project_writer_media(
                &model_info.input_modalities,
                &mut prompt.input,
            );
            let user_history = summary_request.push_instruction(
                &mut prompt.input,
                &prompt_input_metadata,
                /*source_budget*/ None,
            );
            (Arc::new(prompt), user_history)
        };
        let submitted_audio = if retried_file {
            None
        } else {
            rejected_audio::SubmittedFileAudio::from_request(
                &prompt.input,
                /*accepted*/ None,
                input
                    .iter()
                    .zip(&prompt_input_metadata)
                    .filter_map(|(item, metadata)| {
                        rejected_audio::clear_checkpoint(item, metadata.as_ref())
                    }),
            )
        };
        let trace_prompt = Arc::clone(&prompt);
        let trace_model = model_info.slug.clone();
        let trace_attempt = compaction_trace.start_attempt(move || {
            serde_json::json!({
                "model": trace_model,
                "instructions": trace_prompt.base_instructions.text.as_str(),
                "input": &trace_prompt.input,
                "parallel_tool_calls": trace_prompt.parallel_tool_calls,
            })
        });
        let compaction_output_result = run_remote_compaction_request_v2(
            request,
            sess,
            step_context,
            &prompt,
            &responses_metadata,
            &mut transport,
            request_effort.as_ref(),
            submitted_audio.as_ref(),
        )
        .await;
        trace_attempt.record_result(
            compaction_output_result
                .as_ref()
                .map(|output| output.compaction_output.answer_items()),
        );
        let error = match compaction_output_result {
            Ok(output) => {
                let summary = summary_request
                    .finish(
                        output.compaction_output,
                        &output.response_id,
                        sess,
                        turn_context,
                    )
                    .map_err(AttemptError::Terminal)?;
                break (summary, output.response_id, output.token_usage);
            }
            Err(error) => error,
        };
        if request.output_started() {
            return Err(AttemptError::Terminal(error));
        }
        if matches!(error.details(), CodexErrorDetails::ContextWindowExceeded) {
            rejected_user_history |= user_history;
            // Remove optional context before sacrificing any original input.
            // A later audio recovery mustn't put the quotations back.
            let omitted = crate::compact::user_history::omit_from_request(
                &mut input,
                &mut prompt_input_metadata,
            );
            if let Some((items, metadata)) = untrimmed.as_mut() {
                crate::compact::user_history::omit_from_request(items, metadata);
            }
            let smaller = summary_request.disable_reuse() || omitted;
            let refit = !smaller && fit.refit(&mut input, &mut prompt_input_metadata, turn_context);
            if smaller || refit {
                if let CompactionRequestTransport::Foreground(client, _) = &mut transport {
                    if refit {
                        report_trim(sess, turn_context, &fit, analytics_details).await;
                    }
                    client.discard_websocket_continuation("compaction_reuse_overflow");
                }
                continue;
            }
        }
        if durations.is_some() && crate::compact_audio::combined_limit(error.details()) {
            // Keep the original projection so a later file rejection can restore older clips
            if !retried_file && submitted_audio.is_some() && untrimmed.is_none() {
                untrimmed = Some((input.clone(), prompt_input_metadata.clone()));
            }
            if !crate::compact_audio::retry_compaction(
                error.details(),
                &mut audio_retries,
                turn_context.history_sequence_at_start,
                &mut input,
                &mut prompt_input_metadata,
            ) {
                return Err(AttemptError::Initial {
                    error,
                    rejected_user_history,
                });
            }
            if let CompactionRequestTransport::Foreground(client, _) = &mut transport {
                client.discard_websocket_continuation("audio_retry");
            }
            continue;
        }
        if let Some(id) = submitted_audio.and_then(|audio| audio.rejected_file_id(error.details()))
        {
            retried_file = true;
            unavailable.insert(id);
            if let Some((original, metadata)) = untrimmed.take() {
                input = original;
                prompt_input_metadata = metadata;
            }
            rejected_audio::project_compaction_audio(
                &mut input,
                &mut prompt_input_metadata,
                &unavailable,
                durations.as_deref(),
            );
            if let CompactionRequestTransport::Foreground(client, _) = &mut transport {
                client.discard_websocket_continuation("audio_retry");
            }
            continue;
        }
        return Err(AttemptError::Initial {
            error,
            rejected_user_history,
        });
    };
    let mut compaction_output = ContextualUserFragment::into(CompactionSummary::new(summary));
    compaction_output.set_turn_id_if_missing(&turn_context.sub_id);
    Ok(RemoteCompactV2Attempt {
        structured_summary,
        fit,
        rejected_audio_file_ids: unavailable,
        prefix,
        trace_input_history,
        prompt_input: input,
        prompt_input_metadata,
        compaction_output,
        selection,
        compaction_response_id: response_id,
        token_usage,
        owned_client_session,
    })
}

// Defer normalization and attribution until the caller releases the session lock.
pub(crate) async fn capture_background_input(
    sess: &Session,
    step_context: &StepContext,
    mut snapshot: ContextManager,
    request_effort: Option<ReasoningEffort>,
    base_instructions: BaseInstructions,
    turn_state: Option<String>,
    auth_owner: Option<AuthOwner>,
    window: (String, u64, codex_protocol::ContextWindowId),
    world_state: &WorldState,
) -> BackgroundCompactionInput {
    let incremental_tools =
        step_context.incremental_tools_feature().is_some() && snapshot.has_tool_declarations();
    // Capture the ordinary tool inventory together with the history cutoff
    let prompt = build_summary_prompt(
        Vec::new(),
        step_context,
        base_instructions,
        incremental_tools,
    );
    let prefix = CompactionPrefix::capture(&snapshot, auth_owner);
    let summary_request = SummaryRequest::for_turn(
        &step_context.turn,
        ChildCompactionBudget::for_step(step_context),
    )
    .with_restored_context(RestoredContext::from_world_state(world_state));
    let (summary_request, fit) = prepare_summary_request(
        summary_request,
        &mut snapshot,
        step_context,
        step_context.settings.model_info.usable_context_window(),
        &prompt,
        &step_context.settings.model_info,
    );
    let items = compact_pending_input::compaction_input(
        snapshot,
        &step_context.settings.model_info.input_modalities,
    );
    let (mut input, metadata): (Vec<_>, Vec<_>) = items
        .into_iter()
        .map(|envelope| (envelope.item, envelope.metadata))
        .unzip();
    sess.services
        .executed_tool_calls
        .attach_to_compaction_prompt(&mut input);
    BackgroundCompactionInput {
        prefix,
        summary_request,
        // A speculative attempt only needs the deferred quote-free fit
        fit: if fit.deferred() {
            fit
        } else {
            HistoryFit::default()
        },
        turn_state,
        window,
        prompt,
        input,
        metadata,
        request_effort,
    }
}

pub(crate) async fn run_background_compaction(
    sess: &Arc<Session>,
    step_context: Arc<StepContext>,
    cutoff_world_state: Arc<WorldState>,
    phase: CompactionPhase,
    mut prepared_input: BackgroundCompactionInput,
    shutdown_cancellation: &CancellationToken,
) -> CodexResult<BackgroundCompactionCandidate> {
    tokio::select! {
        _ = shutdown_cancellation.cancelled() => return Err(CodexErr::TurnAborted),
        () = replace_unresolvable_media_files(
            prepared_input.input.iter_mut(),
            sess.services.image_store.as_ref(),
        ) => {},
    }
    let metadata = CompactionTurnMetadata::new(
        CompactionTrigger::Auto,
        CompactionReason::ContextLimit,
        CompactionImplementation::Responses,
        phase,
    );
    let mut request = crate::hook_runtime::sampling::SamplingRequest::new(
        codex_hooks::SamplingKind::BackgroundCompaction,
    );
    let attempt = run_remote_compact_v2_attempt(
        &mut request,
        sess,
        &step_context,
        &cutoff_world_state,
        &CompactionTraceContext::disabled(),
        metadata,
        &mut CompactionAnalyticsDetails::default(),
        RemoteCompactV2AttemptInput::Background(Box::new(prepared_input)),
        ChildCompactionBudget::for_step(&step_context),
    )
    .await
    .map_err(AttemptError::into_error)?;
    Ok(BackgroundCompactionCandidate {
        model_info: Arc::clone(&step_context.settings.model_info),
        cutoff_world_state,
        attempt,
    })
}
