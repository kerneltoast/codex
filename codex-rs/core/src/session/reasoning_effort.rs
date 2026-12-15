//! Cache-preserving effort updates and the request-effort baseline for a context window.
//!
//! Only trusted harness items establish overrides. Replay preserves startup prewarm's
//! baseline while it is retained.
//! Successful compaction retires the overrides and allows a fresh request baseline.
//! Fixed-effort workers always use their selected request-level effort.
//! Unsupported models use selected request effort without rewriting saved updates.
//! A provider catalog can retire a request pin that is invalid for a new step.

use super::session::Session;
use super::step_context::StepContext;
use super::step_settings::ResolvedStepSettings;
use super::turn_context::TurnContext;
use crate::context_manager::ContextManager;
use crate::state::ReasoningEffortPin;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_protocol::models::ConfigurationReasoning;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelOrigin;
use codex_protocol::openai_models::ReasoningEffort;

/// Sampling can establish a pin; compaction must not change live state before it succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestEffortUsage {
    Sampling,
    Compaction,
}

impl Session {
    /// Only a live baseline can be shared. A post-compaction reset belongs to the parent.
    pub(crate) async fn active_reasoning_effort_pin(&self) -> Option<ReasoningEffortPin> {
        let state = self.state.lock().await;
        match &state.reasoning_effort_pin {
            pin @ ReasoningEffortPin::Active { .. } => Some(pin.clone()),
            ReasoningEffortPin::Unset | ReasoningEffortPin::Compacted => None,
        }
    }

    /// Establishes the selected effort in surviving history, independent of replayed settings.
    pub(crate) async fn record_reasoning_effort_override(&self, step_context: &StepContext) {
        self.record_effort_override(
            &step_context.turn,
            &step_context.settings,
            RequestEffortUsage::Sampling,
        )
        .await;
    }

    /// A compaction may be the first request after a settings edit. Its prompt must carry the
    /// effective effort before the history cutoff is captured, even with an older request pin.
    pub(crate) async fn record_compaction_reasoning_effort_override(
        &self,
        turn_context: &TurnContext,
        settings: &ResolvedStepSettings,
    ) {
        self.record_effort_override(turn_context, settings, RequestEffortUsage::Compaction)
            .await;
    }

    async fn record_effort_override(
        &self,
        turn_context: &TurnContext,
        settings: &ResolvedStepSettings,
        usage: RequestEffortUsage,
    ) {
        let Some(effort) = self.effort_for_configuration_update(settings) else {
            return;
        };
        let should_skip = {
            let mut state = self.state.lock().await;
            if usage == RequestEffortUsage::Sampling
                && matches!(state.reasoning_effort_pin, ReasoningEffortPin::Compacted)
            {
                // Only successful compaction allows the request baseline to establish
                // the selection without another update.
                state
                    .reasoning_effort_pin
                    .pin(&settings.model_info.slug, effort.clone());
            }
            let latest_override = state
                .history
                .annotated_items()
                .iter()
                .rev()
                .enumerate()
                .find_map(|(index, envelope)| {
                    if !envelope
                        .metadata
                        .as_ref()
                        .is_some_and(|metadata| metadata.harness_authored_configuration)
                    {
                        return None;
                    }
                    match &envelope.item {
                        ResponseItem::ConfigurationUpdate { reasoning } => {
                            Some((index, &reasoning.effort))
                        }
                        _ => None,
                    }
                });
            let pinned = state.reasoning_effort_pin.get(&settings.model_info.slug);
            // Recovery adds no user message. Reuse a matching trusted tail update even
            // before this runtime establishes its pin, rather than append adjacent updates.
            latest_override.is_some_and(|(index, established)| index == 0 && established == &effort)
                || pinned.as_ref().is_some_and(|pinned| {
                        latest_override.map_or(pinned, |(_, established)| established) == &effort
                    })
                // With no inherited baseline or override, compaction sends the selection
                // directly. Do not establish a live pin before successful installation.
                || (usage == RequestEffortUsage::Compaction
                    && pinned.is_none()
                    && latest_override.is_none())
        };
        if should_skip {
            return;
        }

        self.record_annotated_conversation_items(
            turn_context,
            &settings.model_info,
            vec![ResponseItemEnvelope {
                item: ResponseItem::ConfigurationUpdate {
                    reasoning: ConfigurationReasoning { effort },
                },
                metadata: Some(CodexHarnessMetadata {
                    harness_authored_configuration: true,
                    ..Default::default()
                }),
            }],
        )
        .await;
    }

