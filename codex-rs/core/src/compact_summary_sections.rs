//! Omit empty task sections without constraining the rest of the handoff

use std::collections::HashMap;
use std::ops::Range;

pub(super) const HEADINGS: [&str; 4] = [
    "## STANDING DIRECTIVES",
    "## CURRENT STATE",
    "## REMAINING WORK",
    "## REFERENCES",
];

pub(super) fn append_task_body(summary: &mut String, text: &str) {
    let body = summary.len();
    let mut section = 0;
    let mut content = None;
    let mut fence = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let heading = line.trim_end();
        if is_section_boundary(heading, &mut fence) {
            append_section(summary, text, section, content, start);
            section = start;
            content = HEADINGS
                .contains(&heading.trim_start_matches(' '))
                .then_some(offset);
        }
    }
    append_section(summary, text, section, content, text.len());
    let result = &summary[body..];
    if result.trim() == "NONE" && result.lines().any(is_none_marker) {
        summary.truncate(body);
    }
}

fn append_section(summary: &mut String, text: &str, start: usize, body: Option<usize>, end: usize) {
    if let Some(body) = body {
        let mut lines = text[body..end]
            .lines()
            .filter(|line| !line.trim().is_empty());
        match lines.next() {
            None => return,
            Some(line) if is_none_marker(line) && lines.next().is_none() => return,
            _ => {}
        }
    }
    summary.push_str(&text[start..end]);
}

fn is_none_marker(line: &str) -> bool {
    let visible = line.trim_start_matches(' ');
    line.len() - visible.len() <= 3 && visible.trim_end() == "NONE"
}

pub(in crate::compact) fn is_section_boundary(line: &str, fence: &mut Option<(u8, usize)>) -> bool {
    let visible = line.trim_start_matches(' ');
    if line.len() - visible.len() > 3 {
        return false;
    }
    let bytes = visible.as_bytes();
    if let Some(marker @ (b'`' | b'~')) = bytes.first().copied() {
        let width = bytes.iter().take_while(|&&byte| byte == marker).count();
        if let Some((open, minimum)) = *fence {
            if marker == open && width >= minimum && width == bytes.len() {
                *fence = None;
            }
        } else if width >= 3 && (marker != b'`' || !bytes[width..].contains(&marker)) {
            *fence = Some((marker, width));
        }
        return false;
    }
    fence.is_none() && (visible.starts_with("## ") || visible.starts_with("# "))
}

// Match code spans within each block before decoding either kind of reference.
// An unmatched run is ordinary text, and backticks of different lengths can't close it.
pub(super) fn inline_code_spans(text: &str) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    if !text.contains('`') {
        return spans;
    }

    let mut block = 0;
    let mut start = 0;
    let mut fence = None;
    for line in text.split_inclusive('\n') {
        let end = start + line.len();
        let in_fence = fence.is_some();
        let heading = is_section_boundary(line.trim_end(), &mut fence);
        let separate = in_fence
            || fence.is_some()
            || line.trim().is_empty()
            || line.trim_start().starts_with('>');
        if separate || heading {
            append_inline_code_spans(text, block..start, &mut spans);
            if heading {
                append_inline_code_spans(text, start..end, &mut spans);
            }
            block = end;
        }
        start = end;
    }
    append_inline_code_spans(text, block..text.len(), &mut spans);
    spans
}

fn append_inline_code_spans(text: &str, block: Range<usize>, spans: &mut Vec<Range<usize>>) {
    let last: HashMap<_, _> = backtick_runs(&text[block.clone()])
        .map(|(offset, width)| (width, offset))
        .collect();
    let mut opening = None;
    for (offset, width) in backtick_runs(&text[block.clone()]) {
        if let Some((start, open_width)) = opening {
            if width == open_width {
                spans.push(block.start + start..block.start + offset + width);
                opening = None;
            }
        } else if last[&width] > offset {
            opening = Some((offset, width));
        }
    }
}

fn backtick_runs(block: &str) -> impl Iterator<Item = (usize, usize)> {
    let mut offset = 0;
    std::iter::from_fn(move || {
        let start = offset + block[offset..].find('`')?;
        let width = block.as_bytes()[start..]
            .iter()
            .take_while(|&&byte| byte == b'`')
            .count();
        offset = start + width;
        Some((start, width))
    })
}

pub(super) fn inline_code_in_line<'a>(
    spans: &mut &'a [Range<usize>],
    line: Range<usize>,
) -> &'a [Range<usize>] {
    let elapsed = spans
        .iter()
        .take_while(|span| span.end <= line.start)
        .count();
    *spans = &spans[elapsed..];
    let intersecting = spans
        .iter()
        .take_while(|span| span.start < line.end)
        .count();
    &spans[..intersecting]
}
