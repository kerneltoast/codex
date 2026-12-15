//! Complete explicitly marked identifiers from the text sent for this summary.
//! The index has no access to other windows, local files or future history.

use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use std::collections::BTreeMap;
use std::ops::Range;
use uuid::Uuid;

const MIN_IDS: usize = 12;
const MAX_IDS: usize = 4096;

#[derive(Clone, Default)]
pub(super) struct Ids {
    // A protected message can reserve a key, but it can't supply its spelling
    values: BTreeMap<String, Option<String>>,
    alternate: bool,
}

#[derive(Debug, Default, serde::Serialize)]
pub(super) struct Counts {
    offered: usize,
    alternate_marker: bool,
    expanded: usize,
    unresolved: usize,
    bytes_saved: usize,
}

impl Ids {
    pub(super) fn collect(input: &[ResponseItem]) -> Self {
        let mut ids = Self::default();
        let mut alternate_taken = false;
        let mut inspect = |text: &str, eligible: bool| {
            // Use a different mark for section numbers and paired delimiters.
            // A bare lookalike might be a literal label or an unresolved ID
            // from an earlier request. Don't offer either shorthand alongside it.
            for (pos, _) in text.match_indices('§') {
                let tail = &text[pos + '§'.len_utf8()..];
                if tail.starts_with(|c: char| c.is_ascii_hexdigit()) {
                    ids.alternate = true;
                    let rest = tail.trim_start_matches(|c: char| c.is_ascii_hexdigit() || c == '-');
                    if tail.len() - rest.len() >= 12 && !rest.starts_with('§') {
                        return false;
                    }
                }
            }
            alternate_taken |= text.contains('¶');
            !(ids.alternate && alternate_taken) && ids.add(text, eligible)
        };
        for item in input {
            // Don't treat call IDs, internal metadata or hidden reasoning as evidence
            let ok = match item {
                ResponseItem::Message { role, content, .. } => {
                    let eligible = role == "user" || role == "assistant";
                    content.iter().all(|part| match part {
                        ContentItem::InputText { text } | ContentItem::OutputText { text, .. } => {
                            inspect(text, eligible)
                        }
                        _ => true,
                    })
                }
                ResponseItem::AgentMessage { content, .. } => {
                    content.iter().all(|part| match part {
                        AgentMessageInputContent::InputText { text } => inspect(text, false),
                        AgentMessageInputContent::EncryptedContent { .. } => true,
                    })
                }
                ResponseItem::FunctionCall { arguments, .. } => inspect(arguments, true),
                ResponseItem::CustomToolCall { input, .. } => inspect(input, true),
                ResponseItem::FunctionCallOutput { output, .. }
                | ResponseItem::CustomToolCallOutput { output, .. } => match &output.body {
                    FunctionCallOutputBody::Text(text) => inspect(text, true),
                    FunctionCallOutputBody::ContentItems(parts) => {
                        parts.iter().all(|part| match part {
                            FunctionCallOutputContentItem::InputText { text } => {
                                inspect(text, true)
                            }
                            _ => true,
                        })
                    }
                },
                _ => true,
            };
            // A partial dictionary could turn an ambiguous prefix into a false match
            if !ok {
                return Self::default();
            }
        }
        // Don't offer a partial vocabulary. A model can use the same shorthand
        // for a value that occurs only in a developer instruction or agent mail.
        if ids.len() < MIN_IDS || ids.values.values().any(Option::is_none) {
            Self::default()
        } else {
            ids
        }
    }

