//! Small, dependency-free transcript formatting for the terminal view.

use std::collections::HashMap;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::{
    Entry, MUTED, SURFACE_TEXT, TEXT, WARNING, accent, code_tone, fit_label, foreground,
    sanitize_terminal, strong,
};

pub(super) const USER_BAND: Color = super::SURFACE;
const USER_TEXT: Color = SURFACE_TEXT;

/// How a transcript is turned into lines. `width` is the pane width when known
/// and `pad_user` adds the composer-style blank band rows around user messages.
#[derive(Clone, Copy)]
pub(super) struct LineOpts {
    pub plain: bool,
    pub width: Option<u16>,
    pub pad_user: bool,
}

/// Let the terminal wrap the message body in its own column. The speaker marker
/// stays in the gutter even when the first visible row is halfway through a turn.
pub(super) fn draw_history(
    frame: &mut ratatui::Frame<'_>,
    area: ratatui::layout::Rect,
    entries: &[Entry<'_>],
    plain: bool,
    scroll: Option<u16>,
) -> u16 {
    use ratatui::{
        layout::Rect,
        widgets::{Paragraph, Wrap},
    };
    if area.is_empty() {
        return 0;
    }
    let mut total = 0usize;
    let opts = LineOpts {
        plain,
        width: Some(area.width),
        pad_user: !plain && area.height >= 10 && area.width >= 12,
    };
    let rows: Vec<_> = lines_with(entries, opts)
        .into_iter()
        .map(|mut line| {
            let band = line.style.bg == Some(USER_BAND);
            let has_marker = !plain
                && area.width > 3
                && line.spans.first().is_some_and(|s| {
                    matches!(s.content.as_ref(), "› " | "• " | "  " | "✗ " | "✓ " | "! ")
                });
            let mut marker = has_marker.then(|| Line::from(line.spans.remove(0)));
            // A gutter bar or list marker right after the gutter hangs
            // wrapped text under the content, not under the marker.
            let hang = if has_marker
                && line
                    .spans
                    .first()
                    .is_some_and(|span| is_hang_marker(span.content.as_ref()))
            {
                let span = line.spans.remove(0);
                let width = span.width() as u16;
                if let Some(marker) = marker.as_mut() {
                    marker.spans.push(span);
                }
                width
            } else {
                0
            };
            // Band rows copy the composer: one column of padding on each side.
            let padded = band && area.width >= 12;
            let (lead, inset, right) = if padded {
                (1, 3, 1)
            } else if has_marker {
                (0, 2 + hang, 0)
            } else {
                (0, 0, 0)
            };
            let text = Paragraph::new(line).wrap(Wrap { trim: false });
            let count = text
                .line_count(area.width.saturating_sub(inset + right).max(1))
                .max(1);
            let start = total;
            total += count;
            (start, count, (lead, inset, right), band, marker, text)
        })
        .collect();
    let limit = super::scroll_limit(total, area.height);
    let top = usize::from(scroll.unwrap_or(limit).min(limit));
    let gap = if plain {
        0
    } else {
        usize::from(area.height).saturating_sub(total + 1)
    };
    let bottom = top + usize::from(area.height) - gap;
    for (start, count, (lead, inset, right), band, marker, text) in rows {
        let first = start.max(top);
        let end = (start + count).min(bottom);
        if first >= end {
            continue;
        }
        let y = area.y + (gap + first - top) as u16;
        let height = (end - first) as u16;
        if band {
            frame.buffer_mut().set_style(
                Rect::new(area.x, y, area.width, height),
                Style::new().bg(USER_BAND),
            );
        }
        if first == start
            && let Some(marker) = marker
        {
            frame.render_widget(
                marker,
                Rect::new(area.x + lead, y, inset.saturating_sub(lead), 1),
            );
        }
        frame.render_widget(
            text.scroll(((first - start).min(usize::from(u16::MAX)) as u16, 0)),
            Rect::new(
                area.x + inset,
                y,
                area.width.saturating_sub(inset + right),
                height,
            ),
        );
    }
    limit
}

/// Markers whose text should hang beside them when wrapped: the diff and
/// code gutter bar, quotes, and bullet or numbered list markers.
fn is_hang_marker(content: &str) -> bool {
    if content == "│ " || content == "> " {
        return true;
    }
    let Some(token) = content.strip_suffix(' ') else {
        return false;
    };
    matches!(token, "-" | "*" | "+")
        || token
            .strip_suffix(['.', ')'])
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Format transcript entries as owned lines suitable for rendering and scrolling.
#[allow(dead_code)]
pub(super) fn lines(entries: &[Entry<'_>], plain: bool) -> Vec<Line<'static>> {
    lines_with(
        entries,
        LineOpts {
            plain,
            width: None,
            pad_user: false,
        },
    )
}

/// Like [`lines`], with width and band-padding options.
pub(super) fn lines_with(entries: &[Entry<'_>], opts: LineOpts) -> Vec<Line<'static>> {
    let LineOpts {
        plain,
        pad_user,
        width,
    } = opts;
    // Text columns left once the 2-cell gutter marker is peeled off a row.
    let row_width = width.map(|width| usize::from(width).saturating_sub(if plain { 0 } else { 2 }));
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
    // An allowed approval waits here for the action it allowed, so the pair
    // reads as one row instead of repeating the command or path.
    let mut grant: Option<String> = None;
    // The last remembered-grant note shown: a repeat of it stays silent.
    let mut noted: Option<String> = None;

    while let Some((entry, speaker, safe_text)) = visible.next() {
        if successful_tool_completion(entry.label, &safe_text).is_some_and(|name| {
            matches!(name, "edit_file" | "write_file")
                && visible
                    .peek()
                    .is_some_and(|(next_entry, _, _)| next_entry.label.eq_ignore_ascii_case("diff"))
        }) {
            previous_was_tool = true;
            continue;
        }

        let is_tool = entry.label == "tool"
            || entry.label.starts_with("tool:")
            || entry.label == "shell"
            || entry.label == "approval"
            || (entry.label.eq_ignore_ascii_case("error") && previous_was_tool);

        // The allowed action never produced its own row: keep the decision.
        let folds = entry.label == "shell" || entry.label.eq_ignore_ascii_case("diff");
        if let Some(text) = grant.take_if(|_| !folds) {
            if !output.is_empty() && !previous_was_tool {
                output.push(Line::default());
            }
            output.push(approval_line(&text, plain));
            previous_was_tool = true;
        }

        if entry.label == "approval" && !safe_text.starts_with("Denied") && visible.peek().is_some()
        {
            grant = Some(safe_text);
            continue;
        }

        if !output.is_empty() && !(previous_was_tool && is_tool) {
            output.push(Line::default());
        }

        if entry.label == "approval" {
            output.push(approval_line(&safe_text, plain));
            previous_was_tool = true;
            continue;
        }

        if entry.label == "shell" {
            output.extend(shell_rows(&safe_text, plain, row_width));
            output.extend(grant_note(grant.take(), &mut noted, plain));
            previous_was_tool = true;
            continue;
        }

        if let Some(name) = successful_tool_completion(entry.label, &safe_text)
            && !is_change_tool(name)
        {
            let mut actions = vec![(name.to_owned(), 1usize)];
            while let Some((next_entry, _, next_text)) = visible.peek() {
                let Some(next_name) = successful_tool_completion(next_entry.label, next_text)
                else {
                    break;
                };
                if is_change_tool(next_name) {
                    break;
                }
                if let Some((_, count)) = actions.iter_mut().find(|(action, _)| action == next_name)
                {
                    *count += 1;
                } else {
                    actions.push((next_name.to_owned(), 1));
                }
                visible.next();
            }
            output.push(action_summary_line(&actions, plain, row_width));
            previous_was_tool = true;
            continue;
        }

        if let Some((name, tone)) = speaker {
            if plain && name == "You" && is_short_plain_prompt(&safe_text) {
                output.push(Line::from(vec![
                    Span::styled("You  ", strong(tone, plain)),
                    Span::styled(safe_text, foreground(TEXT, plain)),
                ]));
            } else if plain {
                let label_tone = if name == "You" { tone } else { TEXT };
                output.push(Line::from(vec![Span::styled(
                    name,
                    strong(label_tone, plain),
                )]));
                append_message_body(&mut output, &safe_text, plain, TEXT, accent(), name);
            } else {
                let padded = pad_user && name == "You";
                if padded {
                    output.push(message_line(Line::default(), name, false));
                }
                let body_start = output.len();
                append_message_body(
                    &mut output,
                    &safe_text,
                    false,
                    if name == "You" { USER_TEXT } else { TEXT },
                    if name == "You" {
                        USER_TEXT
                    } else {
                        code_tone()
                    },
                    name,
                );
                if padded {
                    if output.len() == body_start {
                        output.pop();
                    } else {
                        output.push(message_line(Line::default(), name, false));
                    }
                }
            }
        } else {
            if entry.label.eq_ignore_ascii_case("diff")
                || entry.label.eq_ignore_ascii_case("worktree diff")
            {
                let is_worktree = entry.label.eq_ignore_ascii_case("worktree diff");
                let heading_row = output.len();
                append_diff_entry(
                    &mut output,
                    if is_worktree {
                        "Worktree diff"
                    } else {
                        "Patch"
                    },
                    &safe_text,
                    plain,
                    !is_worktree && !plain,
                    !is_worktree && !plain,
                    true,
                );
                if let Some(note) = grant_note(grant.take(), &mut noted, plain) {
                    output.insert(heading_row + 1, note);
                }
                previous_was_tool = false;
                continue;
            }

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
                    let marker = match (plain, line_index == 0) {
                        (true, true) => "!  ",
                        (true, false) => "   ",
                        (false, true) => "! ",
                        (false, false) => "  ",
                    };
                    // Advice under the headline is secondary: quiet it.
                    let tone = if line_index == 0 { TEXT } else { MUTED };
                    output.push(Line::from(vec![
                        Span::styled(marker, strong(WARNING, plain)),
                        Span::styled(text.to_owned(), foreground(tone, plain)),
                    ]));
                }
            } else if entry.label == "queued" {
                // A message waiting to steer the run: the draft in a quiet
                // tone under the user's marker, then what the keys do with it.
                let rows: Vec<&str> = safe_text.split('\n').collect();
                let (hint, message) = rows.split_last().unwrap_or((&"", &[]));
                for (index, text) in message.iter().take(MAX_NOTE_ROWS).enumerate() {
                    let marker = match (plain, index == 0) {
                        (true, true) => "> ",
                        (false, true) => "› ",
                        _ => "  ",
                    };
                    output.push(Line::from(vec![
                        Span::styled(marker, foreground(accent(), plain)),
                        Span::styled(
                            (*text).to_owned(),
                            foreground(MUTED, plain).add_modifier(if plain {
                                Modifier::empty()
                            } else {
                                Modifier::ITALIC
                            }),
                        ),
                    ]));
                }
                if message.len() > MAX_NOTE_ROWS {
                    output.push(Line::styled(
                        format!(
                            "  {} +{} more lines",
                            if plain { "..." } else { "…" },
                            message.len() - MAX_NOTE_ROWS
                        ),
                        foreground(MUTED, plain),
                    ));
                }
                output.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled("Queued", strong(MUTED, plain)),
                    Span::styled(format!("  {hint}"), foreground(MUTED, plain)),
                ]));
            } else if let Some((name, "failed")) = tool_completion(entry.label, &safe_text) {
                output.push(Line::from(vec![
                    Span::styled(if plain { "x " } else { "✗ " }, strong(WARNING, plain)),
                    Span::styled(tool_label(name), strong(MUTED, plain)),
                    Span::styled("  failed", foreground(MUTED, plain)),
                ]));
            } else if let Some((name, status)) = tool_completion(entry.label, &safe_text) {
                output.push(bulleted(
                    vec![
                        Span::styled(tool_label(name), strong(label_tone, plain)),
                        Span::styled(format!("  {status}"), foreground(MUTED, plain)),
                    ],
                    plain,
                ));
            } else {
                let label = if plain { label } else { title_case(&label) };
                let body_tone = if label.eq_ignore_ascii_case("model") {
                    MUTED
                } else {
                    TEXT
                };
                let mut rows = safe_text.split('\n');
                let first = rows.next().unwrap_or_default();
                let failed_check = label.eq_ignore_ascii_case("check") && check_failed(first);
                let label_tone = if failed_check { WARNING } else { label_tone };
                let mut spans = Vec::new();
                if failed_check && !plain {
                    spans.push(Span::styled("✗ ", strong(WARNING, false)));
                } else if !plain {
                    spans.push(Span::styled("• ", foreground(MUTED, false)));
                }
                spans.push(Span::styled(
                    format!("{label}  "),
                    strong(label_tone, plain),
                ));
                spans.push(Span::styled(first.to_owned(), foreground(body_tone, plain)));
                output.push(Line::from(spans));
                let rest: Vec<&str> = rows.collect();
                for text in rest.iter().take(MAX_NOTE_ROWS) {
                    let mut spans = Vec::new();
                    if plain {
                        spans.push(Span::raw("  "));
                    } else {
                        spans.push(Span::raw("    "));
                        spans.push(Span::styled("│ ", foreground(MUTED, false)));
                    }
                    spans.push(Span::styled(
                        (*text).to_owned(),
                        foreground(if plain { TEXT } else { MUTED }, plain),
                    ));
                    output.push(Line::from(spans));
                }
                if rest.len() > MAX_NOTE_ROWS {
                    let more = format!(
                        "{} +{} more lines",
                        if plain { "..." } else { "…" },
                        rest.len() - MAX_NOTE_ROWS
                    );
                    let mut spans = Vec::new();
                    if plain {
                        spans.push(Span::raw("  "));
                    } else {
                        spans.push(Span::raw("    "));
                        spans.push(Span::styled("│ ", foreground(MUTED, false)));
                    }
                    spans.push(Span::styled(more, foreground(MUTED, plain)));
                    output.push(Line::from(spans));
                }
            }
        }

        previous_was_tool = is_tool;
    }

    output
}

pub(super) fn session_changes(entries: &[Entry<'_>], plain: bool) -> Vec<Line<'static>> {
    let mut output = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.label.eq_ignore_ascii_case("diff"))
    {
        if !output.is_empty() {
            output.push(Line::default());
        }
        append_diff_entry(
            &mut output,
            "Patch",
            &sanitize_terminal(entry.text),
            plain,
            false,
            false,
            false,
        );
    }

    if output.is_empty() {
        output.push(Line::styled(
            "No file edits recorded in this session.",
            foreground(MUTED, plain),
        ));
    }
    output
}

fn append_diff_entry(
    output: &mut Vec<Line<'static>>,
    heading: &str,
    text: &str,
    plain: bool,
    compact_long_patch: bool,
    summarize_files: bool,
    bullet: bool,
) {
    let rows = text.split('\n').collect::<Vec<_>>();
    let summaries = summarize_files
        .then(|| unified_file_summaries(&rows))
        .flatten()
        .filter(|summaries| !summaries.is_empty());
    let selected = if compact_long_patch && summaries.is_some() && rows.len() > 12 {
        diff_preview_indices(&rows)
    } else {
        (0..rows.len()).collect()
    };
    let truncated = selected.len() < rows.len();

    let mut hidden_file_headers = vec![false; rows.len()];
    if let Some(summaries) = &summaries {
        let visible_summaries = if truncated {
            &summaries[..summaries.len().min(1)]
        } else {
            summaries
        };
        for summary in visible_summaries {
            push_file_summary(output, summary, !truncated, plain);
            hidden_file_headers[summary.old_header] = true;
            hidden_file_headers[summary.new_header] = true;
        }
    } else {
        let verb = vec![tool_verb(heading, MUTED, plain)];
        output.push(if bullet {
            bulleted(verb, plain)
        } else {
            Line::from(verb)
        });
    }

    let mut diff_rows = DiffRows::default();
    let mut selected_rows = selected.iter().copied().peekable();
    let mut previous_selected = None;
    let mut omitted = 0usize;
    for (index, row) in rows.iter().enumerate() {
        if selected_rows.peek() == Some(&index) {
            if previous_selected.is_some_and(|previous| index > previous + 1) {
                push_diff_ellipsis(output, plain, if plain { "..." } else { "…" });
            }
            let file_metadata = summaries.is_some() && !diff_rows.in_hunk && is_diff_metadata(row);
            let style = diff_rows.row_style(row, plain);
            if !hidden_file_headers[index] && !file_metadata {
                output.push(gutter_row(row, style, plain));
            }
            previous_selected = Some(index);
            selected_rows.next();
        } else {
            // Keep the patch state accurate while skipping the omitted rows.
            let header = row.starts_with("@@")
                || (!diff_rows.in_hunk && (is_diff_metadata(row) || is_diff_file_header(row)));
            diff_rows.row_style(row, plain);
            if !header {
                omitted += 1;
            }
        }
    }

    if truncated {
        let dots = if plain { "..." } else { "…" };
        push_diff_ellipsis(
            output,
            plain,
            &format!("{dots} +{omitted} more lines  /diff to review"),
        );
    }
}

struct UnifiedFileSummary {
    path: String,
    created: bool,
    deleted: bool,
    additions: usize,
    removals: usize,
    old_header: usize,
    new_header: usize,
}

fn unified_file_summaries(rows: &[&str]) -> Option<Vec<UnifiedFileSummary>> {
    let mut summaries: Vec<UnifiedFileSummary> = Vec::new();
    let mut current: Option<usize> = None;
    let mut diff_rows = DiffRows::default();
    let mut index = 0;

    while index < rows.len() {
        if is_truncation_sentinel(rows[index]) {
            return None;
        }
        if !diff_rows.in_hunk && is_old_file_header(rows[index]) {
            let new_header = index + 1;
            let new_line = rows.get(new_header)?;
            if !is_new_file_header(new_line) {
                return None;
            }
            let old_path = unified_path(rows[index], "---", "a/")?;
            let new_path = unified_path(new_line, "+++", "b/")?;
            let created = old_path == "/dev/null";
            let deleted = new_path == "/dev/null";
            let path = if deleted { old_path } else { new_path };
            summaries.push(UnifiedFileSummary {
                path,
                created,
                deleted,
                additions: 0,
                removals: 0,
                old_header: index,
                new_header,
            });
            current = Some(summaries.len() - 1);
            index += 2;
            continue;
        }

        if rows[index].starts_with("@@") {
            if !rows[index].starts_with("@@ ")
                || current.is_none()
                || hunk_counts(rows[index]).is_none()
            {
                return None;
            }
        } else if diff_rows.in_hunk
            && let Some(file) = current.map(|current| &mut summaries[current])
        {
            if rows[index].starts_with('+') {
                file.additions += 1;
            } else if rows[index].starts_with('-') {
                file.removals += 1;
            }
        }

        diff_rows.row_style(rows[index], true);
        index += 1;
    }

    (!diff_rows.in_hunk && !summaries.is_empty()).then_some(summaries)
}

fn is_truncation_sentinel(line: &str) -> bool {
    matches!(
        line,
        "... [preview truncated; remaining diff lines omitted]" | "… source truncated"
    )
}

fn is_old_file_header(line: &str) -> bool {
    line.starts_with("--- ") || line.starts_with("---\t")
}

fn is_new_file_header(line: &str) -> bool {
    line.starts_with("+++ ") || line.starts_with("+++\t")
}

fn unified_path(line: &str, marker: &str, side_prefix: &str) -> Option<String> {
    let path = line
        .strip_prefix(marker)?
        .trim_start()
        .split('\t')
        .next()?
        .trim();
    let path = path
        .strip_prefix('"')
        .and_then(|path| path.strip_suffix('"'))
        .unwrap_or(path);
    Some(path.strip_prefix(side_prefix).unwrap_or(path).to_owned())
}

fn push_file_summary(
    output: &mut Vec<Line<'static>>,
    file: &UnifiedFileSummary,
    include_counts: bool,
    plain: bool,
) {
    let label = if file.created {
        "Created "
    } else if file.deleted {
        "Deleted "
    } else {
        "Edited "
    };
    let mut spans = vec![
        tool_verb(label, MUTED, plain),
        Span::styled(file.path.clone(), foreground(TEXT, plain)),
    ];
    if !plain {
        spans.insert(0, Span::styled("• ", foreground(MUTED, false)));
    }
    if include_counts {
        spans.push(Span::styled("  ", foreground(MUTED, plain)));
        if !file.deleted {
            spans.push(Span::styled(
                format!("+{}", file.additions),
                strong(DIFF_GREEN, plain),
            ));
        }
        if file.deleted {
            spans.push(Span::styled(
                format!("-{}", file.removals),
                strong(DIFF_BLUE, plain),
            ));
        } else if !file.created {
            spans.push(Span::styled(" ", foreground(MUTED, plain)));
            spans.push(Span::styled(
                format!("-{}", file.removals),
                strong(DIFF_BLUE, plain),
            ));
        }
    }
    output.push(Line::from(spans));
}

fn push_diff_ellipsis(output: &mut Vec<Line<'static>>, plain: bool, text: &str) {
    output.push(gutter_row(text, foreground(MUTED, plain), plain));
}

/// `  │ text`: a diff or code row with its gutter bar at column 2 and the text
/// at column 4 (plain mode has no gutter).
fn gutter_row(text: &str, style: Style, plain: bool) -> Line<'static> {
    let mut spans = Vec::new();
    if !plain {
        spans.push(Span::raw("  "));
        spans.push(Span::styled("│ ", foreground(MUTED, false)));
    }
    spans.push(Span::styled(text.to_owned(), style));
    Line::from(spans)
}

fn diff_preview_indices(rows: &[&str]) -> Vec<usize> {
    const MAX_PREVIEW_ROWS: usize = 8;
    let Some(hunk) = rows.iter().position(|row| row.starts_with("@@")) else {
        return (0..rows.len().min(MAX_PREVIEW_ROWS)).collect();
    };

    let mut selected = (0..hunk.min(4)).collect::<Vec<_>>();
    selected.push(hunk);

    let mut removal = None;
    let mut addition = None;
    for (index, row) in rows.iter().enumerate().skip(hunk + 1) {
        if row.starts_with("diff --") {
            break;
        }
        if removal.is_none() && row.starts_with('-') {
            removal = Some(index);
        } else if addition.is_none() && row.starts_with('+') {
            addition = Some(index);
        }
    }
    selected.extend(removal);
    selected.extend(addition);

    // Fill the remaining space with nearby hunk rows without displacing the
    // metadata and first changed rows that make the preview useful.
    for (index, row) in rows.iter().enumerate().skip(hunk + 1) {
        if selected.len() >= MAX_PREVIEW_ROWS {
            break;
        }
        if row.starts_with("diff --") {
            break;
        }
        selected.push(index);
    }
    selected.sort_unstable();
    selected.dedup();
    selected
}

fn speaker(label: &str) -> Option<(&'static str, Color)> {
    if matches!(label, "you" | "user" | "human") {
        Some(("You", accent()))
    } else if matches!(label, "assistant" | "agent") {
        Some((crate::brand::NAME, accent()))
    } else {
        None
    }
}

fn append_message_body(
    output: &mut Vec<Line<'static>>,
    text: &str,
    plain: bool,
    content_tone: Color,
    markup_tone: Color,
    name: &str,
) {
    let mut fence = None;
    let mut active_diff = false;
    let mut diff_rows = DiffRows::default();
    let mut marked = false;
    let mut content_end = output.len();

    for text in text.split('\n').skip_while(|line| line.trim().is_empty()) {
        if let Some(active) = fence {
            if closes_fence(text, active) {
                if plain {
                    output.push(message_line(
                        Line::styled(text.to_owned(), foreground(MUTED, plain)),
                        name,
                        plain,
                    ));
                }
                fence = None;
                active_diff = false;
                diff_rows = DiffRows::default();
            } else {
                let style = if active_diff {
                    diff_rows.row_style(text, plain)
                } else {
                    foreground(if name == "You" { USER_TEXT } else { TEXT }, plain)
                };
                output.push(message_line(gutter_row(text, style, plain), name, plain));
            }
        } else if let Some(open) = opens_fence(text) {
            let info = text.trim_start()[open.length..].trim();
            // Rich mode shows only a quiet language label; the gutter marks the code.
            if plain {
                output.push(message_line(
                    Line::styled(text.to_owned(), foreground(MUTED, plain)),
                    name,
                    plain,
                ));
            } else if !info.is_empty() {
                output.push(message_line(
                    Line::from(vec![Span::raw("  "), Span::raw(info.to_owned())])
                        .style(foreground(MUTED, false)),
                    name,
                    plain,
                ));
            }
            active_diff = is_diff_fence(info);
            diff_rows = DiffRows::default();
            fence = Some(open);
        } else if text.trim().is_empty() {
            output.push(message_line(Line::default(), name, plain));
        } else {
            let mut line = markdown_line(text, plain, content_tone, markup_tone);
            if !plain {
                let prefix = if name == "You" {
                    if marked { "  " } else { "› " }
                } else if marked || is_structural_markdown(text) {
                    "  "
                } else if !marked {
                    "• "
                } else {
                    "  "
                };
                if !marked && (name == "You" || !is_structural_markdown(text)) {
                    marked = true;
                }
                if !prefix.is_empty() {
                    let marker = foreground(accent(), false);
                    let mut spans = vec![Span::styled(prefix, marker)];
                    spans.append(&mut line.spans);
                    line = Line::from(spans);
                }
            }
            output.push(message_line(line, name, plain));
        }

        if fence.is_some() || !text.trim().is_empty() {
            content_end = output.len();
        }
    }
    output.truncate(content_end);
}

fn message_line(line: Line<'static>, name: &str, plain: bool) -> Line<'static> {
    if plain || name != "You" {
        return line;
    }
    let mut line = line.style(Style::default().fg(USER_TEXT).bg(USER_BAND));
    if line.spans.is_empty() {
        line.spans.push(Span::styled(
            " ",
            Style::default().fg(USER_TEXT).bg(USER_BAND),
        ));
    }
    line
}

fn is_structural_markdown(text: &str) -> bool {
    heading_prefix(text).is_some() || list_prefix(text).is_some() || quote_prefix(text).is_some()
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

/// A tool-row verb (`Ran`, `Edited`, `Denied`): bold and quiet, or bold
/// warning for a denial, so the verbs cannot drift apart.
fn tool_verb(label: &str, tone: Color, plain: bool) -> Span<'static> {
    Span::styled(label.to_owned(), strong(tone, plain))
}

/// `• Ran npm test` for a finished `bash` call. The row text is the one-line
/// command, a newline, and its outcome. Success is silent; a failure marks the
/// row and adds a tree row with the outcome. The command is cut to one row.
fn shell_rows(text: &str, plain: bool, width: Option<usize>) -> Vec<Line<'static>> {
    let (command, outcome) = text.split_once('\n').unwrap_or((text, ""));
    let failed = !outcome.is_empty() && outcome != "exit 0";
    // `width` is what is left after the peeled marker (plain mode peels none,
    // but a failed row there still leads with `x `). "Ran " takes 4 more cells.
    let command = match width {
        Some(width) => {
            let avail = width.saturating_sub(4 + usize::from(plain && failed) * 2);
            if avail < 4 {
                String::new()
            } else {
                fit_label(command, avail, plain)
            }
        }
        None => command.to_owned(),
    };
    let marker = match (failed, plain) {
        (true, true) => Some(Span::styled("x ", strong(WARNING, true))),
        (true, false) => Some(Span::styled("✗ ", strong(WARNING, false))),
        (false, true) => None,
        (false, false) => Some(Span::styled("• ", foreground(MUTED, false))),
    };
    let mut spans: Vec<_> = marker.into_iter().collect();
    if command.is_empty() && width.is_some() {
        spans.push(tool_verb("Ran", MUTED, plain));
    } else {
        spans.push(tool_verb("Ran ", MUTED, plain));
        spans.push(Span::styled(command, foreground(TEXT, plain)));
    }
    let mut rows = vec![Line::from(spans)];
    if failed {
        rows.push(tree_row(outcome, WARNING, plain));
    }
    rows
}

/// `  └ detail`: a quiet detail row hanging under the row above it.
fn tree_row(text: &str, tone: Color, plain: bool) -> Line<'static> {
    Line::from(vec![
        Span::raw("  "),
        Span::styled(if plain { "`- " } else { "└ " }, foreground(MUTED, plain)),
        Span::styled(text.to_owned(), foreground(tone, plain)),
    ])
}

