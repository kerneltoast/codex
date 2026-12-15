//! Materializes and installs foreground or prepared V2 compaction through a shared path.
//! A rejected or still-over-budget prepared result may fall back to one foreground request.
//! Prepared prefixes are validated by the history replacement primitive before mutation.

use super::attempt::AttemptError;
use super::*;
use crate::context::world_state::split_prefix_updates;
use crate::context_manager::updates::merge_world_state_updates;
use crate::session::CompactedHistoryInstallation;
use crate::session::PrefixCompactionInstallation;
use codex_protocol::error::CodexErrKind;
use codex_rollout_trace::CompactionCheckpointTracePayload;
use serde_json::json;

#[path = "compact_remote_v2_diagnostics.rs"]
mod diagnostics;
use diagnostics::CompactionDiagnostics;

#[cfg(test)]
#[path = "compact_remote_v2_installation_tests.rs"]
mod tests;

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_compaction(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    replacement_step_context: &Arc<StepContext>,
    mut client_session: Option<&mut ModelClientSession>,
    world_state: &WorldState,
    compaction_metadata: CompactionTurnMetadata,
    analytics_details: &mut CompactionAnalyticsDetails,
    mut started_item: Option<&TurnItem>,
    candidate: Option<BackgroundCompactionCandidate>,
    fallback: CompactionFallback,
) -> CodexResult<bool> {
    let mut installed_prefix = false;
    if let Some(candidate) = candidate {
        let installed = build_and_install_compaction(
            sess,
            step_context,
            replacement_step_context,
            client_session.as_deref_mut(),
            world_state,
            compaction_metadata,
            analytics_details,
            started_item,
            Some(candidate),
        )
        .await?;
        if installed {
            installed_prefix = true;
            let status = crate::session::context_window::context_window_token_status(
                sess,
                &replacement_step_context.turn,
            )
            .await;
            if !status.token_limit_reached {
                return Ok(true);
            }
            // The live suffix can leave an adopted prefix over budget. Try the existing
            // foreground path once, with a new item: adoption already completed its item.
            started_item = None;
        } else if fallback == CompactionFallback::Skip {
            return Ok(false);
        }
    }
    let foreground = build_and_install_compaction(
        sess,
        step_context,
        replacement_step_context,
        client_session,
        world_state,
        compaction_metadata,
        analytics_details,
        started_item,
        /*candidate*/ None,
    )
    .await;
    match foreground {
        Ok(installed) => Ok(installed_prefix || installed),
        Err(err) => Err(err),
    }
}

