//! Small, dependency-free transcript formatting for the terminal view.

use std::collections::HashMap;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::{Entry, MUTED, TEXT, WARNING, accent, foreground, sanitize_terminal, strong};

/// Format transcript entries as owned lines suitable for rendering and scrolling.
pub(super) fn lines(entries: &[Entry<'_>], plain: bool) -> Vec<Line<'static>> {
    let mut visible = entries
        .iter()
        .filter_map(|entry| {
            let speaker = speaker(entry.label);
            let safe_text = sanitize_terminal(entry.text);
            if speaker.is_some() && safe_text.trim().is_empty() {
                return None;
            }
            Some((entry, speaker, safe_text))
        })
        .peekable();

    let mut output = Vec::new();
    let mut previous_was_tool = false;

    while let Some((entry, speaker, safe_text)) = visible.next() {
        let is_tool = entry.label == "tool" || entry.label.starts_with("tool:");

        if !output.is_empty() && !(previous_was_tool && is_tool) {
            output.push(Line::default());
        }

        if let Some(name) = successful_tool_completion(entry.label, &safe_text)
            && is_exploration_tool(name)
        {
            let mut file_reads = usize::from(name == "read_file");
            let mut directory_listings = usize::from(name == "list_dir");
            while let Some((next_entry, _, next_text)) = visible.peek() {
                let Some(next_name) = successful_tool_completion(next_entry.label, next_text)
                else {
                    break;
                };
                if !is_exploration_tool(next_name) {
                    break;
                }
                match next_name {
                    "read_file" => file_reads += 1,
                    "list_dir" => directory_listings += 1,
                    _ => unreachable!("only exploration tools reach this branch"),
                }
                visible.next();
            }
            output.push(explored_line(file_reads, directory_listings, plain));
            previous_was_tool = true;
            continue;
        }

        if successful_tool_completion(entry.label, &safe_text) == Some("update_plan") {
            output.push(Line::from(vec![
                Span::styled("Plan  ", foreground(MUTED, plain)),
                Span::styled("updated", foreground(MUTED, plain)),
            ]));
            previous_was_tool = true;
            continue;
        }

        if let Some((name, tone)) = speaker {
            if name == "You" && is_short_plain_prompt(&safe_text) {
                output.push(Line::from(vec![
                    Span::styled(format!("{name}  "), strong(tone, plain)),
                    Span::styled(safe_text, foreground(TEXT, plain)),
                ]));
            } else {
                output.push(Line::styled(name, strong(tone, plain)));
                let mut fence = None;
                let mut content_end = output.len();
                for text in safe_text
                    .split('\n')
                    .skip_while(|line| line.trim().is_empty())
                {
                    if let Some(active) = fence {
                        if closes_fence(text, active) {
                            let end = if plain { text } else { "╰─" };
                            output.push(Line::styled(end.to_owned(), foreground(MUTED, plain)));
                            fence = None;
                        } else {
                            let indent = if plain { "" } else { "│  " };
                            output.push(Line::from(vec![
                                Span::styled(indent, foreground(MUTED, plain)),
                                Span::styled(text.to_owned(), foreground(TEXT, plain)),
                            ]));
                        }
                    } else if let Some(open) = opens_fence(text) {
                        let title = if plain {
                            text.to_owned()
                        } else {
                            let info = text.trim_start()[open.length..].trim();
                            format!("╭─ {}", if info.is_empty() { "Code" } else { info })
                        };
                        output.push(Line::styled(title, foreground(MUTED, plain)));
                        fence = Some(open);
                    } else {
                        output.push(markdown_line(text, plain, TEXT));
                    }
                    if fence.is_some() || !text.trim().is_empty() {
                        content_end = output.len();
                    }
                }
                output.truncate(content_end);
            }
        } else {
            let label = concise_label(&sanitize_terminal(entry.label));
            let is_error = entry.label.eq_ignore_ascii_case("error");
            let label_tone = if matches!(
                entry.label.to_ascii_lowercase().as_str(),
                "error" | "request" | "permission" | "approval"
            ) {
                WARNING
            } else {
                MUTED
            };
            if is_error {
                for (line_index, text) in safe_text.split('\n').enumerate() {
                    output.push(Line::from(vec![
                        Span::styled(
                            if line_index == 0 {
                                "!  ".to_owned()
                            } else {
                                "   ".to_owned()
                            },
                            strong(WARNING, plain),
                        ),
                        Span::styled(text.to_owned(), foreground(TEXT, plain)),
                    ]));
                }
            } else if let Some((name, "failed")) = tool_completion(entry.label, &safe_text) {
                output.push(Line::from(vec![
                    Span::styled("!  ", strong(WARNING, plain)),
                    Span::styled(
                        format!("{} failed", tool_label(name)),
                        foreground(TEXT, plain),
                    ),
                ]));
            } else if let Some((name, status)) = tool_completion(entry.label, &safe_text) {
                output.push(Line::from(vec![
                    Span::styled(tool_label(name), strong(label_tone, plain)),
                    Span::styled(format!("  {status}"), foreground(TEXT, plain)),
                ]));
            } else {
                for (line_index, text) in safe_text.split('\n').enumerate() {
                    output.push(Line::from(vec![
                        Span::styled(
                            if line_index == 0 {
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
        }

        previous_was_tool = is_tool;
    }

    output
}

fn speaker(label: &str) -> Option<(&'static str, Color)> {
    if matches!(label, "you" | "user" | "human") {
        Some(("You", accent()))
    } else if matches!(label, "assistant" | "agent") {
        Some((crate::brand::NAME, TEXT))
    } else {
        None
    }
}

fn tool_completion<'a>(label: &'a str, text: &'a str) -> Option<(&'a str, &'static str)> {
    if label == "tool" {
        for (suffix, status) in [(" completed", "completed"), (" failed", "failed")] {
            if let Some(name) = text.strip_suffix(suffix) {
                let name = name.trim();
                if !name.is_empty() && !name.contains('\n') {
                    return Some((name, status));
                }
            }
        }
    } else if let Some(name) = label.strip_prefix("tool:")
        && !name.is_empty()
    {
        return match text {
            "completed" => Some((name, "completed")),
            "failed" => Some((name, "failed")),
            _ => None,
        };
    }
    None
}

fn successful_tool_completion<'a>(label: &'a str, text: &'a str) -> Option<&'a str> {
    tool_completion(label, text)
        .filter(|(_, status)| *status == "completed")
        .map(|(name, _)| name)
}

fn tool_label(name: &str) -> String {
    match name {
        "run_check" => "Project check",
        "apply_patch" => "Patch",
        "read_file" => "File read",
        "write_file" => "File write",
        "edit_file" => "File edit",
        "list_dir" => "Directory listing",
        "update_plan" => "Plan update",
        _ => return name.replace('_', " "),
    }
    .into()
}

fn is_exploration_tool(name: &str) -> bool {
    matches!(name, "read_file" | "list_dir")
}

fn is_short_plain_prompt(text: &str) -> bool {
    text.chars().count() <= 72
        && !text.contains('\n')
        && !text.contains('`')
        && !text.contains('*')
        && heading_prefix(text).is_none()
        && list_prefix(text).is_none()
        && quote_prefix(text).is_none()
}

fn explored_line(file_reads: usize, directory_listings: usize, plain: bool) -> Line<'static> {
    let mut details = Vec::new();
    if file_reads > 0 {
        details.push(format!(
            "{file_reads} file {}",
            if file_reads == 1 { "read" } else { "reads" }
        ));
    }
    if directory_listings > 0 {
        details.push(format!(
            "{directory_listings} directory {}",
            if directory_listings == 1 {
                "listing"
            } else {
                "listings"
            }
        ));
    }
    Line::from(vec![
        Span::styled("Explored  ", foreground(MUTED, plain)),
        Span::styled(details.join(" · "), foreground(MUTED, plain)),
    ])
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

fn markdown_line(text: &str, plain: bool, content_tone: Color) -> Line<'static> {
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
            strong(content_tone, plain),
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
            strong(MUTED, plain),
        ));
        spans.extend(inline_spans(
            &text[marker_end..],
            foreground(content_tone, plain),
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
            foreground(content_tone, plain),
            plain,
        ));
    } else {
        spans.extend(inline_spans(text, foreground(content_tone, plain), plain));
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
            let code_style =
                foreground(TEXT, plain).add_modifier(base.add_modifier | Modifier::BOLD);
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
        assert!(lines[2].spans.iter().any(|span| span.content == "code"
            && span.style.fg == Some(TEXT)
            && span.style.add_modifier.contains(Modifier::BOLD)));
        assert!(
            lines[2]
                .spans
                .iter()
                .any(|span| span.content == "- " && span.style.fg == Some(MUTED))
        );
    }

    #[test]
    fn whitespace_turns_and_adjacent_tool_completions_stay_compact() {
        let entries = [
            Entry {
                label: "you",
                text: "Read the sample.",
            },
            Entry {
                label: "assistant",
                text: "\n \t",
            },
            Entry {
                label: "tool",
                text: "read_file completed",
            },
            Entry {
                label: "assistant",
                text: "\n\n",
            },
            Entry {
                label: "tool",
                text: "read_file completed",
            },
            Entry {
                label: "tool",
                text: "read_file failed",
            },
            Entry {
                label: "tool",
                text: "read_file failed",
            },
            Entry {
                label: "tool",
                text: "read_file completed",
            },
            Entry {
                label: "assistant",
                text: "\n  \nFirst paragraph.\n\nSecond paragraph.\n  \n",
            },
        ];
        let rendered_lines = lines(&entries, false);
        let rendered = rendered_lines.iter().map(content).collect::<Vec<_>>();
        assert_eq!(
            rendered,
            [
                "You  Read the sample.",
                "",
                "Explored  2 file reads",
                "!  File read failed",
                "!  File read failed",
                "Explored  1 file read",
                "",
                crate::brand::NAME,
                "First paragraph.",
                "",
                "Second paragraph.",
            ]
        );
    }

    #[test]
    fn exploration_is_summarized_but_actions_failures_and_errors_stay_separate() {
        let entries = [
            Entry {
                label: "tool",
                text: "read_file completed",
            },
            Entry {
                label: "tool",
                text: "list_dir completed",
            },
            Entry {
                label: "tool",
                text: "read_file completed",
            },
            Entry {
                label: "tool",
                text: "update_plan completed",
            },
            Entry {
                label: "tool",
                text: "apply_patch completed",
            },
            Entry {
                label: "tool",
                text: "apply_patch completed",
            },
            Entry {
                label: "tool",
                text: "read_file failed",
            },
            Entry {
                label: "tool",
                text: "read_file failed",
            },
            Entry {
                label: "error",
                text: "Permission denied while opening src/private.rs\nCaused by policy.",
            },
            Entry {
                label: "tool",
                text: "list_dir completed",
            },
        ];
        let rendered_lines = lines(&entries, false);
        let rendered = rendered_lines.iter().map(content).collect::<Vec<_>>();
        assert_eq!(
            rendered,
            [
                "Explored  2 file reads · 1 directory listing",
                "Plan  updated",
                "Patch  completed",
                "Patch  completed",
                "!  File read failed",
                "!  File read failed",
                "",
                "!  Permission denied while opening src/private.rs",
                "   Caused by policy.",
                "",
                "Explored  1 directory listing",
            ]
        );
        assert_eq!(rendered_lines[4].spans[0].style.fg, Some(WARNING));
        assert_eq!(rendered_lines[7].spans[0].style.fg, Some(WARNING));
        assert!(
            rendered_lines[0]
                .spans
                .iter()
                .all(|span| span.style.fg == Some(MUTED))
        );
        assert!(
            rendered_lines[1]
                .spans
                .iter()
                .all(|span| span.style.fg == Some(MUTED))
        );
    }

    #[test]
    fn short_plain_prompts_share_a_line_and_rich_prompts_keep_the_speaker() {
        let short = [Entry {
            label: "user",
            text: "test",
        }];
        let rendered = lines(&short, false);
        assert_eq!(content(&rendered[0]), "You  test");
        assert_eq!(rendered[0].spans[0].content, "You  ");
        assert_eq!(rendered[0].spans[0].style.fg, Some(accent()));
        assert_eq!(rendered[0].spans[1].style.fg, Some(TEXT));
        let plain = lines(&short, true);
        assert_eq!(content(&plain[0]), "You  test");
        assert_eq!(plain[0].spans[0].content, "You  ");
        assert!(plain[0].spans.iter().all(|span| span.style.fg.is_none()));

        let long = [Entry {
            label: "human",
            text: "This prompt is intentionally longer than the compact one line limit so it stays readable.",
        }];
        let rendered = lines(&long, false);
        assert_eq!(content(&rendered[0]), "You");
        assert_eq!(content(&rendered[1]), long[0].text);

        let markdown = [Entry {
            label: "you",
            text: "Run `cargo test` please.",
        }];
        let rendered = lines(&markdown, false);
        assert_eq!(content(&rendered[0]), "You");
        assert_eq!(content(&rendered[1]), "Run cargo test please.");
        let code = rendered[1]
            .spans
            .iter()
            .find(|span| span.content == "cargo test")
            .unwrap();
        assert_eq!(code.style.fg, Some(TEXT));
        assert!(code.style.add_modifier.contains(Modifier::BOLD));

        let multiline = [Entry {
            label: "you",
            text: "first line\nsecond line",
        }];
        let rendered = lines(&multiline, false);
        assert_eq!(content(&rendered[0]), "You");
        assert_eq!(content(&rendered[1]), "first line");
        assert_eq!(content(&rendered[2]), "second line");
    }

    #[test]
    fn speakers_are_distinct_and_message_text_is_neutral() {
        let entries = [
            Entry {
                label: "you",
                text: "Check **status**.",
            },
            Entry {
                label: "assistant",
                text: "Status is *ready*.",
            },
        ];
        let rendered = lines(&entries, false);
        assert_eq!(content(&rendered[1]), "Check status.");
        assert_eq!(rendered[0].style.fg, Some(accent()));
        let prompt_emphasis = rendered[1]
            .spans
            .iter()
            .find(|span| span.content == "status")
            .unwrap();
        assert_eq!(prompt_emphasis.style.fg, Some(TEXT));
        assert!(prompt_emphasis.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(content(&rendered[4]), "Status is ready.");
        assert_eq!(rendered[3].style.fg, Some(TEXT));
        let response_emphasis = rendered[4]
            .spans
            .iter()
            .find(|span| span.content == "ready")
            .unwrap();
        assert_eq!(response_emphasis.style.fg, Some(TEXT));
        assert!(
            response_emphasis
                .style
                .add_modifier
                .contains(Modifier::ITALIC)
        );

        let plain = lines(&entries, true);
        assert!(
            plain
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| span.style.fg.is_none())
        );
    }

    #[test]
    fn incomplete_fence_keeps_code_indentation() {
        let entries = [Entry {
            label: "assistant",
            text: "```rust\n    println!(\"still streaming\");",
        }];
        let lines = lines(&entries, false);
        assert_eq!(content(&lines[1]), "╭─ rust");
        assert_eq!(lines[1].style.fg, Some(MUTED));
        assert!(!lines[1].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(content(&lines[2]), "│      println!(\"still streaming\");");
        let plain = super::lines(&entries, true);
        assert_eq!(content(&plain[1]), "```rust");
        assert_eq!(content(&plain[2]), "    println!(\"still streaming\");");
    }

    #[test]
    fn fenced_code_body_is_neutral_between_subtle_boundaries() {
        let entries = [Entry {
            label: "assistant",
            text: "```rust\nlet count = 2;\n```",
        }];
        let rendered = lines(&entries, false);
        assert_eq!(content(&rendered[1]), "╭─ rust");
        assert_eq!(rendered[1].style.fg, Some(MUTED));
        assert_eq!(content(&rendered[2]), "│  let count = 2;");
        assert_eq!(rendered[2].spans[1].style.fg, Some(TEXT));
        assert_eq!(content(&rendered[3]), "╰─");
        assert_eq!(rendered[3].style.fg, Some(MUTED));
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
