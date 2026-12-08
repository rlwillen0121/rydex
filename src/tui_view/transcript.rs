//! Small, dependency-free transcript formatting for the terminal view.

use std::collections::HashMap;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{Entry, GOLD, MINT, MUTED, TEXT, foreground, sanitize_terminal, strong};

/// Format transcript entries as owned lines suitable for rendering and scrolling.
pub(super) fn lines(entries: &[Entry<'_>], plain: bool) -> Vec<Line<'static>> {
    let mut output = Vec::new();

    for entry in entries {
        let speaker = if matches!(entry.label, "you" | "user" | "human") {
            Some(("You", MINT))
        } else if matches!(entry.label, "assistant" | "agent") {
            Some(("Assistant", TEXT))
        } else {
            None
        };

        let safe = sanitize_terminal(entry.text);
        if let Some((name, tone)) = speaker {
            output.push(Line::styled(name, strong(tone, plain)));
            let mut fence = None;
            for text in safe.split('\n') {
                if let Some(active) = fence {
                    if closes_fence(text, active) {
                        output.push(Line::styled(text.to_owned(), foreground(MUTED, plain)));
                        fence = None;
                    } else {
                        // Keep code indentation intact, including while a streamed fence is
                        // still incomplete at the current end of the entry.
                        output.push(Line::styled(text.to_owned(), foreground(MINT, plain)));
                    }
                } else if let Some(open) = opens_fence(text) {
                    output.push(Line::styled(text.to_owned(), foreground(MUTED, plain)));
                    fence = Some(open);
                } else {
                    output.push(markdown_line(text, plain));
                }
            }
        } else {
            let label = concise_label(&sanitize_terminal(entry.label));
            let label_tone = if matches!(
                entry.label.to_ascii_lowercase().as_str(),
                "error" | "request" | "permission" | "approval"
            ) {
                GOLD
            } else {
                MUTED
            };
            for (index, text) in safe.split('\n').enumerate() {
                output.push(Line::from(vec![
                    Span::styled(
                        if index == 0 {
                            format!("{label}  ")
                        } else {
                            "  ".to_owned()
                        },
                        strong(label_tone, plain),
                    ),
                    Span::styled(text.to_owned(), foreground(TEXT, plain)),
                ]));
            }
        }
        output.push(Line::default());
    }

    output.pop();
    output
}

#[derive(Clone, Copy)]
struct Fence {
    marker: u8,
    length: usize,
}

fn opens_fence(line: &str) -> Option<Fence> {
    let bytes = line.as_bytes();
    let indent = bytes.iter().take_while(|byte| **byte == b' ').count();
    if indent > 3 {
        return None;
    }
    let marker = *bytes.get(indent)?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let length = bytes[indent..]
        .iter()
        .take_while(|byte| **byte == marker)
        .count();
    (length >= 3).then_some(Fence { marker, length })
}

fn closes_fence(line: &str, active: Fence) -> bool {
    let bytes = line.as_bytes();
    let indent = bytes.iter().take_while(|byte| **byte == b' ').count();
    if indent > 3 || bytes.get(indent) != Some(&active.marker) {
        return false;
    }
    let length = bytes[indent..]
        .iter()
        .take_while(|byte| **byte == active.marker)
        .count();
    length >= active.length && bytes[indent + length..].iter().all(u8::is_ascii_whitespace)
}

fn concise_label(label: &str) -> String {
    let label = label.replace('\n', " ");
    if let Some((kind, name)) = label.split_once(':')
        && kind.eq_ignore_ascii_case("tool")
        && !name.is_empty()
    {
        return name.to_owned();
    }
    label
}

fn markdown_line(text: &str, plain: bool) -> Line<'static> {
    let mut spans = Vec::new();

    if let Some((indent_end, marker_end)) = heading_prefix(text) {
        if indent_end > 0 {
            spans.push(Span::styled(
                text[..indent_end].to_owned(),
                foreground(MUTED, plain),
            ));
        }
        spans.extend(inline_spans(
            &text[marker_end..],
            strong(MINT, plain),
            plain,
        ));
    } else if let Some((indent_end, marker_end)) = list_prefix(text) {
        if indent_end > 0 {
            spans.push(Span::styled(
                text[..indent_end].to_owned(),
                foreground(MUTED, plain),
            ));
        }
        spans.push(Span::styled(
            text[indent_end..marker_end].to_owned(),
            strong(MINT, plain),
        ));
        spans.extend(inline_spans(
            &text[marker_end..],
            foreground(TEXT, plain),
            plain,
        ));
    } else if let Some((indent_end, marker_end)) = quote_prefix(text) {
        if indent_end > 0 {
            spans.push(Span::styled(
                text[..indent_end].to_owned(),
                foreground(MUTED, plain),
            ));
        }
        spans.push(Span::styled(
            text[indent_end..marker_end].to_owned(),
            strong(MUTED, plain),
        ));
        spans.extend(inline_spans(
            &text[marker_end..],
            foreground(TEXT, plain),
            plain,
        ));
    } else {
        spans.extend(inline_spans(text, foreground(TEXT, plain), plain));
    }

    Line::from(spans)
}

fn heading_prefix(text: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let indent_end = bytes.iter().take_while(|byte| **byte == b' ').count();
    if indent_end > 3 {
        return None;
    }
    let hashes = bytes[indent_end..]
        .iter()
        .take_while(|byte| **byte == b'#')
        .count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after_hashes = indent_end + hashes;
    matches!(bytes.get(after_hashes), Some(b' ' | b'\t')).then_some((indent_end, after_hashes + 1))
}

fn list_prefix(text: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let indent_end = bytes.iter().take_while(|byte| **byte == b' ').count();
    let mut marker_end = indent_end;
    match bytes.get(marker_end).copied()? {
        b'-' | b'+' | b'*' => {
            marker_end += 1;
            if !matches!(bytes.get(marker_end), Some(b' ' | b'\t')) {
                return None;
            }
        }
        b'0'..=b'9' => {
            while matches!(bytes.get(marker_end), Some(b'0'..=b'9')) {
                marker_end += 1;
            }
            if !matches!(bytes.get(marker_end), Some(b'.' | b')')) {
                return None;
            }
            marker_end += 1;
            if !matches!(bytes.get(marker_end), Some(b' ' | b'\t')) {
                return None;
            }
        }
        _ => return None,
    }
    marker_end += 1;
    Some((indent_end, marker_end))
}

fn quote_prefix(text: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let indent_end = bytes.iter().take_while(|byte| **byte == b' ').count();
    if indent_end > 3 || bytes.get(indent_end) != Some(&b'>') {
        return None;
    }
    let mut marker_end = indent_end + 1;
    if matches!(bytes.get(marker_end), Some(b' ' | b'\t')) {
        marker_end += 1;
    }
    Some((indent_end, marker_end))
}

#[derive(Clone, Copy)]
enum InlineKind {
    Code(usize),
    Emphasis(usize),
}

#[derive(Clone, Copy)]
struct InlineMarker {
    start: usize,
    end: usize,
    kind: InlineKind,
    partner: Option<usize>,
}

fn inline_spans(text: &str, base: Style, plain: bool) -> Vec<Span<'static>> {
    let mut markers = inline_markers(text);
    pair_code(&mut markers);
    pair_emphasis(text, &mut markers);

    let mut spans = Vec::new();
    let (mut bold, mut italic) = (0usize, 0usize);
    let mut raw_start = 0;
    let mut marker_index = 0;

    while marker_index < markers.len() {
        let marker = markers[marker_index];
        if let InlineKind::Code(_) = marker.kind
            && let Some(close) = marker.partner.filter(|close| *close > marker_index)
        {
            push_styled(
                &mut spans,
                &text[raw_start..marker.start],
                inline_style(base, bold, italic),
            );
            let end = markers[close].start;
            let code_style = foreground(MINT, plain).add_modifier(base.add_modifier);
            push_styled(&mut spans, &text[marker.end..end], code_style);
            raw_start = markers[close].end;
            marker_index = close + 1;
            continue;
        }

        if let InlineKind::Emphasis(length) = marker.kind
            && let Some(partner) = marker.partner
        {
            push_styled(
                &mut spans,
                &text[raw_start..marker.start],
                inline_style(base, bold, italic),
            );
            let opening = partner > marker_index;
            let modifier = if length == 2 { &mut bold } else { &mut italic };
            if opening {
                *modifier += 1;
            } else {
                *modifier = modifier.saturating_sub(1);
            }
            raw_start = marker.end;
        }
        marker_index += 1;
    }

    push_styled(
        &mut spans,
        &text[raw_start..],
        inline_style(base, bold, italic),
    );
    spans
}