    pub(super) fn len(&self) -> usize {
        self.values.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub(super) fn counts(&self) -> Counts {
        Counts {
            offered: self.len(),
            alternate_marker: self.alternate,
            ..Counts::default()
        }
    }

    pub(super) fn marker(&self) -> char {
        if self.alternate { '¶' } else { '§' }
    }

    pub(super) fn append_instruction(&self, prompt: &mut String) {
        if self.is_empty() {
            return;
        }
        prompt.push_str("\n\n");
        let template = codex_prompts::SUMMARY_ID_PROMPT;
        if self.alternate {
            prompt.push_str(&template.replace('§', "¶"));
        } else {
            prompt.push_str(template);
        }
    }

    fn add(&mut self, text: &str, eligible: bool) -> bool {
        let mut offset = 0;
        for digits in text
            .as_bytes()
            .split(|b| !matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            let start = offset;
            offset += digits.len() + 1;
            let size = match digits.len() {
                40 | 64 => digits.len(),
                8 => 36,
                _ => continue,
            };
            let Some(id) = text.get(start..start + size) else {
                continue;
            };
            if size == 36
                && (Uuid::try_parse(id).is_err() || id.bytes().any(|b| b.is_ascii_uppercase()))
            {
                continue;
            }
            let before = &text[..start];
            let after = &text[start + size..];
            // A hash from a serialized tool result can follow an escaped line break
            if (before.ends_with(word) && !escaped_separator(before)) || after.starts_with(word) {
                continue;
            }
            let spelling = self.values.entry(id.replace('-', "")).or_default();
            if eligible && spelling.is_none() {
                *spelling = Some(id.to_owned());
            }
            if self.len() > MAX_IDS {
                return false;
            }
        }
        true
    }

    fn resolve(&self, prefix: &str) -> Option<&str> {
        if prefix.len() > 64 || prefix.ends_with('-') {
            return None;
        }
        let key = prefix.replace('-', "");
        if !(12..=64).contains(&key.len()) {
            return None;
        }
        let mut choices = self
            .values
            .range(key.clone()..)
            .take_while(|(id, _)| id.starts_with(&key));
        let (_, full) = choices.next()?;
        let full = full.as_ref()?;
        if choices.next().is_some() {
            return None;
        }
        (!prefix.contains('-') || full.starts_with(prefix)).then_some(full.as_str())
    }

    pub(super) fn append(
        &self,
        out: &mut String,
        line: &str,
        start: usize,
        code: &[Range<usize>],
        counts: &mut Counts,
    ) {
        if !line.contains(self.marker()) {
            out.push_str(line);
            return;
        }
        let mut cursor = 0;
        let mut quoted = None;
        let mut code = code.iter().peekable();
        for (pos, ch) in line.char_indices() {
            let offset = start + pos;
            while code.peek().is_some_and(|span| span.end <= offset) {
                code.next();
            }
            if code.peek().is_some_and(|span| span.contains(&offset)) {
                continue;
            }
            if let Some(close) = quoted {
                if ch == close {
                    quoted = None;
                }
                continue;
            }
            let before = &line[..pos];
            match ch {
                '“' => quoted = Some('”'),
                '‘' => quoted = Some('’'),
                '"' => quoted = Some(ch),
                '\'' if !before.ends_with(word) => quoted = Some(ch),
                _ => {}
            }
            if ch != self.marker()
                || before.ends_with(word)
                || before.ends_with(['\\', '/', '§', '¶'])
            {
                continue;
            }
            let tail = &line[pos + ch.len_utf8()..];
            let end = tail
                .find(|c: char| !word(c) && c != '-')
                .unwrap_or(tail.len());
            let (prefix, after) = tail.split_at(end);
            if end < 12 || after.starts_with(['/', '§', '¶']) {
                continue;
            }
            if let Some(value) = self.resolve(prefix) {
                out.push_str(&line[cursor..pos]);
                out.push_str(value);
                cursor = line.len() - after.len();
                counts.expanded += 1;
                counts.bytes_saved += value.len().saturating_sub(prefix.len() + ch.len_utf8());
            } else {
                counts.unresolved += 1;
            }
        }
        out.push_str(&line[cursor..]);
    }
}

fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn escaped_separator(before: &str) -> bool {
    before.ends_with(['n', 'r', 't'])
        && before[..before.len() - 1]
            .bytes()
            .rev()
            .take_while(|&c| c == b'\\')
            .count()
            % 2
            == 1
}