/// A row led by the muted `• ` tool bullet (plain mode has no bullet).
fn bulleted(mut spans: Vec<Span<'static>>, plain: bool) -> Line<'static> {
    if !plain {
        spans.insert(0, Span::styled("• ", foreground(MUTED, false)));
    }
    Line::from(spans)
}

const MAX_NOTE_ROWS: usize = 12;

fn check_failed(first: &str) -> bool {
    let lower = first.to_ascii_lowercase();
    if ["failed", "error", "timed out"]
        .iter()
        .any(|word| lower.contains(word))
    {
        return true;
    }
    lower.find("exit ").is_some_and(|at| {
        let code = lower[at + 5..]
            .trim_start()
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap_or_default();
        !code.is_empty() && code.parse::<u32>().is_ok_and(|code| code != 0)
    })
}

fn title_case(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// `✓ Allowed once  src/main.rs` for a resolved approval. The row text is the
/// decision, a newline, and a one-line subject.
fn approval_line(text: &str, plain: bool) -> Line<'static> {
    let (decision, subject) = text.split_once('\n').unwrap_or((text, ""));
    let subject = subject.split('\n').next().unwrap_or_default();
    let denied = decision.starts_with("Denied");
    let (marker, tone) = match (denied, plain) {
        (true, true) => ("x ", WARNING),
        (true, false) => ("✗ ", WARNING),
        (false, true) => ("+ ", DIFF_GREEN),
        (false, false) => ("✓ ", DIFF_GREEN),
    };
    let mut spans = vec![
        Span::styled(marker, strong(tone, plain)),
        if denied {
            tool_verb(decision, WARNING, plain)
        } else {
            Span::styled(decision.to_owned(), foreground(MUTED, plain))
        },
    ];
    if !subject.is_empty() {
        spans.push(Span::styled(
            format!("  {subject}"),
            foreground(if denied { MUTED } else { TEXT }, plain),
        ));
    }
    Line::from(spans)
}

/// Note a remembered approval in a tree row under the action it allowed. A
/// one-time "Allowed once" needs no note (the action running is the evidence)
/// and a decision repeating the one noted just before it stays silent.
fn grant_note(
    grant: Option<String>,
    noted: &mut Option<String>,
    plain: bool,
) -> Option<Line<'static>> {
    let grant = grant?;
    let decision = grant.split('\n').next().unwrap_or_default().to_lowercase();
    if decision.is_empty() || decision == "allowed once" || decision.starts_with("denied") {
        return None;
    }
    if noted.as_deref() == Some(decision.as_str()) {
        return None;
    }
    let row = tree_row(&decision, MUTED, plain);
    *noted = Some(decision);
    Some(row)
}

