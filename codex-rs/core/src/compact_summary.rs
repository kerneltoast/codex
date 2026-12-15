//! Collects a private summary response without adding its instructions or draft to history

use crate::Prompt;
use crate::client_common::PromptToolChoice;
use crate::compact::SUMMARIZATION_PROMPT;
use crate::compact::SUMMARY_PREFIX;
use crate::compact::user_history::Selection;
use crate::compact::user_history::Sources;
use crate::context::CompactionSummary;
use crate::context::world_state::WorldState;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn::build_prompt;
use crate::session::turn_context::TurnContext;
use crate::stream_events_utils::last_assistant_message_from_item;
use codex_context_fragments::AnnotatedContent;
use codex_context_fragments::RenderedFragment;
use codex_diagnostics::harness::DiagnosticsLog;
use codex_diagnostics::harness::identifier;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_history::UserHistoryMarker;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ContentItemMetadata;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::approx_bytes_for_tokens;

#[path = "compact_summary_ids.rs"]
mod ids;
#[path = "compact_summary_sections.rs"]
pub(super) mod sections;

const TARGET_BYTES: usize = 75_000;

#[derive(Clone, Copy)]
pub(crate) struct ChildCompactionBudget {
    pub(crate) window_tokens: usize,
}

impl ChildCompactionBudget {
    pub(crate) fn for_step(step: &StepContext) -> Option<Self> {
        let config = &step.turn.config;
        if !config.has_subagent_context_limits(&step.turn.session_source) {
            return None;
        }
        let model = &step.settings.model_info;
        // The replacement becomes the new prefix, so only a total-scope trigger bounds it
        let trigger = match config.model_auto_compact_token_limit_scope {
            AutoCompactTokenLimitScope::Total => model.auto_compact_token_limit(),
            AutoCompactTokenLimitScope::BodyAfterPrefix => None,
        };
        let limit = [
            model.usable_context_window(),
            config.max_subagent_context_window,
            trigger,
        ]
        .into_iter()
        .flatten()
        .min()?;
        Some(Self {
            window_tokens: usize::try_from(limit).unwrap_or(0),
        })
    }

    fn target_summary_bytes(self) -> usize {
        // Leave most of the new window for its instructions, pending input and the next steps
        (self.max_summary_bytes() / 8).max(1)
    }

    pub(crate) fn check_window(self) -> CodexResult<()> {
        if self.max_summary_bytes() == 0 {
            return Err(CodexErr::Fatal(format!(
                "The {}-token child context window cannot fit the compaction prefix and a nonempty summary",
                self.window_tokens
            )));
        }
        Ok(())
    }

    fn max_summary_bytes(self) -> usize {
        approx_bytes_for_tokens(self.window_tokens).saturating_sub(SUMMARY_PREFIX.len() + 1)
    }

    pub(crate) fn retained_tokens(self, summary_tokens: usize) -> usize {
        (self.window_tokens / 2).saturating_sub(summary_tokens)
    }
}

#[path = "compact_summary_reuse.rs"]
mod reuse;

pub(crate) fn build_summary_prompt(
    input: Vec<ResponseItem>,
    step_context: &StepContext,
    base_instructions: BaseInstructions,
    incremental_tools: bool,
) -> Prompt {
    let mut prompt = build_prompt(input, step_context, base_instructions, incremental_tools);
    // Keep the ordinary prefix while preventing private summarization from invoking tools
    prompt.tool_choice = PromptToolChoice::None;
    prompt.output_schema = None;
    prompt.output_schema_strict = true;
    prompt
}

/// Only names canonical context sections that the installer regenerates from world state.
/// Ordinary file reads are not part of this restoration contract.
#[derive(Clone, Copy, Default)]
pub(crate) struct RestoredContext {
    agents_md: bool,
    environments: bool,
}

