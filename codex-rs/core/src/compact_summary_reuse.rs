//! Expand optional, request-local shorthand in an otherwise ordinary Markdown checkpoint.
//! A bad reference affects only that reference, never the rest of the answer.

use super::ids;
use super::sections::HEADINGS;
use super::sections::inline_code_in_line;
use super::sections::inline_code_spans;
use super::sections::is_section_boundary;
use std::collections::HashSet;
use std::fmt::Write;
use uuid::Uuid;

const MIN_CHECKPOINT_BYTES: usize = 4096;
const MIN_LINE_BYTES: usize = 160;
const PREVIEW_EDGE_CHARS: usize = 40;
const MAX_DIRECTIVES: usize = 64;
const MAX_OTHERS: usize = 128;

#[derive(Clone, Default)]
pub(super) struct Reuse {
    key: String,
    entries: Vec<Entry>,
    unresolved_reference: bool,
    pub(super) ids: ids::Ids,
}

#[derive(Clone)]
struct Entry {
    section: &'static str,
    text: String,
    preview: String,
}

#[derive(Debug, Default, serde::Serialize)]
pub(crate) struct Counts {
    offered: usize,
    copied: usize,
    edited: usize,
    unresolved: usize,
    identifiers: ids::Counts,
}

impl Reuse {
    pub(super) fn index(previous: &str) -> Self {
        if previous.len() < MIN_CHECKPOINT_BYTES {
            return Self::default();
        }

        // A later collision matters even if that line is beyond the catalog limit.
        // Count previews before applying the separate directive and evidence budgets.
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        let mut ambiguous = HashSet::new();
        let mut section = None;
        let mut fence = None;
        let mut unresolved_reference = false;
        let spans = inline_code_spans(previous);
        let mut remaining_spans = spans.as_slice();
        let mut offset = 0;
        for raw_line in previous.split_inclusive('\n') {
            let start = offset;
            offset += raw_line.len();
            let code = inline_code_in_line(&mut remaining_spans, start..offset);
            let continues_code = code.first().is_some_and(|span| span.start < start)
                || code.last().is_some_and(|span| span.end > offset);
            let line = raw_line
                .strip_suffix('\n')
                .map_or(raw_line, |line| line.strip_suffix('\r').unwrap_or(line));
            let in_code = fence.is_some();
            if is_section_boundary(line.trim_end(), &mut fence) {
                section = heading(line);
            } else if !in_code && !continues_code && line.starts_with("> Prior ## ") {
                unresolved_reference = true;
            } else if let Some(section) = section
                && !in_code
                && !continues_code
                && fence.is_none()
                && !indented(line)
                && !line.trim_start().starts_with('>')
                && line.len() >= MIN_LINE_BYTES
            {
                let preview = preview_edges(line);
                if seen.insert((section, preview)) {
                    candidates.push((section, line, preview));
                } else {
                    ambiguous.insert((section, preview));
                }
            }
        }

        let mut remaining = [MAX_OTHERS, MAX_DIRECTIVES];
        let mut entries = Vec::new();
        for (section, line, preview) in candidates {
            let slots = &mut remaining[usize::from(section == HEADINGS[0])];
            if *slots != 0 && !ambiguous.contains(&(section, preview)) {
                *slots -= 1;
                entries.push(Entry {
                    section,
                    text: line.to_owned(),
                    preview: match preview {
                        (full, "") => full.to_owned(),
                        (start, end) => format!("{start} … {end}"),
                    },
                });
            }
        }
        Self {
            key: format!("@{:08x}", Uuid::new_v4().as_fields().0),
            entries,
            unresolved_reference,
            ids: ids::Ids::default(),
        }
    }

    pub(super) fn is_enabled(&self) -> bool {
        !self.entries.is_empty() || !self.ids.is_empty()
    }

    pub(super) fn append_instruction(&self, prompt: &mut String) {
        if !self.entries.is_empty() {
            self.append_lines(prompt);
        }
        self.ids.append_instruction(prompt);
    }

