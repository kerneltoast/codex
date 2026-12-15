use super::ClippedToolOutput;
use super::HistoryItemGroup;
use super::clipped_output::has_stable_text_projection;
use super::trim_function_call_history_to_fit_context_window;
use crate::Prompt;
use crate::compact::summary::SummaryRequest;
use crate::context_manager::ContextManager;
use crate::context_manager::estimate_item_token_count_with_audio;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::CatalogModel;
use codex_tools::ToolSpec;
use codex_tools::create_tools_json_for_responses_lite;
use codex_utils_output_truncation::approx_token_count;

#[derive(Default)]
pub(crate) struct HistoryFit {
    /// Number of rewritten outputs and the estimated tokens removed
    pub(crate) trimmed: (usize, i64),
    /// Space for the entire private instruction after fitting the source
    pub(crate) instruction_budget: Option<i64>,
    pub(crate) clipped_output: Option<ClippedToolOutput>,
    pub(super) deferred: Option<Box<PromptBudget>>,
}

pub(crate) fn prepare_summary_request(
    mut request: SummaryRequest,
    history: &mut ContextManager,
    step_context: &StepContext,
    context_window: Option<i64>,
    prompt: &Prompt,
    model_info: &CatalogModel,
) -> (SummaryRequest, HistoryFit) {
    request.capture_source_boundary(history);
    let fit = trim_function_call_history_to_fit_context_window(
        history,
        &step_context.turn,
        context_window,
        &prompt.base_instructions,
        &prompt.tools,
        model_info,
        &request.instruction(),
    );
    request = request.with_history(history.annotated_items());
    request.fit_reuse(fit.instruction_budget);
    (request, fit)
}

/// Budget optional quotations and indexes without trimming the tool results in
/// a local compaction request.
pub(crate) fn local_instruction_budget(
    request: &SummaryRequest,
    history: &mut ContextManager,
    step: &StepContext,
    prompt: &Prompt,
) -> Option<i64> {
    let Some(window) = step.turn.model_context_window() else {
        if history.suppress_user_quotes() {
            history.omit_user_quotes();
        }
        return None;
    };
    let mut budget = PromptBudget::measure(
        history,
        &step.turn,
        window,
        &prompt.base_instructions,
        &prompt.tools,
        step.turn.model_info(),
        &request.instruction(),
    );
    if budget.initial_tokens > i128::from(window) || history.suppress_user_quotes() {
        budget.omit_quotes(history);
    }
    budget
        .fit(0, budget.initial_tokens, None)
        .instruction_budget
}

pub(crate) fn measured_text_usage(
    history: &ContextManager,
    turn_context: &TurnContext,
    base_instructions: &BaseInstructions,
    prompt_tools: &[ToolSpec],
    model_info: &CatalogModel,
) -> Option<(i64, usize)> {
    (base_instructions.text.is_empty()
        && prompt_tools
            .iter()
            .all(|tool| matches!(tool, ToolSpec::WebSearch { .. }))
        && history.has_tool_declarations()
        && !crate::guardian::is_basic_session_source(&turn_context.session_source)
        && history
            .annotated_items()
            .iter()
            .all(has_stable_text_projection))
    .then(|| history.measured_context_tokens(model_info))
    .flatten()
}

pub(super) struct PromptBudget {
    pub(super) initial_tokens: i128,
    pub(super) context_window: i64,
    instruction_tokens: i64,
    non_history_tokens: i64,
    measured_through: usize,
    protect_pending: bool,
}