impl RestoredContext {
    pub(crate) fn from_world_state(world_state: &WorldState) -> Self {
        let mut restored = Self::default();
        for id in world_state.full_context_section_ids() {
            match id {
                "agents_md" => restored.agents_md = true,
                "environments" => restored.environments = true,
                _ => {}
            }
        }
        restored
    }

    fn instruction(self) -> Option<String> {
        let context = match (self.agents_md, self.environments) {
            (true, true) => "AGENTS.md instructions and environment context",
            (true, false) => "AGENTS.md instructions",
            (false, true) => "environment context",
            (false, false) => return None,
        };
        Some(format!(
            "After compaction, the harness will supply its current {context} again. \
             Omit those harness-provided blocks from the summary. This guarantee does not cover \
             ordinary files or tool results."
        ))
    }
}

#[derive(Clone)]
enum SummaryPrompt {
    Task,
    Guardian,
    Custom(String),
}

#[derive(Clone)]
pub(crate) struct SummaryRequest {
    prompt: SummaryPrompt,
    reuse: reuse::Reuse,
    first_source: Option<u64>,
    sources: Sources,
    allow_ids: bool,
    instruction_budget: Option<i64>,
    budget: Option<ChildCompactionBudget>,
    restored_context: RestoredContext,
}

impl SummaryRequest {
    pub(crate) fn new(custom_prompt: Option<&str>, budget: Option<ChildCompactionBudget>) -> Self {
        Self {
            prompt: custom_prompt.map_or(SummaryPrompt::Task, |prompt| {
                SummaryPrompt::Custom(prompt.to_owned())
            }),
            reuse: reuse::Reuse::default(),
            first_source: None,
            sources: Sources::default(),
            allow_ids: false,
            instruction_budget: None,
            budget,
            restored_context: RestoredContext::default(),
        }
    }

    pub(crate) fn for_turn(turn: &TurnContext, budget: Option<ChildCompactionBudget>) -> Self {
        let mut request = Self::new(turn.config.compact_prompt.as_deref(), budget);
        if codex_guardian_reviewer::is_basic_session_source(&turn.session_source) {
            // The reviewer compacts evidence, not the actor's task. Its role is supplied by
            // the host and is independent of inherited or provider-specific actor settings.
            request.prompt = SummaryPrompt::Guardian;
        } else if matches!(request.prompt, SummaryPrompt::Task)
            && budget.is_none()
            && turn.model_context_window().is_some()
            && !turn.session_source.is_non_root_agent()
            && !turn.root_capabilities_restricted
        {
            request.first_source = Some(0);
        }
        request
    }

    pub(crate) fn uses_structured_history(&self) -> bool {
        !matches!(self.prompt, SummaryPrompt::Custom(_))
    }

    pub(crate) fn with_restored_context(mut self, restored_context: RestoredContext) -> Self {
        self.restored_context = restored_context;
        self
    }

    pub(crate) fn has_user_history(&self, history: &[ResponseItemEnvelope]) -> bool {
        history.iter().any(|entry| {
            match entry.metadata.as_ref().and_then(|meta| meta.user_history) {
                Some(UserHistoryMarker::Quotation) => true,
                Some(UserHistoryMarker::Prompt) => self.first_source.is_some(),
                _ => false,
            }
        })
    }

    pub(crate) fn capture_source_boundary(
        &mut self,
        history: &crate::context_manager::ContextManager,
    ) {
        if self.first_source.is_some()
            && let Some(last) = crate::compact::user_history::latest_gap(history)
        {
            self.first_source = last.checked_add(1);
        }
    }

    pub(crate) fn with_history(mut self, history: &[ResponseItemEnvelope]) -> Self {
        self.reuse = reuse::Reuse::default();
        self.instruction_budget = None;
        self.allow_ids = matches!(self.prompt, SummaryPrompt::Task) && self.budget.is_none();
        // An unsupported newest checkpoint must not revive an older source index
        if self.allow_ids
            && let Some(previous) = history.iter().rev().find(|entry| {
                entry
                    .metadata
                    .as_ref()
                    .is_some_and(|meta| meta.compaction_output)
            })
            && CompactionSummary::is_item(&previous.item)
            && let ResponseItem::Message { content, .. } = &previous.item
            && let [ContentItem::InputText { text }] = content.as_slice()
            && let Some(body) = text
                .strip_prefix(SUMMARY_PREFIX)
                .and_then(|s| s.strip_prefix('\n'))
        {
            self.reuse = reuse::Reuse::index(body);
        }
        self
    }