fn inline_style(base: Style, bold: usize, italic: usize) -> Style {
    match (bold > 0, italic > 0) {
        (true, true) => base.add_modifier(Modifier::BOLD | Modifier::ITALIC),
        (true, false) => base.add_modifier(Modifier::BOLD),
        (false, true) => base.add_modifier(Modifier::ITALIC),
        (false, false) => base,
    }
}

fn push_styled(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if !text.is_empty() {
        spans.push(Span::styled(text.to_owned(), style));
    }
}

fn inline_markers(text: &str) -> Vec<InlineMarker> {
    let bytes = text.as_bytes();
    let mut markers = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'`' && bytes[index] != b'*' {
            index += 1;
            continue;
        }
        let start = index;
        let byte = bytes[index];
        while index < bytes.len() && bytes[index] == byte {
            index += 1;
        }
        let length = index - start;
        let kind = if byte == b'`' {
            InlineKind::Code(length)
        } else if length <= 2 {
            InlineKind::Emphasis(length)
        } else {
            continue;
        };
        markers.push(InlineMarker {
            start,
            end: index,
            kind,
            partner: None,
        });
    }
    markers
}

fn pair_code(markers: &mut [InlineMarker]) {
    let mut pending: HashMap<usize, usize> = HashMap::new();
    for index in 0..markers.len() {
        let InlineKind::Code(length) = markers[index].kind else {
            continue;
        };
        if let Some(open) = pending.remove(&length) {
            markers[open].partner = Some(index);
            markers[index].partner = Some(open);
        } else {
            pending.insert(length, index);
        }
    }

    // Runs inside an already selected code span are literal, even if another run
    // would otherwise form a crossing pair with a different delimiter length.
    let mut index = 0;
    while index < markers.len() {
        if let InlineKind::Code(_) = markers[index].kind
            && let Some(close) = markers[index].partner.filter(|close| *close > index)
        {
            index = close + 1;
        } else {
            markers[index].partner = None;
            index += 1;
        }
    }
}

