use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::{MUTED, View, fit_label, foreground, oneline, strong, workspace_label};

/// Build the compact model, effort, workspace, and optional session/team context.
pub(super) fn identity(view: &View<'_>, width: usize, plain: bool) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    let separator = if width < 36 {
        " "
    } else if plain {
        " | "
    } else {
        " · "
    };
    let separator_width = Span::raw(separator).width();
    // The permission mode leads the row below the composer, where Shift+Tab
    // changes it. It yields first when the row is too narrow for the model.
    let elevated = matches!(
        view.permission_mode,
        crate::permissions::Mode::Yolo | crate::permissions::Mode::BypassPermissions
    );
    let mode = view.permission_mode.label();
    let mode_width = Span::raw(mode).width() + separator_width;
    let show_mode = width >= 16 + mode_width;
    let full_width = width;
    let width = if show_mode { width - mode_width } else { width };
    let effort = oneline(view.effort);
    let effort_width = Span::raw(effort.as_str()).width();
    let path_floor = if effort.is_empty() { 0 } else { 3 };
    let model_budget = width.saturating_sub(
        effort_width
            + if effort.is_empty() {
                0
            } else {
                separator_width
            }
            + if path_floor == 0 {
                0
            } else {
                separator_width + path_floor
            },
    );
    let model = fit_label(&oneline(view.model), model_budget, plain);
    let mut spans = Vec::with_capacity(9);
    let mut used = 0;
    if show_mode {
        push_piece(
            &mut spans,
            &mut used,
            mode,
            full_width,
            separator,
            if elevated {
                strong(super::WARNING, plain)
            } else {
                strong(super::accent(), plain)
            },
            plain,
        );
    }
    let width = full_width;
    push_piece(
        &mut spans,
        &mut used,
        &model,
        width,
        separator,
        strong(super::TEXT, plain),
        plain,
    );
    push_piece(
        &mut spans,
        &mut used,
        &effort,
        width,
        separator,
        foreground(MUTED, plain),
        plain,
    );
    if let Some(next) = view.next_route {
        // Never cut the pending route mid-word: show it whole, then the model
        // alone, otherwise drop it.
        let arrow = if plain { "next ->" } else { "next →" };
        let full = oneline(next);
        let model_only = full.split(" · ").next().unwrap_or(&full).to_owned();
        let room = width.saturating_sub(used + separator_width);
        let fits = |text: &str| arrow.len() + 1 + Span::raw(text).width() <= room;
        let route = [full, model_only].into_iter().find(|text| fits(text));
        if let Some(route) = route {
            push_piece(
                &mut spans,
                &mut used,
                &format!("{arrow} {route}"),
                width,
                separator,
                foreground(MUTED, plain),
                plain,
            );
        }
    }

    let path_width = width.saturating_sub(used + if used == 0 { 0 } else { separator_width });
    // The path is the first thing to go when the row is tight: it only shows
    // whole (the project name is already in the header).
    let full = workspace_label(view.workspace, u16::MAX, plain);
    let path = if Span::raw(full.as_str()).width() <= path_width {
        full
    } else {
        String::new()
    };
    push_piece(
        &mut spans,
        &mut used,
        &path,
        width,
        separator,
        foreground(MUTED, plain),
        plain,
    );

    if let Some(attempt) = view.attempt {
        push_piece(
            &mut spans,
            &mut used,
            &format!("A{attempt}"),
            width,
            separator,
            foreground(MUTED, plain),
            plain,
        );
    } else if !view.session.is_empty() {
        let room = width.saturating_sub(used + if used == 0 { 0 } else { separator_width });
        let session = fit_label(&oneline(view.session), room, plain);
        push_piece(
            &mut spans,
            &mut used,
            &session,
            width,
            separator,
            foreground(MUTED, plain),
            plain,
        );
    }
    Line::from(spans)
}

