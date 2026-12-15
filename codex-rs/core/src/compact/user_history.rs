//! Keep selected source messages separate from both the generated handoff and
//! live user input.

use super::COMPACT_USER_MESSAGE_MAX_TOKENS;
use super::SUMMARY_PREFIX;
use crate::Prompt;
use crate::compact_remote_history::measured_text_usage;
use crate::compact_remote_history::newest_history_item_groups;
use crate::compact_remote_history::prompt_tool_token_count;
use crate::compact_remote_v2::RETAINED_MESSAGE_TOKEN_BUDGET;
use crate::context::AnsweredQuestion;
use crate::context::CompactionSummary;
use crate::context::ContextualUserFragment;
use crate::context::is_user_authorization_message;
use crate::context::world_state::ActiveInputContext;
use crate::context_manager::ContextManager;
use crate::context_manager::estimate_item_token_count;
use crate::context_manager::estimate_item_token_count_with_audio;
use crate::session::FileAudioDurations;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn::build_prompt;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_history::UserHistoryMarker;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use codex_protocol::protocol::USER_MESSAGE_BEGIN;
use codex_protocol::turn_input::TurnInput;
use codex_protocol::turn_input::TurnInputRequest;
use codex_protocol::user_input::UserInput;
use codex_utils_output_truncation::approx_token_count;

mod sources;
pub(super) use sources::Sources;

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

pub(crate) fn is_quote(entry: &ResponseItemEnvelope) -> bool {
    entry.metadata.as_ref().is_some_and(is_quotation)
}

pub(crate) fn omit_from_request(
    items: &mut Vec<ResponseItem>,
    metadata: &mut Vec<Option<CodexHarnessMetadata>>,
) -> bool {
    let mut index = 0;
    let before = items.len();
    items.retain(|_| {
        let keep = !metadata
            .get(index)
            .and_then(Option::as_ref)
            .is_some_and(is_quotation);
        index += 1;
        keep
    });
    metadata.retain(|meta| !meta.as_ref().is_some_and(is_quotation));
    items.len() < before
}

fn is_quotation(meta: &CodexHarnessMetadata) -> bool {
    meta.user_history == Some(UserHistoryMarker::Quotation)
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

#[derive(Default)]
pub(crate) struct Selection(Vec<ResponseItemEnvelope>);

// The destination limit applies even when the writer selected no quotations
pub(crate) struct ReplacementPlan {
    quotes: Vec<ResponseItemEnvelope>,
    window: i64,
    budget: ReplacementBudget,
    quote_budget: i64,
}

pub(crate) struct ReplacementBudget {
    history_limit: i64,
    modalities: Vec<InputModality>,
    overhead: i64,
}

fn quote_window(step: &StepContext) -> Option<i64> {
    let turn = &step.turn;
    let model = &step.settings.model_info;
    let mut window = model.usable_context_window()?;
    let threshold = turn.config.model_post_turn_compact_threshold_percent;
    if threshold > 0 {
        window = window.min(window.saturating_mul(i64::from(threshold)) / 100);
    }
    if turn.config.model_auto_compact_token_limit_scope == AutoCompactTokenLimitScope::Total
        && let Some(limit) = model.auto_compact_token_limit()
    {
        window = window.min(limit);
    }
    Some(window)
}

fn prompt_overhead(prompt: &Prompt, step: &StepContext) -> Option<i64> {
    let base = i64::try_from(approx_token_count(&prompt.base_instructions.text)).ok()?;
    let tools = prompt_tool_token_count(&prompt.tools, step.settings.model_info.use_responses_lite);
    let schema = match &prompt.output_schema {
        None => 0,
        Some(value) => {
            i64::try_from(approx_token_count(&serde_json::to_string(value).ok()?)).ok()?
        }
    };
    base.checked_add(i64::try_from(tools).ok()?)?
        .checked_add(schema)
}

pub(crate) async fn replacement_overhead(session: &Session, step: &StepContext) -> Option<i64> {
    // Incremental windows record the instructions and tool declarations in
    // history. Hosted tools and the output schema stay at the top level.
    let prompt = build_prompt(
        Vec::new(),
        step,
        session.get_prompt_base_instructions().await,
        step.incremental_tools_enabled(),
    );
    prompt_overhead(&prompt, step)
}

impl Selection {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) async fn prepare(
        self,
        session: &Session,
        step: &StepContext,
    ) -> Option<ReplacementPlan> {
        let budget = ReplacementBudget::for_step(session, step).await?;
        // Don't add optional quotes without a usable model window
        let mut window = quote_window(step).unwrap_or_default();
        if let Some(threshold) = crate::session::async_compaction::threshold(session, step) {
            window = window.min(threshold);
        }
        Some(ReplacementPlan {
            quotes: self.0,
            window: window.saturating_sub(budget.overhead),
            budget,
            quote_budget: COMPACT_USER_MESSAGE_MAX_TOKENS as i64,
        })
    }

    pub(super) async fn prepare_local(
        self,
        session: &Session,
        step: &StepContext,
        retained: &[ResponseItemEnvelope],
        audio: &FileAudioDurations,
    ) -> Option<ReplacementPlan> {
        let mut prepared = self.prepare(session, step).await?;
        if prepared.quotes.is_empty() {
            return Some(prepared);
        }
        // Local compaction budgets the conversation separately from
        // client context. Media and pending input get first claim.
        for entry in retained {
            prepared.quote_budget = prepared
                .quote_budget
                .saturating_sub(conversation_cost(entry, audio));
        }
        Some(prepared)
    }
}