fn tool_label(name: &str) -> String {
    match name {
        "run_check" => "Project check",
        "bash" => "Shell command",
        "apply_patch" => "Patch",
        "read_file" => "File read",
        "write_file" => "File write",
        "edit_file" => "File edit",
        "list_dir" => "Directory listing",
        "grep" => "Code search",
        "glob" => "File search",
        "git_changes" => "Change review",
        "delegate" => "Helpers",
        "wait_report" => "Helper report",
        "update_plan" => "Plan update",
        _ => return name.replace('_', " "),
    }
    .into()
}

fn is_change_tool(name: &str) -> bool {
    matches!(
        name,
        "edit_file" | "write_file" | "apply_patch" | "edit" | "write"
    )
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

fn action_summary_line(
    actions: &[(String, usize)],
    plain: bool,
    width: Option<usize>,
) -> Line<'static> {
    let explored = actions.iter().all(|(name, _)| {
        matches!(
            name.as_str(),
            "read_file" | "list_dir" | "grep" | "glob" | "git_changes"
        )
    });
    let details = actions
        .iter()
        .map(|(name, count)| action_phrase(name, *count))
        .collect::<Vec<_>>()
        .join(if plain { ", " } else { " · " });
    let verb = if explored { "Explored  " } else { "Actions  " };
    let details = match width {
        Some(width) => fit_label(&details, width.saturating_sub(verb.len()), plain),
        None => details,
    };
    bulleted(
        vec![
            tool_verb(verb, MUTED, plain),
            Span::styled(details, foreground(MUTED, plain)),
        ],
        plain,
    )
}