#[allow(clippy::too_many_arguments)]
async fn build_and_install_compaction(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    replacement_step_context: &Arc<StepContext>,
    mut client_session: Option<&mut ModelClientSession>,
    world_state: &WorldState,
    compaction_metadata: CompactionTurnMetadata,
    analytics_details: &mut CompactionAnalyticsDetails,
    started_item: Option<&TurnItem>,
    candidate: Option<BackgroundCompactionCandidate>,
) -> CodexResult<bool> {
    let turn_context = &step_context.turn;
    let budget = crate::compact::summary::ChildCompactionBudget::for_step(replacement_step_context);
    if let Some(candidate) = &candidate
        && (candidate.model_info.slug != step_context.settings.model_info.slug
            || candidate.model_info.comp_hash != step_context.settings.model_info.comp_hash
            || budget.is_some_and(|budget| {
                estimate_item_token_count(&candidate.attempt.compaction_output)
                    > budget.window_tokens as i64
            }))
    {
        return Ok(false);
    }
    let needs_start = started_item.is_none();
    let compaction_item = started_item
        .cloned()
        .unwrap_or_else(|| TurnItem::ContextCompaction(ContextCompactionItem::new()));
    let compaction_id = compaction_item.id();
    let mut diagnostics = CompactionDiagnostics::new(
        sess,
        turn_context,
        compaction_id.as_str(),
        compaction_metadata,
        candidate.is_some(),
    );
    let compaction_trace = sess.services.rollout_thread_trace.compaction_trace_context(
        turn_context.sub_id.as_str(),
        compaction_id.as_str(),
        candidate
            .as_ref()
            .map_or(turn_context.model_info().slug.as_str(), |candidate| {
                candidate.model_info.slug.as_str()
            }),
        turn_context.provider.info().name.as_str(),
    );
    let defer_start = sess.defer_compaction_start(turn_context, compaction_metadata.phase());
    if needs_start && candidate.is_none() && !defer_start {
        sess.emit_turn_item_started(turn_context, &compaction_item)
            .await;
    }
    let (attempt, compaction_turn_context, prepared_prefix) = if let Some(candidate) = candidate {
        let mut attempt = candidate.attempt;
        if compaction_trace.is_enabled() {
            attempt.trace_input_history =
                Some(sess.clone_history().await.raw_items().cloned().collect());
        }
        (
            attempt,
            turn_context,
            Some((candidate.model_info, candidate.cutoff_world_state)),
        )
    } else {
        let mut request = crate::hook_runtime::sampling::SamplingRequest::new(
            codex_hooks::SamplingKind::ForegroundCompaction,
        );
        let attempt = run_remote_compact_v2_attempt(
            &mut request,
            sess,
            step_context,
            world_state,
            &compaction_trace,
            compaction_metadata,
            analytics_details,
            RemoteCompactV2AttemptInput::Foreground {
                client: client_session.as_deref_mut(),
                rejected_user_history: false,
            },
            budget,
        )
        .await;
        let (attempt, compaction_turn_context) = match attempt {
            Ok(attempt) => (attempt, turn_context),
            Err(AttemptError::Terminal(error)) => {
                diagnostics.failed(&error);
                return Err(error);
            }
            Err(AttemptError::Initial {
                error,
                rejected_user_history,
            }) => {
                let fallback_turn_context = &replacement_step_context.turn;
                if !should_retry_with_current_model(&error, turn_context, fallback_turn_context) {
                    diagnostics.failed(&error);
                    return Err(error);
                }
                diagnostics.record(
                    "compaction.model_fallback",
                    json!({
                        "error_kind": CodexErrKind::from(&error),
                        "fallback_model": fallback_turn_context.model_info().slug,
                    }),
                );
                sess.set_last_known_step_context(replacement_step_context)
                    .await;
                let fallback_compaction_trace =
                    sess.services.rollout_thread_trace.compaction_trace_context(
                        fallback_turn_context.sub_id.as_str(),
                        compaction_id.as_str(),
                        fallback_turn_context.model_info().slug.as_str(),
                        fallback_turn_context.provider.info().name.as_str(),
                    );
                let fallback_result = run_remote_compact_v2_attempt(
                    &mut request,
                    sess,
                    replacement_step_context,
                    world_state,
                    &fallback_compaction_trace,
                    compaction_metadata,
                    analytics_details,
                    RemoteCompactV2AttemptInput::Foreground {
                        client: client_session,
                        rejected_user_history,
                    },
                    budget,
                )
                .await
                .map_err(AttemptError::into_error);
                record_model_fallback(
                    &sess.services.session_telemetry,
                    turn_context.model_info().slug.as_str(),
                    fallback_turn_context.model_info().slug.as_str(),
                    compaction_metadata.reason(),
                    compaction_metadata.implementation(),
                    fallback_result.as_ref().err(),
                );
                match fallback_result {
                    Ok(attempt) => (attempt, fallback_turn_context),
                    Err(fallback_error)
                        if crate::tasks::ends_turn_as_interrupted(&fallback_error)
                            || crate::responses_retry::is_terminal_sampling_outcome(
                                &fallback_error,
                            ) =>
                    {
                        diagnostics.failed(&fallback_error);
                        return Err(fallback_error);
                    }
                    Err(_) => {
                        diagnostics.failed(&error);
                        return Err(error);
                    }
                }
            }
        };
        (attempt, compaction_turn_context, None)
    };
    let RemoteCompactV2Attempt {
        structured_summary,
        prefix,
        fit,
        rejected_audio_file_ids,
        trace_input_history,
        prompt_input,
        prompt_input_metadata,
        compaction_output,
        selection,
        compaction_response_id,
        token_usage,
        owned_client_session: _owned_client_session,
    } = attempt;
    let fit = (prepared_prefix.is_none() || fit.trimmed.0 > 0).then_some(fit);
    diagnostics.summary_ready(&compaction_response_id, token_usage.as_ref(), fit.as_ref());
    if prepared_prefix.is_none()
        && let Some(usage) = &token_usage
    {
        analytics_details.active_context_tokens_before = Some(usage.input_tokens);
    }
    let image_budget = if sess.enabled(Feature::CompactionImageBudget) {
        RetainedImageBudget::Enabled
    } else {
        RetainedImageBudget::Disabled
    };
    let audio_durations = crate::session::file_audio::snapshot(sess).await;
    let (compacted_history, mut retained_images) = if structured_summary {
        let items = compaction_input_envelopes(prompt_input, prompt_input_metadata);
        build_structured_compacted_history(
            &ActiveInputContext::from_history(&sess.clone_history().await),
            &items,
            compaction_output,
            |item| should_retain_client_item(item, sess.features().get()),
            None,
            budget,
            image_budget,
            audio_durations.as_ref(),
        )
    } else if let Some(budget) = budget {
        let input = compaction_input_envelopes(prompt_input, prompt_input_metadata);
        let history = build_capped_child_history(
            &ActiveInputContext::from_history(&sess.clone_history().await),
            &input,
            compaction_output,
            budget,
            RETAINED_MESSAGE_TOKEN_BUDGET,
            &audio_durations,
            |item| {
                is_retained_for_remote_compaction_v2(
                    item,
                    sess.features().get(),
                    sess.services.model_client.quotes_guardian_replies(),
                )
            },
        );
        let images = history
            .iter()
            .map(|item| retained_input_image_count(&item.item))
            .sum();
        (history, images)
    } else {
        build_v2_compacted_history(
            &ActiveInputContext::from_history(&sess.clone_history().await),
            (prompt_input, prompt_input_metadata),
            compaction_output,
            sess.services.model_client.quotes_guardian_replies(),
            sess.features().get(),
            image_budget,
            audio_durations.as_ref(),
        )
    };

    // A settings edit accepted while the summary was in flight belongs to the new window.
    // Keep its request frozen, but publish the latest effort in the replacement checkpoint.
    let refreshed_replacement_step = sess
        .capture_latest_reasoning_effort(replacement_step_context)
        .await
        .inspect_err(|error| diagnostics.failed(error))?;
    let replacement_step_context = &refreshed_replacement_step;
    let (model_info, cutoff_world_state) = prepared_prefix
        .as_ref()
        .map(|(model, state)| (model.as_ref(), state.as_ref()))
        .unwrap_or_else(|| (compaction_turn_context.model_info().as_ref(), world_state));
    let (initial_context, world_state_baseline) = sess
        .build_initial_context_with_world_state(replacement_step_context, cutoff_world_state)
        .await;
    let (prefix_context, initial_context) = split_prefix_updates(initial_context);
    let initial_context = merge_world_state_updates(initial_context)
        .into_iter()
        .map(ResponseItemEnvelope::new)
        .collect();
    let installed = sess
        .replace_compacted_history(
            compacted_history,
            replacement_step_context.to_turn_context_item(),
            world_state_baseline,
            rejected_audio_file_ids,
            CompactedHistoryInstallation::Prefix(PrefixCompactionInstallation {
                prefix,
                message: String::new(),
                replacement_plan: selection.prepare(sess, replacement_step_context).await,
                retained_images: Some(&mut retained_images),
                clipped_output: fit.and_then(|fit| fit.clipped_output).filter(|_| {
                    // Custom foreground summaries don't replay clipped results
                    (structured_summary || prepared_prefix.is_some())
                        && budget.is_none()
                        && !crate::guardian::is_basic_session_source(
                            &compaction_turn_context.session_source,
                        )
                        && compaction_turn_context.model_info().as_ref()
                            == replacement_step_context.settings.model_info.as_ref()
                }),
                prefix_context,
                initial_context,
                prepared: prepared_prefix.is_some(),
                window_prefix_ids: cutoff_world_state
                    .window_prefix_ids()
                    .chain(world_state.window_prefix_ids())
                    .collect(),
                reset_world_state_sections: world_state
                    .full_context_excluded_section_ids()
                    .chain(cutoff_world_state.full_context_excluded_section_ids())
                    .collect(),
                model_info,
                compaction_response_id,
                reviewer_compaction_hash: None,
                turn_context,
                started_item: (needs_start && (prepared_prefix.is_some() || defer_start))
                    .then_some(&compaction_item),
            }),
        )
        .await
        .inspect_err(|error| diagnostics.failed(error))?;
    if !installed {
        if prepared_prefix.is_none() {
            diagnostics.failed(&CodexErr::TurnAborted);
            return Err(CodexErr::TurnAborted);
        }
        diagnostics.finished("candidate_rejected");
        return Ok(false);
    }
    // Rejected candidates must not supply analytics for a later foreground attempt.
    if let Some(token_usage) = token_usage {
        analytics_details.compaction_summary_tokens = Some(token_usage.output_tokens);
        analytics_details.cached_input_tokens = Some(token_usage.cached_input_tokens);
        analytics_details.cache_write_input_tokens = Some(token_usage.cache_write_input_tokens);
    }
    analytics_details.retained_image_count = Some(retained_images);
    if let Some(trace_input_history) = trace_input_history.as_deref() {
        let replacement_history = sess
            .clone_history()
            .await
            .raw_items()
            .cloned()
            .collect::<Vec<_>>();
        compaction_trace.record_installed(&CompactionCheckpointTracePayload {
            input_history: trace_input_history,
            replacement_history: &replacement_history,
        });
    }
    sess.recompute_compacted_usage(replacement_step_context)
        .await;
    sess.emit_turn_item_completed(compaction_turn_context, compaction_item)
        .await;
    diagnostics.finished("installed");
    Ok(true)
}