fn budgeted_conversation(entry: &ResponseItemEnvelope) -> bool {
    !entry.is_always_retained()
        && !CompactionSummary::is_item(&entry.item)
        && (matches!(&entry.item, ResponseItem::Message { role, .. } if role == "user")
            || matches!(entry.item, ResponseItem::AgentMessage { .. }))
}

fn conversation_cost(entry: &ResponseItemEnvelope, audio: &FileAudioDurations) -> i64 {
    if budgeted_conversation(entry) {
        return estimate_item_token_count_with_audio(&entry.item, audio);
    }
    0
}

pub(crate) struct ReplacementFit {
    tokens: i128,
    pub(crate) dropped_images: usize,
}

impl ReplacementBudget {
    pub(crate) async fn for_step(session: &Session, step: &StepContext) -> Option<Self> {
        let model = &step.settings.model_info;
        let mut limit = model.usable_context_window();
        let turn = &step.turn;
        // A capped child can't continue at the total trigger, even when the
        // model window has room. The replacement itself doesn't count towards a
        // trigger that excludes the new prefix.
        if turn
            .config
            .has_subagent_context_limits(&turn.session_source)
            && turn.config.model_auto_compact_token_limit_scope == AutoCompactTokenLimitScope::Total
            && let Some(trigger) = model.auto_compact_token_limit()
        {
            let buffer = step
                .token_budget
                .as_ref()
                .map_or(0, crate::config::TokenBudgetConfig::fallback_buffer_tokens);
            let trigger = trigger.saturating_add(buffer);
            limit = Some(limit.map_or(trigger, |limit| limit.min(trigger)));
        }
        // A configured trigger can be the only known hard limit
        let limit = limit?;
        let overhead = replacement_overhead(session, step).await?;
        Some(Self {
            history_limit: limit.saturating_sub(overhead),
            modalities: model.input_modalities.clone(),
            overhead,
        })
    }

    fn check_fit(&self, tokens: i128) -> codex_protocol::error::Result<()> {
        if tokens >= i128::from(self.history_limit) {
            return Err(codex_protocol::error::CodexErr::Fatal(format!(
                "Compaction would leave an estimated {tokens} tokens of history with room for {}. The conversation history was not changed.",
                self.history_limit.max(0)
            )));
        }
        Ok(())
    }

    pub(crate) fn check_complete(
        &self,
        history: &ContextManager,
        items: &[ResponseItemEnvelope],
        rejected_audio: &std::collections::BTreeSet<String>,
    ) -> codex_protocol::error::Result<()> {
        let costs = history.replacement_costs(items, &self.modalities, rejected_audio);
        self.check_fit(costs.into_iter().map(i128::from).sum())
    }
}