fn action_phrase(name: &str, count: usize) -> String {
    let (singular, plural) = match name {
        "read_file" => ("file read", "file reads"),
        "list_dir" => ("directory listing", "directory listings"),
        "grep" => ("code search", "code searches"),
        "glob" => ("file search", "file searches"),
        "git_changes" => ("change review", "change reviews"),
        "delegate" => ("helper launch", "helper launches"),
        "wait_report" => ("helper report", "helper reports"),
        "run_check" => ("project check", "project checks"),
        "bash" => ("shell command", "shell commands"),
        "update_plan" => ("plan update", "plan updates"),
        "knowledge_search" => ("knowledge search", "knowledge searches"),
        "knowledge_recall" => ("knowledge recall", "knowledge recalls"),
        _ => {
            let noun = tool_label(name).to_lowercase();
            return format!("{count} {noun}{}", if count == 1 { "" } else { "s" });
        }
    };
    format!("{count} {}", if count == 1 { singular } else { plural })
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

fn markdown_line(
    text: &str,
    plain: bool,
    content_tone: Color,
    markup_tone: Color,
) -> Line<'static> {
    let mut spans = Vec::new();

    if let Some((indent_end, marker_end)) = heading_prefix(text) {
        if indent_end > 0 {
            spans.push(Span::styled(
                text[..indent_end].to_owned(),
                foreground(MUTED, plain),
            ));
        }
        let mut heading = strong(content_tone, plain);
        if !plain && marker_end - indent_end == 2 {
            heading = heading.add_modifier(Modifier::UNDERLINED);
        }
        spans.extend(inline_spans(
            &text[marker_end..],
            heading,
            markup_tone,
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
            markup_tone,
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
            markup_tone,
            plain,
        ));
    } else {
        spans.extend(inline_spans(
            text,
            foreground(content_tone, plain),
            markup_tone,
            plain,
        ));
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

fn inline_spans(text: &str, base: Style, markup_tone: Color, plain: bool) -> Vec<Span<'static>> {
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
            // Assistant code is a soft tone, never bold; the user band keeps bold.
            let bold = plain || base.fg == Some(markup_tone);
            let mut code_style = foreground(markup_tone, plain).add_modifier(base.add_modifier);
            if bold {
                code_style = code_style.add_modifier(Modifier::BOLD);
            }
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

pub(super) const DIFF_BLUE: Color = Color::Rgb(112, 180, 255);
pub(super) const DIFF_GREEN: Color = Color::Rgb(126, 218, 145);

#[derive(Default)]
struct DiffRows {
    in_hunk: bool,
    old_remaining: Option<usize>,
    new_remaining: Option<usize>,
}

fn is_diff_fence(info: &str) -> bool {
    info.split_whitespace().next().is_some_and(|language| {
        language.eq_ignore_ascii_case("diff") || language.eq_ignore_ascii_case("patch")
    })
}

impl DiffRows {
    fn row_style(&mut self, line: &str, plain: bool) -> Style {
        if line.starts_with("diff --") || line.starts_with("Untracked files:") {
            self.in_hunk = false;
            self.old_remaining = None;
            self.new_remaining = None;
            if line.starts_with("Untracked files:") {
                return foreground(MUTED, plain);
            }
        } else if line.starts_with("@@") {
            (self.old_remaining, self.new_remaining) = hunk_counts(line)
                .map(|(old, new)| (Some(old), Some(new)))
                .unwrap_or((None, None));
            self.in_hunk = self.old_remaining != Some(0) || self.new_remaining != Some(0);
            return foreground(MUTED, plain);
        }

        let file_header = !self.in_hunk && is_diff_file_header(line);
        let color = if is_diff_metadata(line) || file_header {
            DIFF_BLUE
        } else if self.in_hunk && line.starts_with('+') {
            DIFF_GREEN
        } else if self.in_hunk && line.starts_with('-') {
            DIFF_BLUE
        } else {
            MUTED
        };
        if self.in_hunk {
            self.consume_hunk_row(line);
        }
        foreground(color, plain)
    }

    fn consume_hunk_row(&mut self, line: &str) {
        match line.as_bytes().first() {
            Some(b' ') => {
                decrement(&mut self.old_remaining);
                decrement(&mut self.new_remaining);
            }
            Some(b'-') => decrement(&mut self.old_remaining),
            Some(b'+') => decrement(&mut self.new_remaining),
            _ => return,
        }
        if self.old_remaining == Some(0) && self.new_remaining == Some(0) {
            self.in_hunk = false;
            self.old_remaining = None;
            self.new_remaining = None;
        }
    }
}

fn decrement(remaining: &mut Option<usize>) {
    if let Some(count) = remaining {
        *count = count.saturating_sub(1);
    }
}

fn hunk_counts(header: &str) -> Option<(usize, usize)> {
    let mut old = None;
    let mut new = None;
    for range in header.strip_prefix("@@")?.split_whitespace() {
        if old.is_none()
            && let Some(range) = range.strip_prefix('-')
        {
            old = Some(parse_hunk_count(range)?);
        } else if new.is_none()
            && let Some(range) = range.strip_prefix('+')
        {
            new = Some(parse_hunk_count(range)?);
        }
        if old.is_some() && new.is_some() {
            break;
        }
    }
    Some((old?, new?))
}

fn parse_hunk_count(range: &str) -> Option<usize> {
    range
        .split_once(',')
        .map_or(Some(1), |(_, count)| count.parse().ok())
}

fn is_diff_file_header(line: &str) -> bool {
    ["---", "+++"].iter().any(|marker| {
        line == *marker
            || line
                .strip_prefix(marker)
                .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with('\t'))
    })
}

fn is_diff_metadata(line: &str) -> bool {
    [
        "diff --git ",
        "diff --cc ",
        "diff --combined ",
        "index ",
        "new file mode ",
        "deleted file mode ",
        "old mode ",
        "new mode ",
        "similarity index ",
        "dissimilarity index ",
        "rename from ",
        "rename to ",
        "copy from ",
        "copy to ",
        "Binary files ",
        "GIT binary patch",
        "literal ",
        "delta ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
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
        assert_eq!(content(&lines[0]), "  Summary");
        assert_eq!(content(&lines[1]), "  - Use bold, emphasis, and code.");
        assert_eq!(
            content(&lines[2]),
            "• Unsupported ~~markup~~ stays literal."
        );
        assert!(
            lines[0].spans[1]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(
            lines[0].spans[1].style.fg,
            Some(TEXT),
            "headings are not accent"
        );
        assert!(lines[1].spans.iter().any(|span| span.content == "code"
            && span.style.fg == Some(code_tone())
            && !span.style.add_modifier.contains(Modifier::BOLD)));
        assert!(
            lines[1]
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
                "› Read the sample.",
                "",
                "• Explored  2 file reads",
                "✗ File read  failed",
                "✗ File read  failed",
                "• Explored  1 file read",
                "",
                "• First paragraph.",
                "",
                "  Second paragraph.",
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
                "• Actions  2 file reads · 1 directory listing · 1 plan update",
                "• Patch  completed",
                "• Patch  completed",
                "✗ File read  failed",
                "✗ File read  failed",
                "! Permission denied while opening src/private.rs",
                "  Caused by policy.",
                "• Explored  1 directory listing",
            ]
        );
        assert_eq!(rendered_lines[4].spans[0].style.fg, Some(WARNING));
        assert_eq!(rendered_lines[5].spans[0].style.fg, Some(WARNING));
        assert!(
            rendered_lines[0]
                .spans
                .iter()
                .all(|span| span.style.fg == Some(MUTED))
        );
        assert!(
            rendered_lines[7]
                .spans
                .iter()
                .all(|span| span.style.fg == Some(MUTED))
        );
    }

    #[test]
    fn rich_prompts_start_with_the_prompt_and_plain_mode_keeps_the_speaker() {
        let short = [Entry {
            label: "user",
            text: "test",
        }];
        let rendered = lines(&short, false);
        assert_eq!(content(&rendered[0]), "› test");
        assert_eq!(rendered[0].spans[0].content, "› ");
        assert_eq!(rendered[0].spans[0].style.fg, Some(accent()));
        assert_eq!(rendered[0].spans[1].style.fg, Some(USER_TEXT));
        assert_eq!(rendered[0].style.bg, Some(USER_BAND));
        let plain = lines(&short, true);
        assert_eq!(content(&plain[0]), "You  test");
        assert_eq!(plain[0].spans[0].content, "You  ");
        assert!(plain[0].spans.iter().all(|span| span.style.fg.is_none()));

        let long = [Entry {
            label: "human",
            text: "This prompt is intentionally longer than the compact one line limit so it stays readable.",
        }];
        let rendered = lines(&long, false);
        assert_eq!(content(&rendered[0]), format!("› {}", long[0].text));
        assert_eq!(rendered.len(), 1);

        let markdown = [Entry {
            label: "you",
            text: "Run `cargo test` please.",
        }];
        let rendered = lines(&markdown, false);
        assert_eq!(content(&rendered[0]), "› Run cargo test please.");
        let code = rendered[0]
            .spans
            .iter()
            .find(|span| span.content == "cargo test")
            .unwrap();
        assert_eq!(code.style.fg, Some(USER_TEXT));
        assert!(code.style.add_modifier.contains(Modifier::BOLD));

        let multiline = [Entry {
            label: "you",
            text: "first line\n\nsecond line",
        }];
        let rendered = lines(&multiline, false);
        assert_eq!(content(&rendered[0]), "› first line");
        assert_eq!(content(&rendered[1]), " ");
        assert_eq!(rendered[1].style.bg, Some(USER_BAND));
        assert_eq!(content(&rendered[2]), "  second line");

        let rich = [Entry {
            label: "user",
            text: "# Request\n- Keep **the list** and `code`.\n```rust\n    fn main() {}\n```",
        }];
        let rendered = lines(&rich, false);
        assert_eq!(content(&rendered[0]), "› Request");
        assert_eq!(content(&rendered[1]), "  - Keep the list and code.");
        assert_eq!(content(&rendered[2]), "  rust");
        assert_eq!(content(&rendered[3]), "  │     fn main() {}");
        assert!(rendered.iter().all(|line| line.style.bg == Some(USER_BAND)));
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
        assert_eq!(content(&rendered[0]), "› Check status.");
        assert_eq!(rendered[0].spans[0].style.fg, Some(accent()));
        let prompt_emphasis = rendered[0]
            .spans
            .iter()
            .find(|span| span.content == "status")
            .unwrap();
        assert_eq!(prompt_emphasis.style.fg, Some(USER_TEXT));
        assert!(prompt_emphasis.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(content(&rendered[2]), "• Status is ready.");
        assert_eq!(rendered[2].spans[0].style.fg, Some(accent()));
        let response_emphasis = rendered[2]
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
    fn inline_code_is_not_bold_accent() {
        let entries = [Entry {
            label: "assistant",
            text: "Edit `src/main.rs` now",
        }];
        let rendered = lines(&entries, false);
        let code = rendered[0]
            .spans
            .iter()
            .find(|span| span.content == "src/main.rs")
            .unwrap();
        assert_eq!(code.style.fg, Some(code_tone()));
        assert!(!code.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn errors_use_a_two_column_gutter_with_muted_advice() {
        let entries = [Entry {
            label: "error",
            text: "Stopped.\nSend a follow-up.",
        }];
        let rendered = lines(&entries, false);
        assert_eq!(rendered[0].spans[0].content, "! ");
        assert_eq!(rendered[1].spans[0].content, "  ");
        assert_eq!(rendered[1].spans[1].style.fg, Some(MUTED));
    }

    #[test]
    fn failed_check_gets_a_warning_marker_and_caps_output() {
        let body = (0..20)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!("cargo test: 1 failed\n{body}");
        let entries = [Entry {
            label: "check",
            text: &text,
        }];
        let rendered = lines(&entries, false);
        assert_eq!(rendered[0].spans[0].content, "✗ ");
        assert_eq!(rendered[0].spans[0].style.fg, Some(WARNING));
        assert_eq!(rendered.len(), 1 + 12 + 1);
        assert_eq!(content(&rendered[1]), "    │ line 0");
        assert_eq!(content(&rendered[13]), "    │ … +8 more lines");
        let ok = [Entry {
            label: "model",
            text: "Next message: x",
        }];
        let ok = lines(&ok, false);
        assert_eq!(content(&ok[0]), "• Model  Next message: x");
    }

    #[test]
    fn fences_are_indented_into_the_message_gutter() {
        let entries = [Entry {
            label: "assistant",
            text: "```rust\nfn a() {}\n```",
        }];
        let rendered = lines(&entries, false);
        assert_eq!(rendered[0].spans[0].content, "  ");
        assert_eq!(rendered[1].spans[0].content, "  ");
    }

    #[test]
    fn incomplete_fence_keeps_code_indentation() {
        let entries = [Entry {
            label: "assistant",
            text: "```rust\n    println!(\"still streaming\");",
        }];
        let lines = lines(&entries, false);
        assert_eq!(content(&lines[0]), "  rust");
        assert_eq!(lines[0].style.fg, Some(MUTED));
        assert!(!lines[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(content(&lines[1]), "  │     println!(\"still streaming\");");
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
        assert_eq!(content(&rendered[0]), "  rust");
        assert_eq!(rendered[0].style.fg, Some(MUTED));
        assert_eq!(content(&rendered[1]), "  │ let count = 2;");
        assert_eq!(rendered[1].spans[2].style.fg, Some(TEXT));
        assert_eq!(rendered.len(), 2, "the closing fence leaves no row");
    }

    #[test]
    fn diff_fences_color_patch_rows_and_keep_signs_visible() {
        let entries = [Entry {
            label: "assistant",
            text: "```diff\ndiff --git a/src/lib.rs b/src/lib.rs\nindex 123..456 100644\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,2 @@\n-old value\n+new value\n+++ counter\n same value\n```",
        }];
        let rendered = lines(&entries, false);
        assert_eq!(content(&rendered[0]), "  diff");
        assert_eq!(
            content(&rendered[1]),
            "  │ diff --git a/src/lib.rs b/src/lib.rs"
        );
        assert_eq!(content(&rendered[4]), "  │ +++ b/src/lib.rs");
        assert_eq!(content(&rendered[5]), "  │ @@ -1,2 +1,2 @@");
        assert_eq!(content(&rendered[6]), "  │ -old value");
        assert_eq!(content(&rendered[7]), "  │ +new value");
        assert_eq!(content(&rendered[8]), "  │ +++ counter");
        assert_eq!(content(&rendered[9]), "  │  same value");
        assert_eq!(rendered[1].spans[2].style.fg, Some(DIFF_BLUE));
        assert_eq!(rendered[4].spans[2].style.fg, Some(DIFF_BLUE));
        assert_eq!(rendered[5].spans[2].style.fg, Some(MUTED));
        assert_eq!(rendered[6].spans[2].style.fg, Some(DIFF_BLUE));
        assert_eq!(rendered[7].spans[2].style.fg, Some(DIFF_GREEN));
        assert_eq!(rendered[8].spans[2].style.fg, Some(DIFF_GREEN));
        assert_eq!(rendered[9].spans[2].style.fg, Some(MUTED));

        let plain = lines(&entries, true);
        assert_eq!(content(&plain[7]), "-old value");
        assert_eq!(content(&plain[8]), "+new value");
        assert!(
            plain
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| span.style.fg.is_none())
        );

        let patch_fence = [Entry {
            label: "assistant",
            text: "```PATCH\n@@ -1 +1 @@\n-old\n+new\n```",
        }];
        let rendered = lines(&patch_fence, false);
        assert_eq!(rendered[2].spans[2].style.fg, Some(DIFF_BLUE));
        assert_eq!(rendered[3].spans[2].style.fg, Some(DIFF_GREEN));
    }

    #[test]
    fn tool_diff_entries_render_unified_rows_and_other_code_stays_neutral() {
        let patch = [Entry {
            label: "diff",
            text: "--- a/config.toml\n+++ b/config.toml\n@@ -1 +1 @@\n-enabled = false\n+enabled = true",
        }];
        let rendered = lines(&patch, false);
        assert_eq!(content(&rendered[0]), "• Edited config.toml  +1 -1");
        assert_eq!(content(&rendered[1]), "  │ @@ -1 +1 @@");
        assert_eq!(content(&rendered[2]), "  │ -enabled = false");
        assert_eq!(content(&rendered[3]), "  │ +enabled = true");
        assert_eq!(rendered[0].spans[4].style.fg, Some(DIFF_GREEN));
        assert_eq!(rendered[0].spans[6].style.fg, Some(DIFF_BLUE));
        assert_eq!(rendered[2].spans[2].style.fg, Some(DIFF_BLUE));
        assert_eq!(rendered[3].spans[2].style.fg, Some(DIFF_GREEN));
        let plain = lines(&patch, true);
        assert_eq!(content(&plain[0]), "Patch");
        assert_eq!(content(&plain[1]), "--- a/config.toml");
        assert_eq!(content(&plain[2]), "+++ b/config.toml");
        assert_eq!(content(&plain[4]), "-enabled = false");
        assert_eq!(content(&plain[5]), "+enabled = true");
        assert!(
            plain
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| span.style.fg.is_none())
        );

        let multiple_files = [Entry {
            label: "diff",
            text: "--- a/first.rs\n+++ b/first.rs\n@@ -1 +1 @@\n-old\n+new\n--- a/second.rs\n+++ b/second.rs\n@@ -1 +1 @@\n-old again\n+new again",
        }];
        let rendered = lines(&multiple_files, false);
        assert_eq!(content(&rendered[0]), "• Edited first.rs  +1 -1");
        assert_eq!(content(&rendered[1]), "• Edited second.rs  +1 -1");
        assert_eq!(rendered[5].spans[2].style.fg, Some(MUTED));
        assert_eq!(rendered[7].spans[2].style.fg, Some(DIFF_GREEN));

        let created = [Entry {
            label: "diff",
            text: "--- /dev/null\n+++ b/new.rs\n@@ -0,0 +1,2 @@\n+fn main() {}\n+",
        }];
        let rendered = lines(&created, false);
        assert_eq!(content(&rendered[0]), "• Created new.rs  +2");
        assert_eq!(content(&rendered[1]), "  │ @@ -0,0 +1,2 @@");

        let worktree = [Entry {
            label: "worktree diff",
            text: "1 modified file\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n-old\n+new\nUntracked files:\nnotes/new.txt",
        }];
        let rendered = lines(&worktree, false);
        assert_eq!(content(&rendered[0]), "• Worktree diff");
        assert_eq!(content(&rendered[1]), "  │ 1 modified file");
        assert_eq!(content(&rendered[6]), "  │ +new");
        assert_eq!(content(&rendered[7]), "  │ Untracked files:");
        assert_eq!(content(&rendered[8]), "  │ notes/new.txt");
        assert_eq!(rendered[8].spans[2].style.fg, Some(MUTED));

        let source = [Entry {
            label: "assistant",
            text: "```rust\n+increment\n-remove\n```",
        }];
        let rendered = lines(&source, false);
        assert_eq!(content(&rendered[1]), "  │ +increment");
        assert_eq!(content(&rendered[2]), "  │ -remove");
        assert_eq!(rendered[1].spans[2].style.fg, Some(TEXT));
        assert_eq!(rendered[2].spans[2].style.fg, Some(TEXT));
    }

    #[test]
    fn long_local_diff_previews_show_both_sides_and_session_changes_stay_complete() {
        let patch_text = "diff --git a/src/main.rs b/src/main.rs\nindex 123..456 100644\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,10 +1,10 @@\n context one\n context two\n context three\n context four\n context five\n context six\n context seven\n context eight\n-before\n+after\n tail stays in the complete patch";
        let entries = [Entry {
            label: "diff",
            text: patch_text,
        }];

        let preview = lines(&entries, false);
        let preview_text = preview.iter().map(content).collect::<Vec<_>>();
        assert_eq!(preview_text[0], "• Edited src/main.rs");
        assert!(preview_text.iter().any(|line| line == "  │ -before"));
        assert!(preview_text.iter().any(|line| line == "  │ +after"));
        assert!(
            preview_text.iter().any(|line| line.starts_with("  │ … +")
                && line.ends_with(" more lines  /diff to review")),
            "{preview_text:?}"
        );
        assert!(!preview_text.iter().any(|line| line.contains("tail stays")));

        let complete = session_changes(&entries, false);
        let complete_text = complete.iter().map(content).collect::<Vec<_>>();
        assert!(
            complete_text
                .iter()
                .any(|line| line == "  │ --- a/src/main.rs")
        );
        assert!(
            complete_text
                .iter()
                .any(|line| line == "  │ +++ b/src/main.rs")
        );
        assert!(complete_text.iter().any(|line| line == "  │ -before"));
        assert!(complete_text.iter().any(|line| line == "  │ +after"));
        assert!(
            complete_text
                .iter()
                .any(|line| line == "  │  tail stays in the complete patch")
        );
        assert!(
            !complete_text
                .iter()
                .any(|line| line.contains("/diff to review"))
        );

        let worktree = [Entry {
            label: "worktree diff",
            text: "status summary\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+new\ncontext one\ncontext two\ncontext three\ncontext four\ncontext five\ncontext six\ncontext seven\ncontext eight\nUntracked files:\nnotes/new.txt",
        }];
        let worktree = lines(&worktree, false);
        let worktree_text = worktree.iter().map(content).collect::<Vec<_>>();
        assert!(worktree_text.iter().any(|line| line == "  │ context eight"));
        assert!(worktree_text.iter().any(|line| line == "  │ notes/new.txt"));
        assert!(
            !worktree_text
                .iter()
                .any(|line| line.contains("/diff to review"))
        );

        let no_changes = session_changes(&[], true);
        assert_eq!(
            content(&no_changes[0]),
            "No file edits recorded in this session."
        );
        assert!(
            no_changes[0]
                .spans
                .iter()
                .all(|span| span.style.fg.is_none())
        );

        let incomplete_patch = [Entry {
            label: "diff",
            text: "--- a/partial.rs\n+++ b/partial.rs\n@@ -1 +1,2 @@\n-old\n+new\n… source truncated",
        }];
        let incomplete = lines(&incomplete_patch, false);
        let incomplete_text = incomplete.iter().map(content).collect::<Vec<_>>();
        assert_eq!(incomplete_text[0], "• Patch");
        assert_eq!(incomplete_text[1], "  │ --- a/partial.rs");
        assert!(
            incomplete_text
                .iter()
                .any(|line| line == "  │ … source truncated")
        );
        assert!(!incomplete_text.iter().any(|line| line.contains("+1 -1")));

        let completed_edit = [
            Entry {
                label: "tool",
                text: "edit_file completed",
            },
            Entry {
                label: "diff",
                text: patch_text,
            },
        ];
        let rendered = lines(&completed_edit, false);
        assert!(
            !rendered
                .iter()
                .any(|line| content(line) == "• File edit  completed")
        );

        let edit_without_diff = [
            Entry {
                label: "tool",
                text: "edit_file completed",
            },
            Entry {
                label: "assistant",
                text: "Done.",
            },
        ];
        let rendered = lines(&edit_without_diff, false);
        assert!(
            rendered
                .iter()
                .any(|line| content(line) == "• File edit  completed")
        );

        let patch_completion = [
            Entry {
                label: "tool",
                text: "apply_patch completed",
            },
            Entry {
                label: "diff",
                text: patch_text,
            },
        ];
        let rendered = lines(&patch_completion, false);
        assert_eq!(content(&rendered[0]), "• Patch  completed");
        assert!(
            rendered
                .iter()
                .any(|line| content(line) == "• Edited src/main.rs")
        );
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

    #[test]
    fn shell_commands_read_as_ran_with_their_exit_status() {
        let entries = [
            Entry {
                label: "shell",
                text: "npm test\nexit 0",
            },
            Entry {
                label: "shell",
                text: "cargo build\nexit 101",
            },
            Entry {
                label: "tool",
                text: "bash failed",
            },
        ];
        let rendered = lines(&entries, false);
        assert_eq!(content(&rendered[0]), "• Ran npm test", "success is silent");
        assert_eq!(content(&rendered[1]), "✗ Ran cargo build");
        assert_eq!(rendered[1].spans[0].style.fg, Some(WARNING));
        assert_eq!(content(&rendered[2]), "  └ exit 101");
        assert_eq!(rendered[2].spans[2].style.fg, Some(WARNING));
        assert_eq!(content(&rendered[3]), "✗ Shell command  failed");
        assert_eq!(rendered.len(), 4, "consecutive tool rows stay compact");
    }

    #[test]
    fn resolved_approvals_are_one_row_not_the_whole_proposed_change() {
        let entries = [
            Entry {
                label: "approval",
                text: "Allowed once\ncomponents/theme-toggle.tsx",
            },
            Entry {
                label: "approval",
                text: "Denied\nrm -rf build",
            },
        ];
        let rendered = lines(&entries, false);
        assert_eq!(rendered.len(), 2, "consecutive decisions stay compact");
        assert_eq!(
            content(&rendered[0]),
            "✓ Allowed once  components/theme-toggle.tsx"
        );
        assert_eq!(content(&rendered[1]), "✗ Denied  rm -rf build");
        assert_eq!(rendered[1].spans[1].style.fg, Some(WARNING));
    }

    #[test]
    fn allowed_approvals_fold_into_the_action_they_allowed() {
        let entries = [
            Entry {
                label: "approval",
                text: "Allowed in this project\ncargo check",
            },
            Entry {
                label: "shell",
                text: "cargo check\nexit 0",
            },
            Entry {
                label: "approval",
                text: "Allowed once\nsrc/new.rs",
            },
            Entry {
                label: "tool",
                text: "write_file completed",
            },
            Entry {
                label: "diff",
                text: "--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1 @@\n+fn main() {}",
            },
            Entry {
                label: "approval",
                text: "Allowed for this session\nnpm test",
            },
        ];
        let rendered = lines(&entries, false)
            .iter()
            .map(content)
            .collect::<Vec<_>>();
        assert_eq!(
            rendered,
            [
                "• Ran cargo check",
                "  └ allowed in this project",
                "",
                "• Created src/new.rs  +1",
                "  │ @@ -0,0 +1 @@",
                "  │ +fn main() {}",
                "",
                // Still running: the decision shows until its action lands.
                "✓ Allowed for this session  npm test",
            ]
        );

        // An approval whose action left no row of its own keeps its row.
        let unfolded = [
            Entry {
                label: "approval",
                text: "Allowed once\nStart 2 helpers",
            },
            Entry {
                label: "assistant",
                text: "Helpers are running.",
            },
        ];
        let rendered = lines(&unfolded, false);
        assert_eq!(content(&rendered[0]), "✓ Allowed once  Start 2 helpers");
    }

    #[test]
    fn long_commands_are_cut_to_one_row_and_a_grant_is_noted_once() {
        let command = "git status --short && git log --oneline -5 && git diff --stat HEAD~1";
        let grant = "Allowed in this project\n";
        let entries = [
            Entry {
                label: "approval",
                text: &format!("{grant}{command}"),
            },
            Entry {
                label: "shell",
                text: &format!("{command}\nexit 0"),
            },
            Entry {
                label: "approval",
                text: &format!("{grant}ls"),
            },
            Entry {
                label: "shell",
                text: "ls\nexit 0",
            },
        ];
        let opts = LineOpts {
            plain: false,
            width: Some(30),
            pad_user: false,
        };
        let rendered = lines_with(&entries, opts)
            .iter()
            .map(content)
            .collect::<Vec<_>>();
        assert_eq!(rendered.len(), 3, "{rendered:?}");
        assert!(rendered[0].starts_with("• Ran git status"));
        assert!(rendered[0].ends_with('…'));
        assert!(rendered[0].chars().count() <= 30);
        assert_eq!(rendered[1], "  └ allowed in this project");
        assert_eq!(
            rendered[2], "• Ran ls",
            "the repeated grant is not noted again"
        );
    }

    #[test]
    fn plain_failed_commands_use_an_ascii_tree_row() {
        let entries = [Entry {
            label: "shell",
            text: "cargo test\nexit 101",
        }];
        let rendered = lines(&entries, true)
            .iter()
            .map(content)
            .collect::<Vec<_>>();
        assert_eq!(rendered, ["x Ran cargo test", "  `- exit 101"]);
        assert!(rendered.iter().all(|row| row.is_ascii()));
    }

    fn long_command() -> &'static str {
        "git status --short && git log --oneline -5 && git diff --stat HEAD~1 -- src/tui_view.rs src/tui_view/transcript.rs"
    }

    #[test]
    fn long_commands_never_exceed_their_width() {
        let text = format!("{}\nexit 0", long_command());
        let failing = format!("{}\nexit 101", long_command());
        let entries = [
            Entry {
                label: "shell",
                text: &text,
            },
            Entry {
                label: "shell",
                text: &failing,
            },
            Entry {
                label: "shell",
                text: "echo 日本語日本語日本語日本語日本語日本語日本語日本語\nexit 0",
            },
        ];
        for width in [11u16, 30, 60, 120] {
            for plain in [false, true] {
                let opts = LineOpts {
                    plain,
                    width: Some(width),
                    pad_user: false,
                };
                for line in lines_with(&entries, opts) {
                    if content(&line).contains("Ran") {
                        assert!(
                            line.width() <= usize::from(width),
                            "{width} {plain}: {}",
                            content(&line)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn plain_tool_and_diff_rows_are_ascii() {
        let patch = "diff --git a/src/main.rs b/src/main.rs\nindex 1..2 100644\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,10 +1,10 @@\n c1\n c2\n c3\n c4\n c5\n c6\n c7\n c8\n-before\n+after\n tail";
        let denied = "Denied\nrm -rf build";
        let grant = format!("Allowed in this project\n{}", long_command());
        let ran = format!("{}\nexit 2", long_command());
        let entries = [
            Entry {
                label: "approval",
                text: &grant,
            },
            Entry {
                label: "shell",
                text: &ran,
            },
            Entry {
                label: "approval",
                text: denied,
            },
            Entry {
                label: "tool",
                text: "read_file completed",
            },
            Entry {
                label: "diff",
                text: patch,
            },
        ];
        let opts = LineOpts {
            plain: true,
            width: Some(40),
            pad_user: false,
        };
        for line in lines_with(&entries, opts) {
            assert!(content(&line).is_ascii(), "{}", content(&line));
        }
    }

    #[test]
    fn a_failing_exit_gets_a_marker_and_a_tree_row_before_the_grant_note() {
        let entries = [
            Entry {
                label: "approval",
                text: "Allowed in this project\ncargo clippy",
            },
            Entry {
                label: "shell",
                text: "cargo clippy\nexit 101",
            },
            Entry {
                label: "approval",
                text: "Allowed in this project\ncargo test",
            },
            Entry {
                label: "shell",
                text: "cargo test\nexit 1",
            },
            Entry {
                label: "shell",
                text: "sleep 9\n",
            },
        ];
        let rendered = lines(&entries, false)
            .iter()
            .map(content)
            .collect::<Vec<_>>();
        assert_eq!(
            rendered,
            [
                "✗ Ran cargo clippy",
                "  └ exit 101",
                "  └ allowed in this project",
                "✗ Ran cargo test",
                "  └ exit 1",
                "• Ran sleep 9",
            ]
        );
    }

    #[test]
    fn a_denied_row_is_warning_with_a_muted_subject() {
        let entries = [Entry {
            label: "approval",
            text: "Denied\nrm -rf build",
        }];
        let rendered = lines(&entries, false);
        assert_eq!(rendered[0].spans[0].content, "✗ ");
        assert_eq!(rendered[0].spans[1].style.fg, Some(WARNING));
        assert_eq!(rendered[0].spans[2].style.fg, Some(MUTED));
    }

    #[test]
    fn long_patch_headings_hang_under_their_text_when_wrapped() {
        use ratatui::{Terminal, backend::TestBackend};
        let entries = [Entry {
            label: "diff",
            text: "--- a/src/some/very/long/directory/name/that/keeps/going/file.rs\n+++ b/src/some/very/long/directory/name/that/keeps/going/file.rs\n@@ -1 +1 @@\n-a\n+b",
        }];
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                draw_history(frame, area, &entries, false, None);
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let row = |y: u16| -> String { (0..40).map(|x| buffer[(x, y)].symbol()).collect() };
        let start = (0..10)
            .find(|y| row(*y).starts_with("• Edited"))
            .unwrap_or_else(|| panic!("no heading in {:?}", (0..10).map(row).collect::<Vec<_>>()));
        let wrapped = row(start + 1);
        assert!(
            wrapped.starts_with("  ") && !wrapped.starts_with("   "),
            "{wrapped:?}"
        );
        assert!(!wrapped.trim().is_empty());
    }
}