fn push_piece(
    spans: &mut Vec<Span<'static>>,
    used: &mut usize,
    text: &str,
    width: usize,
    separator: &'static str,
    style: Style,
    plain: bool,
) {
    if text.is_empty() {
        return;
    }
    let gap = if *used == 0 {
        0
    } else {
        Span::raw(separator).width()
    };
    let text_width = Span::raw(text).width();
    if used.saturating_add(gap).saturating_add(text_width) > width {
        return;
    }
    if gap > 0 {
        spans.push(Span::styled(separator, foreground(MUTED, plain)));
        *used += gap;
    }
    spans.push(Span::styled(text.to_owned(), style));
    *used += text_width;
}

/// Compact token count shared by the footer and the model picker, e.g. `32k`,
/// `28.5k`, `1M`. Binary sizes (multiples of 1024 that are not round decimal
/// sizes) use binary units, so a 32768-token window reads as `32k` everywhere.
pub(crate) fn compact_tokens(tokens: u64) -> String {
    let base = if tokens.is_multiple_of(1024) && !tokens.is_multiple_of(1000) {
        1024
    } else {
        1000
    };
    let scaled = |unit: u64, suffix: &str| {
        let whole = tokens / unit;
        let tenths = (tokens % unit * 10 + unit / 2) / unit;
        if whole >= 100 || tenths == 0 {
            format!("{whole}{suffix}")
        } else if tenths >= 10 {
            format!("{}{suffix}", whole + 1)
        } else {
            format!("{whole}.{tenths}{suffix}")
        }
    };
    if tokens >= base * base {
        scaled(base * base, "M")
    } else if tokens >= base {
        scaled(base, "k")
    } else {
        tokens.to_string()
    }
}

/// Reserve the trailing edge for measurements so optional shortcut hints drop out first.
pub(super) fn draw_metrics(
    frame: &mut ratatui::Frame<'_>,
    area: ratatui::layout::Rect,
    view: &View<'_>,
) -> ratatui::layout::Rect {
    use ratatui::layout::Rect;
    if area.width < 46 || (view.metrics.is_none() && area.width < 96) {
        return area;
    }
    let missing = if view.plain { "-" } else { "—" };
    let count = view.metrics.and_then(|m| m.context_tokens);
    let mut ctx = count.map_or_else(|| missing.into(), compact_tokens);
    if area.width >= 78
        && let (Some(count), Some(capacity)) = (count, view.context_window.filter(|v| *v > 0))
    {
        let percent = (u128::from(count) * 100 + u128::from(capacity) / 2) / u128::from(capacity);
        let percent = if count > 0 && percent == 0 {
            "<1%".into()
        } else {
            format!("{percent}%")
        };
        ctx = format!("{ctx}/{} {percent}", compact_tokens(capacity));
    }
    let rate = view
        .metrics
        .and_then(|m| {
            let v = m
                .generation_tokens_per_second
                .filter(|v| v.is_finite() && *v > 0.0)?;
            let prefix = if m.generation_speed_approximate {
                "~"
            } else {
                ""
            };
            Some(format!("{prefix}{v:.1}"))
        })
        .unwrap_or_else(|| missing.to_owned());
    let mut pieces = vec![
        Span::styled("ctx ", foreground(MUTED, view.plain)),
        Span::styled(ctx, foreground(super::TEXT, view.plain)),
    ];
    // Speed is the first measurement to go on a narrow row.
    if area.width >= 64 {
        pieces.extend([
            Span::styled(
                if view.plain { " | " } else { " · " },
                foreground(MUTED, view.plain),
            ),
            Span::styled(rate, foreground(MUTED, view.plain)),
            Span::styled(" tok/s", foreground(MUTED, view.plain)),
        ]);
    }
    let line = Line::from(pieces);
    let width = line.width().min(usize::from(area.width)) as u16;
    if area.width.saturating_sub(width) < 21 {
        return area;
    }
    frame.render_widget(line, Rect::new(area.right() - width, area.y, width, 1));
    Rect {
        width: area.width - width - 2,
        ..area
    }
}