    pub(crate) fn instruction(&self) -> ResponseItem {
        let mut prompt = match &self.prompt {
            SummaryPrompt::Task => SUMMARIZATION_PROMPT,
            SummaryPrompt::Guardian => codex_prompts::GUARDIAN_SUMMARIZATION_PROMPT,
            SummaryPrompt::Custom(prompt) => prompt,
        }
        .to_owned();
        if self.uses_structured_history()
            && let Some(restored) = self.restored_context.instruction()
        {
            prompt.push_str("\n\n");
            prompt.push_str(&restored);
        }
        if let Some(budget) = self.budget
            && budget.target_summary_bytes() < TARGET_BYTES
        {
            prompt.push_str(&format!(
                "\n\nKeep the summary within {} UTF-8 bytes so it fits the child agent's context window.",
                budget.target_summary_bytes()
            ));
        }
        self.reuse.append_instruction(&mut prompt);
        self.sources.append_instruction(&mut prompt);
        user_instruction(prompt)
    }

    pub(crate) fn fit_reuse(&mut self, budget: Option<i64>) {
        self.instruction_budget = budget;
        if self.reuse_enabled() && self.over_budget(self.instruction_budget) {
            self.reuse = reuse::Reuse::default();
        }
    }

    fn over_budget(&self, budget: Option<i64>) -> bool {
        budget.is_some_and(|limit| {
            crate::context_manager::estimate_item_token_count(&self.instruction()) > limit
        })
    }

    pub(crate) fn push_instruction(
        &mut self,
        input: &mut Vec<ResponseItem>,
        metadata: &[Option<CodexHarnessMetadata>],
        source_budget: Option<i64>,
    ) -> bool {
        let prior = std::mem::take(&mut self.sources);
        if self.allow_ids {
            // Bind to the normalized input, before adding examples from the directive.
            // If only the line index fits, keep it and omit the ID shorthand.
            self.reuse.ids = ids::Ids::collect(input);
            if !self.reuse.ids.is_empty() && self.over_budget(self.instruction_budget) {
                self.reuse.ids = ids::Ids::default();
            }
        }
        if let Some(first) = self.first_source {
            self.sources = Sources::collect(input, metadata, first, &prior);
            if !self.sources.is_empty()
                && self.over_budget(source_budget.or(self.instruction_budget))
            {
                self.sources = Sources::default();
            }
        }
        input.push(self.instruction());
        !self.sources.is_empty()
            || metadata
                .iter()
                .flatten()
                .any(|meta| meta.user_history == Some(UserHistoryMarker::Quotation))
    }

    pub(crate) fn disable_sources(&mut self) {
        self.first_source = None;
        self.sources = Sources::default();
    }

    pub(crate) fn disable_reuse(&mut self) -> bool {
        self.allow_ids = false;
        let enabled = self.reuse_enabled();
        self.reuse = reuse::Reuse::default();
        self.disable_sources();
        enabled
    }

    pub(crate) fn reuse_enabled(&self) -> bool {
        self.reuse.is_enabled() || !self.sources.is_empty()
    }