impl ReplacementPlan {
    pub(crate) fn fit_replacement(
        &mut self,
        history: &ContextManager,
        active: &ActiveInputContext<'_>,
        prefix: &[ResponseItemEnvelope],
        before_suffix: usize,
        items: &mut Vec<ResponseItemEnvelope>,
        rejected_audio: &std::collections::BTreeSet<String>,
    ) -> codex_protocol::error::Result<ReplacementFit> {
        let costs = history.replacement_costs(items, &self.budget.modalities, rejected_audio);
        let mut total = costs.iter().copied().map(i128::from).sum::<i128>();
        if total < i128::from(self.budget.history_limit) {
            return Ok(ReplacementFit {
                tokens: total,
                dropped_images: 0,
            });
        }

        // The live suffix can displace old conversation selected under a
        // carryover budget. That includes sampled text and agent messages
        // retained by custom summaries, not just media and client context.
        let sampled = crate::context_manager::sampled_through(prefix);
        let mut optional = Vec::new();
        for group in newest_history_item_groups(
            &items[..before_suffix],
            ResponseItemEnvelope::is_always_retained,
        ) {
            let source = group.source;
            if (source.is_always_retained() && source.has_explicit_retention_pin())
                || active.contains(source)
                || crate::compact_pending_input::pending_media(source)
                || !source
                    .metadata
                    .as_ref()
                    .and_then(|m| m.history_sequence)
                    .is_some_and(|seq| seq <= sampled)
                || group.tool_call.is_some()
            {
                continue;
            }
            if crate::compact_remote_v2::is_client_authored_developer_message(source)
                || crate::compact_retained_tool_outputs::is_retained_tool_output(source)
                || budgeted_conversation(source)
            {
                let start = group.source_position;
                optional.push(start..start + 1 + usize::from(group.attached_notice.is_some()));
            }
        }
        let mut keep = vec![true; items.len()];
        for group in optional.into_iter().rev() {
            for index in group {
                total -= i128::from(costs[index]);
                keep[index] = false;
            }
            if total < i128::from(self.budget.history_limit) {
                break;
            }
        }
        self.budget.check_fit(total)?;
        let mut keep = keep.into_iter();
        let mut dropped_images = 0;
        items.retain(|entry| {
            if keep.next().unwrap_or(true) {
                return true;
            }
            dropped_images += crate::compact_remote_v2::retained_input_image_count(&entry.item);
            // Only surviving media compete with quotations for the local
            // conversation allowance. V2 starts at the full cap.
            self.quote_budget = self
                .quote_budget
                .saturating_add(conversation_cost(entry, &history.file_audio_durations))
                .min(COMPACT_USER_MESSAGE_MAX_TOKENS as i64);
            false
        });
        Ok(ReplacementFit {
            tokens: total,
            dropped_images,
        })
    }

    pub(crate) fn fits_extra(
        &self,
        fit: &ReplacementFit,
        history: &ContextManager,
        extra: &[ResponseItemEnvelope],
        rejected_audio: &std::collections::BTreeSet<String>,
    ) -> bool {
        let cost = history
            .replacement_costs(extra, &self.budget.modalities, rejected_audio)
            .into_iter()
            .map(i128::from)
            .sum::<i128>();
        fit.tokens + cost < i128::from(self.budget.history_limit)
    }