    fn append_lines(&self, prompt: &mut String) {
        prompt.push_str("\n\n");
        prompt.push_str(codex_prompts::SUMMARY_REUSE_PROMPT);
        let _ = writeln!(prompt, "Copy key: {}", self.key);
        let mut section = "";
        for (i, entry) in self.entries.iter().enumerate() {
            if section != entry.section {
                section = entry.section;
                let _ = writeln!(prompt, "{section}");
            }
            let _ = writeln!(prompt, "{} {:?}", i + 1, entry.preview);
        }
        prompt.push_str(
            "\nEnd of previews. Check each selected number against what changed. \
             A copied line is live in full, including every old action and caveat. \
             A correction elsewhere does not cancel it. Update or omit every stale mention. \
             Write the new state from the latest evidence, including changed limits and \
             their sources, results for both sides, and exactly which jobs to leave alone.",
        );
        if self.unresolved_reference {
            prompt.push_str(
                "\n\nThe previous checkpoint contains an unresolved edit or copy. Read the \
                 quoted prior line in full. It has NO copy number. The proposal is not \
                 a user correction. Write out the rules, conditions and evidence that \
                 still apply, including unrelated clauses. Flag uncertain changes.",
            );
        }
    }

    pub(super) fn expand(&self, answer: String) -> (String, Counts) {
        let mut counts = Counts {
            offered: self.entries.len(),
            identifiers: self.ids.counts(),
            ..Counts::default()
        };
        let expand_ids = !self.ids.is_empty() && answer.contains(self.ids.marker());
        let copy_lines = !self.entries.is_empty() && answer.contains(&self.key);
        if !expand_ids && !copy_lines {
            return (answer, counts);
        }

        let mut text = String::with_capacity(answer.len());
        let mut section = None;
        let mut fence = None;
        let mut used = HashSet::new();
        let mut quoted = HashSet::new();
        let mut has_text = false;
        let spans = inline_code_spans(&answer);
        let mut remaining_spans = spans.as_slice();
        let mut offset = 0;
        for line in answer.split_inclusive('\n') {
            let start = offset;
            offset += line.len();
            let code = inline_code_in_line(&mut remaining_spans, start..offset);
            let continues_code = code.first().is_some_and(|span| span.start < start);
            let in_code = fence.is_some();
            if is_section_boundary(line.trim_end(), &mut fence) {
                section = heading(line);
            }
            let Some(args) = line
                .trim()
                .strip_prefix(&self.key)
                .and_then(|s| s.strip_prefix(char::is_whitespace))
                .filter(|_| {
                    copy_lines && !in_code && !continues_code && fence.is_none() && !indented(line)
                })
            else {
                has_text |= has_content(line);
                if expand_ids
                    && !in_code
                    && fence.is_none()
                    && !indented(line)
                    && !line.trim_start().starts_with(['>', '@'])
                {
                    self.ids
                        .append(&mut text, line, start, code, &mut counts.identifiers);
                } else {
                    text.push_str(line);
                }
                continue;
            };
            let args = args.trim_start();
            let references = match parse_references(args) {
                Some(references) => references,
                None => {
                    // A malformed proposal may itself contain numbers. Preserve the
                    // proposal, but don't turn any of its words into live references.
                    let first = args.split_ascii_whitespace().next().unwrap_or_default();
                    if !is_id(first) {
                        counts.unresolved += 1;
                        has_text = true;
                        text.push_str(line);
                        continue;
                    }
                    vec![Reference {
                        token: first,
                        edit: args[first.len()..].trim_start(),
                        pairs: Vec::new(),
                    }]
                }
            };
            for (i, Reference { token, edit, pairs }) in references.into_iter().enumerate() {
                if i != 0 {
                    text.push('\n');
                }
                let entry = token
                    .parse::<usize>()
                    .ok()
                    .and_then(|id| id.checked_sub(1))
                    .and_then(|id| self.entries.get(id).map(|entry| (id, entry)));
                if let Some((id, entry)) = entry
                    && section == Some(entry.section)
                    && !used.contains(&id)
                {
                    if edit.is_empty() {
                        has_text |= has_content(&entry.text);
                        text.push_str(&entry.text);
                        counts.copied += 1;
                        used.insert(id);
                        continue;
                    }
                    if let Some(edited) = edit_line(&entry.text, pairs) {
                        has_text |= has_content(&edited);
                        text.push_str(&edited);
                        counts.edited += 1;
                        used.insert(id);
                        continue;
                    }
                }
                // Quote the source at most once, without blocking a later valid reference.
                // A failed edit must not silently reinstate the old rule.
                text.push_str(if entry.is_some() {
                    "> Unresolved checkpoint reference: "
                } else {
                    "> Unknown checkpoint line: "
                });
                text.push_str(token);
                if !edit.is_empty() {
                    has_text = true;
                    text.push(' ');
                    text.push_str(edit);
                }
                if let Some((id, entry)) = entry
                    && !used.contains(&id)
                    && quoted.insert(id)
                {
                    let _ = write!(text, "\n> Prior {}: {}", entry.section, entry.text);
                }
                text.push('\n');
                counts.unresolved += 1;
            }
            if line.ends_with('\n') {
                text.push('\n');
            }
        }
        // Diagnostics alone cannot replace the conversation. Keep any prose,
        // proposed edit or recoverable source, even if other references failed.
        if !has_text && quoted.is_empty() {
            text.clear();
        }
        (text, counts)
    }
}