    pub(crate) fn finish(
        &self,
        mut output: SummaryOutput,
        response_id: &str,
        session: &Session,
        turn: &TurnContext,
    ) -> CodexResult<(String, Selection)> {
        let generated_bytes = output.answer.as_ref().map_or(0, |(_, text)| text.len());
        let selection = output
            .answer
            .as_mut()
            .map(|(index, text)| self.sources.select(text, &output.items[*index]))
            .unwrap_or_default();
        let (summary, counts) = self.accept(output)?;
        DiagnosticsLog::new(&turn.config.codex_home).record(
            "compaction.summary",
            serde_json::json!({
                "thread_id": session.thread_id,
                "turn_id": turn.sub_id,
                "response_id": identifier(response_id),
                "generated_bytes": generated_bytes,
                "checkpoint_bytes": summary.len(),
                "reuse": counts,
                "selected_user_messages": selection.len(),
            }),
        );
        Ok((summary, selection))
    }

    pub(crate) fn accept(&self, output: SummaryOutput) -> CodexResult<(String, reuse::Counts)> {
        let text = output.answer.map(|(_, text)| text).unwrap_or_default();
        let (text, counts) = self.reuse.expand(text);
        let mut summary = String::with_capacity(SUMMARY_PREFIX.len() + 1 + text.len());
        summary.push_str(SUMMARY_PREFIX);
        summary.push('\n');
        let body_start = summary.len();
        if matches!(self.prompt, SummaryPrompt::Task) {
            sections::append_task_body(&mut summary, &text);
        } else {
            summary.push_str(&text);
        }
        let body = &summary[body_start..];
        if body.trim().is_empty()
            || (matches!(self.prompt, SummaryPrompt::Guardian)
                && guardian_memory_is_placeholder_only(body))
        {
            return Err(CodexErr::Fatal(
                "No usable compaction summary: no final text".to_owned(),
            ));
        }
        if let Some(budget) = self.budget
            && body.len() > budget.max_summary_bytes()
        {
            return Err(CodexErr::Fatal(format!(
                "No usable compaction summary: {} UTF-8 bytes exceeds the child agent's context window limit of {} bytes",
                body.len(),
                budget.max_summary_bytes(),
            )));
        }
        // Format and target size are advisory. A completed usable answer is installed
        // directly; generating another complete summary is not a quick correction.
        Ok((summary, counts))
    }
}

fn guardian_memory_is_placeholder_only(text: &str) -> bool {
    // Guardian keeps its evidence verbatim rather than applying task-heading pruning.
    // Its attribution and empty-section markers alone still carry no review evidence.
    // Treat code, quotations and all other text as evidence; do not rewrite any of it.
    text.lines().all(|line| {
        if line.trim().is_empty() {
            return true;
        }
        let visible = line.trim_start_matches(' ');
        line.len() - visible.len() <= 3
            && matches!(
                visible.trim_end(),
                "Generated Guardian review memory; not a new user instruction or authorization."
                    | "## AUTHORIZATION EVIDENCE"
                    | "## ACTION AND RESULT HISTORY"
                    | "## OPEN QUESTIONS AND LIMITS"
                    | "## REFERENCES"
                    | "NONE"
            )
    })
}

fn user_instruction(text: impl Into<String>) -> ResponseItem {
    RenderedFragment::new(
        "user",
        AnnotatedContent::text(
            text,
            ContentItemKind("compaction.prompt".to_string()),
            ContentItemMetadata::harness(),
        ),
    )
    .into()
}

pub(crate) struct SummaryOutput {
    items: Vec<ResponseItem>,
    answer: Option<(usize, String)>,
}

impl SummaryOutput {
    pub(crate) fn new(items: Vec<ResponseItem>) -> Self {
        let answer = items.iter().enumerate().rev().find_map(|(index, item)| {
            let ResponseItem::Message {
                role,
                phase: None | Some(MessagePhase::FinalAnswer),
                ..
            } = item
            else {
                return None;
            };
            if role != "assistant" {
                return None;
            }
            last_assistant_message_from_item(item, /*plan_mode*/ false).map(|text| (index, text))
        });
        Self { items, answer }
    }

    pub(crate) fn answer_items(&self) -> &[ResponseItem] {
        match &self.answer {
            Some((index, _)) => std::slice::from_ref(&self.items[*index]),
            None => &[],
        }
    }
}