    pub(crate) fn restore(
        self,
        suffix: &[ResponseItemEnvelope],
        replacement: &mut Vec<ResponseItemEnvelope>,
        latest_reply: Option<u64>,
        audio: &FileAudioDurations,
    ) {
        if self.quotes.is_empty() {
            return;
        }
        // An answer or new instruction accepted during generation can supersede
        // the selection. Never consult the text of a privileged review answer.
        if suffix
            .iter()
            .any(|entry| is_user_input(&entry.item, entry.metadata.as_ref()))
            || latest_reply.is_some_and(|cutoff| {
                self.quotes.iter().any(|entry| {
                    entry
                        .metadata
                        .as_ref()
                        .and_then(|meta| meta.user_input_order)
                        .is_none_or(|order| order <= cutoff)
                })
            })
        {
            return;
        }
        let Some(summary) = replacement.iter().position(|entry| {
            entry
                .metadata
                .as_ref()
                .is_some_and(|meta| meta.compaction_output)
                && CompactionSummary::is_item(&entry.item)
        }) else {
            return;
        };
        // Pending input, retained media, and recovered tool results take
        // precedence. Check again when the next request is available.
        let mut available = self.window;
        let mut retained = RETAINED_MESSAGE_TOKEN_BUDGET as i64;
        for (index, entry) in replacement.iter().enumerate() {
            let cost = estimate_item_token_count_with_audio(&entry.item, audio);
            available = available.saturating_sub(cost);
            if index != summary {
                retained = retained.saturating_sub(cost);
            }
        }
        // A qualification can occupy a different message from the rule it limits
        let cost = self
            .quotes
            .iter()
            .map(|q| estimate_item_token_count(&q.item))
            .sum::<i64>();
        if cost > retained.min(self.quote_budget) || cost >= available {
            return;
        }
        // Both the quotations and the model's notes travel in the user
        // channel. Mark the change of speaker where the notes begin.
        let ResponseItem::Message { content, .. } = &mut replacement[summary].item else {
            return;
        };
        let [ContentItem::InputText { text }] = content.as_mut_slice() else {
            return;
        };
        let Some(notes) = text
            .strip_prefix(SUMMARY_PREFIX)
            .and_then(|s| s.strip_prefix('\n'))
        else {
            return;
        };
        let lead = codex_prompts::SUMMARY_QUOTATION_NOTE;
        if !notes.starts_with(lead) {
            if approx_token_count(lead) as i64 >= available - cost {
                return;
            }
            text.insert_str(SUMMARY_PREFIX.len() + 1, lead);
        }
        replacement.splice(summary..summary, self.quotes);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuoteProjection {
    Absent,
    Included { overhead: i64 },
    Omitted { version: u64 },
}

impl QuoteProjection {
    pub(crate) fn included(self) -> bool {
        matches!(self, Self::Included { .. })
    }
}

/// Pre-turn compaction can't price input that's still in the queue. Drop the
/// entire optional selection if the projected request no longer has room.
pub(crate) fn fit_request(
    items: &mut Vec<ResponseItemEnvelope>,
    prompt: &Prompt,
    step: &StepContext,
    history: &ContextManager,
    async_threshold: Option<i64>,
    force_omit: bool,
) -> QuoteProjection {
    if !items.iter().any(is_quote) {
        return QuoteProjection::Absent;
    }
    if !force_omit
        && !history.suppress_user_quotes()
        && let Some(window) = quote_window(step).map(|window| {
            if history.measured_quote_prefix() == 0 {
                window.min(async_threshold.unwrap_or(i64::MAX))
            } else {
                window
            }
        })
        && let Some(overhead) = prompt_overhead(prompt, step)
        && let Some(limit) = window.checked_sub(overhead)
        && limit > 0
    {
        // The provider counts the base instructions, tools, and schema.
        // Only the history estimate needs the smaller, net allowance.
        let fits_estimate = || {
            items
                .iter()
                .map(|entry| {
                    estimate_item_token_count_with_audio(&entry.item, &history.file_audio_durations)
                })
                .fold(0, i64::saturating_add)
                < limit
        };
        // Encrypted reasoning can cost far less than its byte estimate.
        // Only compare the full projection and verify call pairs if the
        // receipt could save quotations we'd otherwise have to drop.
        let can_use_receipt = || {
            history.measured_quote_prefix() != 0
                && items.as_slice() == history.annotated_items()
                && measured_text_usage(
                    history,
                    &step.turn,
                    &prompt.base_instructions,
                    &prompt.tools,
                    &step.settings.model_info,
                )
                .is_some()
        };
        if history.usage_with_quotes(overhead) < window && (fits_estimate() || can_use_receipt()) {
            return QuoteProjection::Included { overhead };
        }
    }
    items.retain(|entry| !is_quote(entry));
    QuoteProjection::Omitted {
        version: history.history_version(),
    }
}
