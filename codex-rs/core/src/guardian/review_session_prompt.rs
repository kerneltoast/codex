//! Captures synchronous evidence once for the common preparation pass.
//! Reviewer-history token measurement is needed only for captured images.

use codex_guardian_reviewer::GuardianPromptItems;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelOrigin;
use codex_tools::normalize_output_image_detail;
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use tracing::warn;

use super::super::prompt::GuardianPromptMode;
use super::super::prompt::GuardianTranscriptHistory;
use super::super::prompt::ReviewPromptSources;
use super::super::prompt::collect_prompt;
use super::GuardianReviewSessionParams;
use crate::context_manager::ContextManager;
use crate::image_preparation::ImagePreparationMode;
use crate::image_preparation::resize_image;
use crate::session::session::Session;

/// Keep the action-time sources until admission, not a second rendered transcript
pub(crate) struct PendingTranscript {
    pub(super) params: Weak<GuardianReviewSessionParams>,
    pub(super) sources: ReviewPromptSources,
    pub(in crate::guardian) history_version: u64,
    pub(in crate::guardian) rebuilt_at: Arc<OnceLock<u64>>,
}

impl PendingTranscript {
    pub(in crate::guardian) async fn rebuild(
        &self,
        reviewer: &Session,
        model: &CatalogModel,
        history: &ContextManager,
    ) -> anyhow::Result<codex_guardian_context::ComposedContext> {
        let params = self
            .params
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("Guardian review ended before admission"))?;
        let parent = params.parent_history.conversation_history_snapshot();
        let full = build_guardian_prompt_items(
            &params,
            &self.sources,
            reviewer,
            model,
            history,
            GuardianTranscriptHistory::Retained(parent.as_ref()),
            GuardianPromptMode::Full,
            /*reviewed_node_repl_evidence_sequence*/ 0,
        )
        .await?;
        let _ = self.rebuilt_at.set(history.history_version());
        Ok(full.context)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn build_guardian_prompt_items(
    params: &GuardianReviewSessionParams,
    sources: &ReviewPromptSources,
    reviewer: &Session,
    model_info: &CatalogModel,
    reviewer_history: &ContextManager,
    history: GuardianTranscriptHistory<'_>,
    mode: GuardianPromptMode,
    reviewed_node_repl_evidence_sequence: u64,
) -> anyhow::Result<GuardianPromptItems> {
    let select_exec_output = |output: &ResponseItem| {
        sources
            .selected_exec
            .as_ref()
            .is_some_and(|selected| selected.matches(output))
    };
    let mut collected = collect_prompt(
        sources,
        history,
        Some(&params.parent_context),
        params.reasons.clone(),
        params.request.clone(),
        sources
            .selected_exec
            .is_some()
            .then_some(&select_exec_output),
        reviewed_node_repl_evidence_sequence,
    )?;
    collected.profile.transcript_format = params.spawn_config.guardian_transcript_mode;
    let context_window = model_info.resolved_context_window().map(|supported| {
        params
            .spawn_config
            .model_context_window
            .unwrap_or(supported)
            .min(supported)
            .saturating_mul(model_info.effective_context_window_percent.clamp(0, 100))
            / 100
    });
    let context_window =
        context_window.filter(|limit| *limit > 0 && model_info.origin != ModelOrigin::Synthetic);
    let image_mode = ImagePreparationMode::for_model(&params.spawn_config.features, model_info);
    let history_tokens = if context_window.is_some() && collected.sections.has_images() {
        let base_instructions = reviewer.get_base_instructions().await;
        reviewer_history
            .estimate_token_count_with_base_instructions(&base_instructions)
            .unwrap_or(i64::MAX)
            .max(reviewer.get_total_token_usage().await)
    } else {
        i64::MAX
    };
    let image_preparer = ReviewImagePreparer {
        model_info,
        mode: image_mode,
    };
    let prompt = codex_guardian_reviewer::compose_guardian_prompt_with_preparation(
        collected.sections,
        &collected.profile,
        mode,
        collected.history_version,
        &collected.session_id,
        collected.node_repl_evidence_sequence,
        codex_guardian_context::SyncPreparation {
            elastic: params.spawn_config.guardian_sync_elastic_budget.as_ref(),
            reviewer_history: reviewer_history.annotated_items(),
            context_window,
            history_tokens,
            supports_images: model_info.input_modalities.contains(&InputModality::Image),
            image_preparer: &image_preparer,
            estimate_tokens: crate::context_manager::estimate_item_token_count,
        },
    )
    .await?;
    super::super::diagnostics::record_context(
        &codex_diagnostics::harness::DiagnosticsLog::new(&params.spawn_config.codex_home),
        serde_json::json!({
            "stage": "prepared",
            "thread_id": params.parent_session.thread_id,
            "turn_id": params.parent_context.turn().sub_id,
            "action_id": super::super::approval_request::guardian_request_target_item_id(&params.request),
            "reviewer_thread_id": reviewer.thread_id,
            "review_history_version": collected.history_version,
        }),
        super::super::diagnostics::capture_context(&prompt.context),
    );
    Ok(prompt)
}

struct ReviewImagePreparer<'a> {
    model_info: &'a ModelInfo,
    mode: ImagePreparationMode,
}

impl codex_guardian_context::SyncImagePreparer for ReviewImagePreparer<'_> {
    fn prepare<'image>(
        &self,
        image: &'image ImageReference,
        detail: &mut Option<ImageDetail>,
    ) -> Option<Cow<'image, ImageReference>> {
        *detail = match normalize_output_image_detail(self.model_info, *detail) {
            _ if self.mode.unified_budget => Some(ImageDetail::Original),
            Some(ImageDetail::Low) => Some(ImageDetail::High),
            detail => detail,
        };
        match image {
            ImageReference::Inline { image_url } => {
                match resize_image(image_url, detail, self.mode) {
                    Ok(Some(prepared)) => Some(Cow::Owned(ImageReference::Inline {
                        image_url: prepared.into_data_url(),
                    })),
                    Ok(None) => Some(Cow::Borrowed(image)),
                    Err(error) => {
                        warn!(%error, "failed to prepare guardian review image");
                        None
                    }
                }
            }
            ImageReference::File { .. } => Some(Cow::Borrowed(image)),
        }
    }
}