    /// Sampling and compaction share the original request effort for this context window.
    pub(crate) async fn reasoning_effort_for_request(
        &self,
        settings: &ResolvedStepSettings,
        usage: RequestEffortUsage,
    ) -> Option<ReasoningEffort> {
        if usage == RequestEffortUsage::Compaction {
            let state = self.state.lock().await;
            return self.compaction_reasoning_effort(settings, &state.reasoning_effort_pin);
        }
        let selected_effort = settings.reasoning_effort().cloned();
        if !self
            .services
            .model_client
            .reasoning_effort_override_enabled(&settings.model_info)
        {
            self.state.lock().await.reasoning_effort_pin = ReasoningEffortPin::Unset;
            return selected_effort;
        }
        let effort = self.effort_for_configuration_update(settings);
        let mut state = self.state.lock().await;
        if let Some(pinned) = state.reasoning_effort_pin.get(&settings.model_info.slug)
            && !request_effort_pin_allowed(settings, &pinned)
        {
            // Check the step's captured metadata, so a refresh cannot change a running step
            state.reasoning_effort_pin = ReasoningEffortPin::Unset;
        }
        let Some(effort) = effort else {
            state.reasoning_effort_pin = ReasoningEffortPin::Unset;
            return selected_effort;
        };
        Some(
            state
                .reasoning_effort_pin
                .pin(&settings.model_info.slug, effort),
        )
    }

    /// Resolve a private summary's literal effort while its caller owns the history cutoff.
    /// Capturing this under the same state lock avoids a later model request replacing the
    /// session pin before a deferred summary or transport retry is sent.
    /// Compaction never establishes or changes the live request baseline.
    pub(crate) fn compaction_reasoning_effort(
        &self,
        settings: &ResolvedStepSettings,
        pin: &ReasoningEffortPin,
    ) -> Option<ReasoningEffort> {
        if !self
            .services
            .model_client
            .reasoning_effort_override_enabled(&settings.model_info)
        {
            return settings.reasoning_effort().cloned();
        }
        pin.get(&settings.model_info.slug)
            .filter(|pinned| request_effort_pin_allowed(settings, pinned))
            .or_else(|| self.effort_for_configuration_update(settings))
            .or_else(|| settings.reasoning_effort().cloned())
    }

    /// Capture the literal request pin and the prompt history at one summary boundary
    pub(crate) async fn capture_compaction_history(
        &self,
        step: &StepContext,
    ) -> (ContextManager, Option<ReasoningEffort>) {
        let settings = step.compaction_settings();
        self.record_compaction_reasoning_effort_override(&step.turn, &settings)
            .await;
        let state = self.state.lock().await;
        (
            state.history.clone(),
            self.compaction_reasoning_effort(&settings, &state.reasoning_effort_pin),
        )
    }

    fn effort_for_configuration_update(
        &self,
        settings: &ResolvedStepSettings,
    ) -> Option<ReasoningEffort> {
        if !self
            .services
            .model_client
            .reasoning_effort_override_enabled(&settings.model_info)
        {
            return None;
        }
        let effort = settings
            .model_info
            .resolve_reasoning_effort(settings.effective_reasoning_effort()?);
        // Persistent normalizes to "disabled". Keep unknown custom values out of
        // durable updates so injected items stay bounded to known backend modes.
        if matches!(&effort, ReasoningEffort::Custom(value) if value != "disabled") {
            return None;
        }
        Some(effort)
    }
}

fn request_effort_pin_allowed(settings: &ResolvedStepSettings, pinned: &ReasoningEffort) -> bool {
    let model = &settings.model_info;
    model.origin != ModelOrigin::Provider
        || model.supported_reasoning_levels.is_empty()
        || model
            .supported_reasoning_levels
            .iter()
            .any(|preset| model.resolve_reasoning_effort(preset.effort.clone()) == *pinned)
}

#[cfg(test)]
#[path = "reasoning_effort_tests.rs"]
mod tests;