fn pair_emphasis(text: &str, markers: &mut [InlineMarker]) {
    let mut pending: HashMap<usize, usize> = HashMap::new();
    let mut index = 0;
    while index < markers.len() {
        if let InlineKind::Code(_) = markers[index].kind
            && let Some(close) = markers[index].partner.filter(|close| *close > index)
        {
            index = close + 1;
            continue;
        }
        let InlineKind::Emphasis(length) = markers[index].kind else {
            index += 1;
            continue;
        };
        let before = text[..markers[index].start].chars().next_back();
        let after = text[markers[index].end..].chars().next();
        let can_open = after.is_some_and(|ch| !ch.is_whitespace());
        let can_close = before.is_some_and(|ch| !ch.is_whitespace());
        if can_close && let Some(open) = pending.remove(&length) {
            markers[open].partner = Some(index);
            markers[index].partner = Some(open);
        } else if can_open {
            pending.insert(length, index);
        }
        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn headings_lists_and_inline_markup_keep_their_words() {
        let entries = [Entry {
            label: "assistant",
            text: "# Summary\n- Use **bold**, *emphasis*, and `code`.\nUnsupported ~~markup~~ stays literal.",
        }];
        let lines = lines(&entries, false);
        assert_eq!(content(&lines[1]), "Summary");
        assert_eq!(content(&lines[2]), "- Use bold, emphasis, and code.");
        assert_eq!(content(&lines[3]), "Unsupported ~~markup~~ stays literal.");
        assert!(
            lines[1].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            lines[2]
                .spans
                .iter()
                .any(|span| span.content == "code" && span.style.fg == Some(MINT))
        );
    }

    #[test]
    fn incomplete_fence_keeps_code_indentation() {
        let entries = [Entry {
            label: "assistant",
            text: "```rust\n    println!(\"still streaming\");",
        }];
        let lines = lines(&entries, false);
        assert_eq!(content(&lines[2]), "    println!(\"still streaming\");");
        assert_eq!(lines[2].style.fg, Some(MINT));
    }

    #[test]
    fn tool_rows_are_compact_sanitized_and_plain_mode_has_no_color() {
        let entries = [Entry {
            label: "tool:read",
            text: "ok\tready\u{1b}[2J",
        }];
        let lines = lines(&entries, true);
        assert_eq!(content(&lines[0]), "read  ok    ready[2J");
        assert!(lines[0].spans.iter().all(|span| span.style.fg.is_none()));
    }
}
