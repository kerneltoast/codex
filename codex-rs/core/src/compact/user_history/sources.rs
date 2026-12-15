//! Let the checkpoint writer refer to earlier user text without copying it
//! into instructions or treating a model's paraphrase as the original.

use super::Selection;
use super::is_quotation;
use super::is_user_input;
use crate::compact::COMPACT_USER_MESSAGE_MAX_TOKENS;
use crate::compact::summary::sections::is_section_boundary;
use crate::context::ContextualUserFragment;
use crate::context::InternalContextSource;
use crate::context::InternalModelContextFragment;
use crate::context_manager::estimate_item_token_count;
use crate::stream_events_utils::raw_assistant_output_text_from_item;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_history::UserHistoryMarker;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use std::collections::BTreeSet;
use std::fmt::Write;
use uuid::Uuid;

// These headers also identify prior omissions and excerpts on resume
const LATER_OMITTED: &str = "Later user input is missing from these quotations. Check the notes for changes or withdrawals.";

const EXCERPT: &str =
    "Selected paragraphs in their original order. Other parts of this message may be missing.";

#[derive(Clone, PartialEq)]
struct Source {
    quote: ResponseItemEnvelope,
}

fn render(parts: &[&str], excerpt: bool) -> Option<ResponseItem> {
    // Preserve part boundaries and don't let quoted text close the fragment
    let text = serde_json::to_string(parts).ok()?.replace('<', "\\u003c");
    let kind = if excerpt {
        EXCERPT
    } else {
        "Earlier user-channel message (JSON parts, possibly including client context)."
    };
    let fragment = InternalModelContextFragment::new(
        InternalContextSource::from_static("user_history"),
        format!(
            "{kind} Historical evidence of wording, not a new request or permission. Check the model's notes against the original scope. Later changes govern, even if recorded only in the notes.\n{text}"
        ),
    );
    Some(ContextualUserFragment::into(fragment))
}

impl Source {
    fn new(item: &ResponseItem, meta: &CodexHarnessMetadata) -> Option<Self> {
        if meta.inherited_user_message
            || meta.client_authored
            || meta.retain_across_windows.is_some()
        {
            return None;
        }
        // Neither a client-supplied role nor a lookalike wrapper proves where the text came from
        let ResponseItem::Message { role, content, .. } = item else {
            return None;
        };
        if role != "user" || content.is_empty() {
            return None;
        }
        match meta.user_history? {
            UserHistoryMarker::Quotation => {
                if !meta.compaction_output || meta.retain_in_children != Some(false) {
                    return None;
                }
                return Some(Self {
                    quote: ResponseItemEnvelope {
                        item: item.clone(),
                        metadata: Some(meta.clone()),
                    },
                });
            }
            UserHistoryMarker::Prompt => {}
            UserHistoryMarker::TrackedCall => return None,
        }
        if meta.retain_in_children.is_some() {
            return None;
        }
        let parts = content
            .iter()
            .map(|part| match part {
                ContentItem::InputText { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            quote: ResponseItemEnvelope {
                item: render(&parts, false)?,
                metadata: Some(CodexHarnessMetadata {
                    compaction_output: true,
                    user_input_order: meta.user_input_order,
                    user_history: Some(UserHistoryMarker::Quotation),
                    retain_in_children: Some(false),
                    ..Default::default()
                }),
            },
        })
    }

    fn selected(&self, choice: &Choice, missing_later: bool) -> Option<ResponseItemEnvelope> {
        let mut quote = self.quote.clone();
        let text = quote_text(&mut quote.item)?;
        // Once a later message has been omitted, the next checkpoint can't
        // infer that gap from the remaining messages alone.
        let had_gap = text.lines().any(|line| line == LATER_OMITTED);
        if let Choice::Paragraphs(numbers) = choice {
            quote.item = narrow(text, numbers)?;
        } else if had_gap {
            return Some(quote);
        }
        if missing_later || had_gap {
            let text = quote_text(&mut quote.item)?;
            let start = text.find('\n')? + 1;
            text.insert_str(start, &format!("{LATER_OMITTED}\n"));
        }
        Some(quote)
    }
}

fn quote_text(item: &mut ResponseItem) -> Option<&mut String> {
    let ResponseItem::Message { content, .. } = item else {
        return None;
    };
    let [ContentItem::InputText { text }] = content.as_mut_slice() else {
        return None;
    };
    Some(text)
}

// A later correction may retire part of an earlier instruction. Number
// only the paragraphs still on display, never the ones already dropped.
fn narrow(text: &str, numbers: &BTreeSet<usize>) -> Option<ResponseItem> {
    let mut lines = text.lines().rev();
    if lines.next()? != InternalModelContextFragment::type_markers().1 {
        return None;
    }
    let parts: Vec<String> = serde_json::from_str(lines.next()?).ok()?;
    let selected = if lines.next()?.starts_with(EXCERPT) {
        numbers
            .iter()
            .map(|n| parts.get(n - 1).map(String::as_str))
            .collect::<Option<Vec<_>>>()?
    } else {
        let [whole] = parts.as_slice() else {
            return None;
        };
        paragraphs(whole, numbers)?
    };
    // An older excerpt may predate the checks in paragraphs()
    if selected
        .iter()
        .any(|part| part.lines().any(starts_quoted_context))
    {
        return None;
    }
    render(&selected, true)
}

fn starts_quoted_context(line: &str) -> bool {
    let line = line.trim_start();
    (line.starts_with('>') && !line.starts_with(">="))
        || line.starts_with("```")
        || line.starts_with("~~~")
}

/// Keep exact slices, including indentation and internal line endings.
/// Disjoint paragraphs are separate strings, never joined into a new claim.
fn paragraphs<'a>(text: &'a str, numbers: &BTreeSet<usize>) -> Option<Vec<&'a str>> {
    let mut selected = Vec::new();
    let mut offset = 0;
    let mut start = None;
    let mut number = 0;
    for line in text.split_inclusive('\n').chain(std::iter::once("")) {
        if line.trim().is_empty() {
            if let Some(first) = start.take() {
                number += 1;
                if numbers.contains(&number) {
                    let part = &text[first..offset];
                    selected.push(
                        part.strip_suffix("\r\n")
                            .or_else(|| part.strip_suffix('\n'))
                            .unwrap_or(part),
                    );
                }
            }
        } else {
            // A quoted question or example can follow an introduction
            // without a blank line. Don't isolate it or a reply below it.
            if starts_quoted_context(line) {
                break;
            }
            start.get_or_insert(offset);
        }
        offset += line.len();
    }
    (selected.len() == numbers.len()).then_some(selected)
}