// A stable opening can hide a superseded status at the end of a long line.
// Show both ends, but don't duplicate characters on short multibyte lines.
fn preview_edges(line: &str) -> (&str, &str) {
    let mut chars = line.char_indices();
    match (
        chars.nth(PREVIEW_EDGE_CHARS),
        chars.nth_back(PREVIEW_EDGE_CHARS - 1),
    ) {
        (Some((start, _)), Some((end, _))) => (&line[..start], &line[end..]),
        _ => (line, ""),
    }
}

struct Reference<'a> {
    token: &'a str,
    edit: &'a str,
    pairs: Vec<(String, String)>,
}

fn is_id(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_digit())
}

// A model can put an edit between two copies on the same line. Parse the
// entire list before expanding any of it, including JSON strings with spaces,
// brackets, or numbers that look like more references.
fn parse_references(mut input: &str) -> Option<Vec<Reference<'_>>> {
    let mut result = Vec::new();
    while !input.is_empty() {
        let token = input.split_ascii_whitespace().next()?;
        if !is_id(token) {
            return None;
        }
        input = input[token.len()..].trim_start();
        let mut reference = Reference {
            token,
            edit: "",
            pairs: Vec::new(),
        };
        if input.starts_with('[') {
            let mut stream =
                serde_json::Deserializer::from_str(input).into_iter::<Vec<(String, String)>>();
            reference.pairs = stream.next()?.ok()?;
            if reference.pairs.is_empty() || reference.pairs.len() > 16 {
                return None;
            }
            (reference.edit, input) = input.split_at(stream.byte_offset());
            if !input.is_empty() && !input.starts_with(char::is_whitespace) {
                return None;
            }
            input = input.trim_start();
        }
        result.push(reference);
    }
    Some(result)
}

fn has_content(line: &str) -> bool {
    match line.trim() {
        "" => false,
        text => indented(line) || (text != "NONE" && heading(text).is_none()),
    }
}

fn heading(line: &str) -> Option<&'static str> {
    HEADINGS.into_iter().find(|&heading| line.trim() == heading)
}

fn indented(line: &str) -> bool {
    line.starts_with("    ") || line.trim_start_matches(' ').starts_with('\t')
}

// Match every edit against the immutable original, including overlapping occurrences.
// Adjacent edits are fine; replacements are literal and never scanned for references.
fn edit_line(original: &str, edits: Vec<(String, String)>) -> Option<String> {
    if edits.is_empty() {
        return None;
    }
    let mut spans = Vec::with_capacity(edits.len());
    for (old, replacement) in edits {
        if old.is_empty() || replacement.contains(['\r', '\n']) {
            return None;
        }
        let start = original.find(&old)?;
        let next = start + original[start..].chars().next()?.len_utf8();
        if original[next..].contains(&old) {
            return None;
        }
        spans.push((start, start + old.len(), replacement));
    }
    spans.sort_unstable_by_key(|(start, _, _)| *start);
    let mut result = String::new();
    let mut cursor = 0;
    for (start, end, replacement) in spans {
        result.push_str(original.get(cursor..start)?);
        result.push_str(&replacement);
        cursor = end;
    }
    result.push_str(&original[cursor..]);
    Some(result)
}