impl PromptBudget {
    pub(super) fn measure(
        history: &ContextManager,
        turn_context: &TurnContext,
        context_window: i64,
        base_instructions: &BaseInstructions,
        prompt_tools: &[ToolSpec],
        model_info: &CatalogModel,
        summary_instruction: &ResponseItem,
    ) -> Self {
        // Keep the unclamped total so replacing an item cannot lose an overflow hidden by i64
        // saturation in the normal history estimator.
        let base_tokens =
            i128::try_from(approx_token_count(&base_instructions.text)).unwrap_or(i128::MAX);
        let instruction_tokens =
            crate::context_manager::estimate_item_token_count(summary_instruction);
        // History already accounts for recorded AdditionalTools. Reserve only the
        // separate inventory that request formatting will add to this prompt.
        let non_history_tokens = base_tokens.saturating_add(prompt_tool_token_count(
            prompt_tools,
            model_info.use_responses_lite,
        ));
        let base_tokens = non_history_tokens.saturating_add(i128::from(instruction_tokens));
        let audio_durations = &history.file_audio_durations;
        let original_items = history.annotated_items();
        // Byte estimates can greatly overstate encrypted reasoning. A compatible live receipt
        // already measures that prefix; estimate only additions and this exact summary instruction.
        // Otherwise, estimate the complete input.
        // Charge the current hosted tools even if the receipt already includes the old list.
        let measured = measured_text_usage(
            history,
            turn_context,
            base_instructions,
            prompt_tools,
            model_info,
        );
        let initial_tokens = measured.map_or_else(
            || {
                original_items
                    .iter()
                    .map(|item| {
                        i128::from(estimate_item_token_count_with_audio(item, audio_durations))
                    })
                    .fold(base_tokens, i128::saturating_add)
            },
            |(tokens, _)| i128::from(tokens).saturating_add(base_tokens),
        );
        Self {
            initial_tokens,
            context_window,
            instruction_tokens,
            non_history_tokens: i64::try_from(non_history_tokens).unwrap_or(i64::MAX),
            measured_through: measured.map_or(0, |(_, covered)| covered),
            protect_pending: turn_context
                .config
                .has_subagent_context_limits(&turn_context.session_source),
        }
    }

    /// Return whether the removed quotations were part of a measured input.
    /// The receipt doesn't break out their cost. Only cancel estimates that
    /// were actually added, including any quotes omitted on the last request.
    pub(super) fn omit_quotes(&mut self, history: &mut ContextManager) -> bool {
        let measured = self.measured_through.min(history.measured_quote_prefix());
        let mut removed = 0;
        let mut unknown_cost = false;
        let mut tokens = 0i128;
        for (i, entry) in history.annotated_items().iter().enumerate() {
            if crate::compact::user_history::is_quote(entry) {
                removed += usize::from(i < self.measured_through);
                if i < measured {
                    unknown_cost = true;
                    continue;
                }
                tokens = tokens.saturating_add(i128::from(
                    crate::context_manager::estimate_item_token_count(&entry.item),
                ));
            }
        }
        if history.omit_user_quotes() {
            self.measured_through -= removed;
            self.initial_tokens = self
                .initial_tokens
                .saturating_sub(tokens)
                .max(i128::from(self.non_history_tokens) + i128::from(self.instruction_tokens));
        }
        unknown_cost
    }

    pub(super) fn protects(&self, group: &HistoryItemGroup<'_>, sampled_through: u64) -> bool {
        group.source_position < self.measured_through
            || group.source.metadata.as_ref().is_some_and(|meta| {
                meta.history_sequence.is_some_and(|seq| {
                    seq <= sampled_through || (self.protect_pending && !meta.inherited_user_message)
                })
            })
    }

    pub(super) fn clipped_output(&self, group: &HistoryItemGroup<'_>) -> Option<ClippedToolOutput> {
        Some(ClippedToolOutput {
            sequence: group.source.metadata.as_ref()?.history_sequence?,
            non_history_tokens: self.non_history_tokens,
        })
    }

    // A protected last item can leave the request over budget without a
    // single rewrite. Report actual headroom, not just the rewrite count.
    pub(super) fn fit(
        &self,
        rewritten: usize,
        total: i128,
        clipped_output: Option<ClippedToolOutput>,
    ) -> HistoryFit {
        let initial = i64::try_from(self.initial_tokens).unwrap_or(i64::MAX);
        let total = i64::try_from(total).unwrap_or(i64::MAX);
        HistoryFit {
            deferred: None,
            clipped_output,
            trimmed: (rewritten, initial.saturating_sub(total)),
            instruction_budget: Some(
                self.context_window
                    .saturating_sub(total)
                    .saturating_add(self.instruction_tokens),
            ),
        }
    }
}

pub(crate) fn prompt_tool_token_count(tools: &[ToolSpec], use_responses_lite: bool) -> i128 {
    if tools.is_empty() {
        return 0;
    }
    let serialized = if use_responses_lite {
        create_tools_json_for_responses_lite(tools).and_then(|tools| serde_json::to_string(&tools))
    } else {
        serde_json::to_string(tools)
    };
    // Invalid definitions will fail request serialization too. Do not treat
    // an unmeasurable inventory as free input while preparing that request.
    serialized
        .map(|json| i128::try_from(approx_token_count(&json)).unwrap_or(i128::MAX))
        .unwrap_or(i128::MAX)
}