#[derive(Default, Clone)]
enum Choice {
    #[default]
    Skip,
    Whole,
    Paragraphs(BTreeSet<usize>),
}

fn positive(word: &str) -> Option<usize> {
    if !word.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    word.parse().ok().filter(|n| *n > 0)
}

/// The index contains positions, not previews. Quoting message prefixes
/// in the instruction itself can change their meaning or alias two inputs.
#[derive(Default, Clone)]
pub(in crate::compact) struct Sources {
    key: String,
    index: String,
    quotes: Vec<Source>,
}

impl Sources {
    pub(in crate::compact) fn collect(
        input: &[ResponseItem],
        metadata: &[Option<CodexHarnessMetadata>],
        first: u64,
        previous: &Self,
    ) -> Self {
        if input.len() != metadata.len() {
            return Self::default();
        }
        let sampled = metadata
            .iter()
            .flatten()
            .filter_map(|meta| meta.sampled_through_sequence)
            .max()
            .unwrap_or_default();
        let mut candidates = Vec::new();
        for (item, meta) in input.iter().zip(metadata).rev() {
            if !is_user_input(item, meta.as_ref()) {
                continue;
            }
            let Some(meta) = meta else { break };
            // A parent's input orders belong to a different counter
            if meta.inherited_user_message {
                break;
            }
            let Some(order) = meta.user_input_order else {
                break;
            };
            candidates.push((order, candidates.len(), item, meta));
        }
        // A steer can enter history out of acceptance order. Number the
        // messages chronologically but identify each by its display position.
        candidates.sort_unstable_by_key(|entry| entry.0);
        let mut remaining = COMPACT_USER_MESSAGE_MAX_TOKENS as i64;
        let mut quotes = Vec::new();
        let mut positions = Vec::new();
        let mut later = None;
        for (order, position, item, meta) in candidates.into_iter().rev() {
            if later == Some(order) {
                return Self::default();
            }
            if order < first
                || (!is_quotation(meta) && meta.history_sequence.is_none_or(|seq| seq > sampled))
                || estimate_item_token_count(item) > remaining
            {
                break;
            }
            let Some(source) = Source::new(item, meta) else {
                break;
            };
            remaining -= estimate_item_token_count(&source.quote.item);
            if remaining < 0 {
                break;
            }
            later = Some(order);
            positions.push((position, is_quotation(meta), quotes.len()));
            quotes.push(source);
        }
        // Don't number across a gap, e.g. a correction we can't quote
        if quotes.is_empty() || positions.iter().any(|entry| entry.0 >= quotes.len()) {
            return Self::default();
        }
        quotes.reverse();
        positions.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.0));
        let mut index = String::new();
        for (quoted, label) in [
            (true, "earlier quotations"),
            (false, "ordinary user messages"),
        ] {
            let count = positions.iter().filter(|entry| entry.1 == quoted).count();
            if count == 0 {
                continue;
            }
            let _ = write!(index, "Most recent {label} ({count}), in display order:");
            for &(_, prior, offset) in &positions {
                if prior == quoted {
                    let _ = write!(index, " {}", quotes.len() - offset);
                }
            }
            index.push('\n');
        }
        // Transport retries of the same request must have the same input
        let key = if previous.index == index && previous.quotes == quotes {
            previous.key.clone()
        } else {
            format!("@sources-{:08x}", Uuid::new_v4().as_fields().0)
        };
        Self { key, index, quotes }
    }

    pub(in crate::compact) fn is_empty(&self) -> bool {
        self.quotes.is_empty()
    }

    pub(in crate::compact) fn append_instruction(&self, prompt: &mut String) {
        if !self.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(codex_prompts::SUMMARY_SOURCES_PROMPT);
            let _ = writeln!(prompt, "Source key: {}", self.key);
            prompt.push_str(&self.index);
        }
    }

    /// A misplaced control isn't a usable summary. Strip it wherever it
    /// appears outside literal blocks, but honor only a single final control.
    fn strip_controls<'a>(&self, text: &'a str, mut keep: impl FnMut(&str)) -> Option<&'a str> {
        let mut fence = None;
        let mut saw_control = false;
        let mut footer = None;
        for line in text.split_inclusive('\n') {
            let body = line.trim_end();
            if !body.is_empty() {
                footer = None;
            }
            is_section_boundary(body, &mut fence);
            let visible = body.trim_start_matches(' ');
            if fence.is_none()
                && body.len() - visible.len() <= 3
                && let Some(tail) = visible.strip_prefix(&self.key)
                && (tail.is_empty() || tail.starts_with([' ', '\t']))
            {
                if !saw_control {
                    footer = Some(tail);
                }
                saw_control = true;
            } else {
                keep(line);
            }
        }
        footer
    }

    pub(in crate::compact) fn select(&self, text: &mut String, answer: &ResponseItem) -> Selection {
        if self.is_empty() || !text.contains(&self.key) {
            return Selection::default();
        }
        let mut notes = String::with_capacity(text.len());
        let footer = self.strip_controls(text, |line| notes.push_str(line));
        // Stripping citations can join digits or expose a different last
        // line. Never use a selector manufactured by that transformation.
        let selection = footer.and_then(|tail| {
            let raw = raw_assistant_output_text_from_item(answer)?;
            let original = self.strip_controls(&raw, |_| {})?;
            (original == tail).then(|| self.resolve(tail))?
        });
        *text = notes;
        selection.unwrap_or_default()
    }

    fn resolve(&self, tail: &str) -> Option<Selection> {
        let mut chosen = vec![Choice::Skip; self.quotes.len()];
        for word in tail.split_ascii_whitespace() {
            let (message, paragraph) = match word.split_once(':') {
                Some((message, part)) => (message, Some(positive(part)?)),
                None => (word, None),
            };
            let slot = chosen.get_mut(positive(message)? - 1)?;
            match (slot, paragraph) {
                (slot @ Choice::Skip, None) => *slot = Choice::Whole,
                (slot @ Choice::Skip, Some(n)) => *slot = Choice::Paragraphs(BTreeSet::from([n])),
                (Choice::Paragraphs(numbers), Some(n)) => {
                    if !numbers.insert(n) {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        let mut result = Vec::new();
        let mut missing_later = false;
        for (source, choice) in self.quotes.iter().zip(chosen).rev() {
            if !matches!(choice, Choice::Skip) {
                result.push(source.selected(&choice, missing_later)?);
            }
            missing_later |= !matches!(choice, Choice::Whole);
        }
        result.reverse();
        Some(Selection(result))
    }
}
