//! Log viewer rendering, structured record formatting, and line selection gutter.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use super::ansi::{ansi_runs, match_ranges, push_highlighted, skip_columns, wrap_line};
use super::draw_border_scrollbar;
use crate::app::App;
use crate::theme;

/// Columns the selection markers take at the left of logs and documents.
pub(super) const SELECTION_GUTTER: usize = 2;

/// Prefix a row with its selection gutter. `mark` is `None` outside the
/// selection, `Some(true)` on the cursor's first row and `Some(false)` on the
/// other selected rows, which also take a background.
pub(super) fn selection_row(line: Line<'static>, mark: Option<bool>) -> Line<'static> {
    let (gutter, style) = match mark {
        None => ("  ", Style::default()),
        Some(true) => (
            "▶ ",
            Style::default()
                .fg(theme::lavender())
                .add_modifier(Modifier::BOLD),
        ),
        Some(false) => ("▌ ", Style::default().fg(theme::lavender())),
    };
    let mut line = line;
    line.spans.insert(0, Span::styled(gutter, style));
    if mark.is_some() {
        line = line.patch_style(Style::default().bg(theme::surface1()));
    }
    line
}

pub(super) fn visible_wrapped_rows(
    lines: Vec<Line<'static>>,
    width: usize,
    row_offset: usize,
    height: usize,
) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .flat_map(|line| wrap_line(line, width))
        .skip(row_offset)
        .take(height)
        .collect()
}

/// Logs view with optional substring filter + match highlighting.
///
/// The layout is computed here, not by ratatui: per-line wrapped heights come
/// from [`wrapped_height`] and the visible rows are cut by [`wrap_line`] —
/// the *same* greedy fill — so the scroll math and the pixels can never
/// disagree (ratatui's `Wrap` word-wraps and counts ANSI escape bytes, which
/// made the follow anchor drift). Only the viewport slice is styled and
/// rendered, so a 100k-line paused buffer costs a row-count walk per frame,
/// not a full restyle; and the display-row offset is a `usize`, immune to the
/// `u16` ceiling of `Paragraph::scroll`.
pub(super) fn draw_logs(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    // Fullscreen drops the borders (side glyphs would end up in every
    // terminal-selection copy); the title still takes the top row.
    let fullscreen = app.logs.fullscreen;
    let (inner_w, inner_h) = if fullscreen {
        (
            area.width.max(1) as usize,
            area.height.saturating_sub(1) as usize,
        )
    } else {
        (
            area.width.saturating_sub(2).max(1) as usize,
            area.height.saturating_sub(2) as usize,
        )
    };

    let filter = app.logs.filter.clone();
    let active = !filter.is_empty();
    let bad_regex = app.logs.matcher.is_error();
    // Highlight matches only for a plain substring filter — not inverse (`!…`,
    // which hides matches) or regex (`/…/`, whose spans we don't track).
    let is_plain = active
        && !filter.starts_with('!')
        && !(filter.len() >= 2 && filter.starts_with('/') && filter.ends_with('/'));
    let highlight = if is_plain { filter.as_str() } else { "" };

    // A line selection takes a gutter column for its markers.
    let selecting = app.logs.selecting();
    let content_w = if selecting {
        inner_w.saturating_sub(SELECTION_GUTTER).max(1)
    } else {
        inner_w
    };

    // Which lines pass the filter, and where each starts in display rows.
    // Maintained incrementally across frames (see `LogIndex`) rather than
    // rebuilt: the buffer runs to 100k lines while paused, and the viewport
    // shows ~40.
    let wrap = app.logs.wrap;
    let wrap_width = if wrap { content_w } else { 0 };
    let total_rows = app.logs.refresh_index(wrap_width).total_rows();

    // Record viewport geometry (display rows) so key handlers clamp the scroll
    // in the same units, and the message handler can convert trimmed lines
    // into rows when shifting a paused anchor.
    app.logs.viewport_rows = total_rows;
    app.logs.viewport_h = inner_h;
    app.logs.last_wrap_width = wrap_width;
    app.logs.reveal_selection();

    // Deepest offset pins the last full page to the viewport bottom; that same
    // value is where `follow` anchors, so pausing freezes exactly in place.
    let max_scroll = total_rows.saturating_sub(inner_h);
    let scroll = if app.logs.follow {
        max_scroll
    } else {
        app.logs.view.scroll.min(max_scroll)
    };
    // While following, remember the bottom-anchored position so that turning
    // autoscroll off freezes exactly here instead of jumping to a stale offset.
    if app.logs.follow {
        app.logs.view.scroll = scroll;
    }

    // Style + wrap only the lines that intersect [scroll, scroll + inner_h).
    // The first one is found by binary search over the index's cumulative row
    // ends, not by walking the buffer from the top.
    let mut rows: Vec<Line> = Vec::with_capacity(inner_h);
    let mut marks: Vec<Option<bool>> = Vec::with_capacity(inner_h);
    {
        let index = app.logs.index();
        let first = index.first_at_row(scroll);
        for i in first..index.shown_len() {
            let row = index.start_row(i);
            if row >= scroll + inner_h {
                break;
            }
            let Some(buf_idx) = index.line_at(i) else {
                rows.push(Line::styled("-".repeat(content_w), theme::dim()));
                marks.push(None);
                continue;
            };
            let selected = app.logs.line_selected(buf_idx);
            let l = app.logs.display_line(buf_idx);
            let severity = app.logs.record_severity(buf_idx);
            let record = app.logs.record_parts(buf_idx).zip(severity);
            let mut offset = 0;
            for part in l.split('\n') {
                if row + offset >= scroll + inner_h {
                    break;
                }
                let line = match record {
                    Some(((body, parts), severity)) if part.len() == l.len() => {
                        render_record_line(part, body, parts, highlight, severity)
                    }
                    _ => render_log_line_in(
                        part,
                        highlight,
                        severity.map_or_else(|| log_level_color(part), severity_color),
                    ),
                };
                let parts = if wrap {
                    wrap_line(line, content_w)
                } else {
                    vec![line]
                };
                for sub in parts {
                    let r = row + offset;
                    if r >= scroll && r < scroll + inner_h {
                        rows.push(sub);
                        marks.push(selected.map(|cursor| cursor && offset == 0));
                    }
                    offset += 1;
                }
            }
        }
    }

    let flags = format!(
        "{}{}{}{}{}{}{}",
        match app.logs.json {
            crate::app::JsonView::Raw => "",
            crate::app::JsonView::Record => " record",
            crate::app::JsonView::Pretty => " JSON",
        },
        if app.logs.warnings_only {
            " [warn/error]"
        } else {
            ""
        },
        if app.logs.stopped {
            " ⏹stopped"
        } else if app.logs.follow {
            " ▶follow"
        } else {
            " ⏸paused"
        },
        if app.logs.wrap { " wrap" } else { "" },
        if app.logs.timestamps { " ts" } else { "" },
        if selecting {
            format!(" ▌{} selected", app.logs.selected_lines())
        } else {
            String::new()
        },
        // Provider views manage the window in their own title suffix.
        match app.logs.anchor_label() {
            Some(l) if !app.provider_logs_active() => format!(" ⏱{l}"),
            _ => String::new(),
        },
    );
    let title = if bad_regex {
        format!(
            " {} · /{} [invalid regex]{} ",
            app.logs.view.title, filter, flags
        )
    } else if active {
        format!(
            " {} · /{} [{}]{} ",
            app.logs.view.title,
            filter,
            app.logs.index().matched_lines(),
            flags
        )
    } else {
        format!(" {}{} ", app.logs.view.title, flags)
    };

    // The rows are already the exact viewport slice, so ratatui never wraps
    // them (and can't disagree with the math above). The sideways offset is
    // applied by cutting columns off each row, since `Paragraph::scroll` takes
    // a `u16` and would cap how far a very long line can be scrolled.
    let widest = rows.iter().map(Line::width).max().unwrap_or(0);
    app.logs.max_hscroll = if wrap {
        0
    } else {
        widest.saturating_sub(content_w)
    };
    let hscroll = app.logs.view.hscroll.min(app.logs.max_hscroll);
    app.logs.view.hscroll = hscroll;
    if hscroll > 0 {
        rows = rows
            .into_iter()
            .map(|line| skip_columns(line, hscroll))
            .collect();
    }
    if selecting {
        rows = rows
            .into_iter()
            .zip(marks)
            .map(|(line, mark)| selection_row(line, mark))
            .collect();
    }
    let block = if fullscreen {
        // Borderless: `Block::inner` still reserves one row for the top title,
        // matching the fullscreen `inner_h` above.
        Block::default().title(Span::styled(title, theme::title()))
    } else {
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme::green()))
            .title(Span::styled(title, theme::title()))
    };
    frame.render_widget(Paragraph::new(rows).block(block), area);
    if !fullscreen {
        draw_border_scrollbar(
            frame,
            show_scrollbars,
            area,
            scroll,
            max_scroll,
            inner_h,
            false,
        );
        draw_border_scrollbar(
            frame,
            show_scrollbars,
            area,
            hscroll,
            app.logs.max_hscroll,
            content_w,
            true,
        );
    }
}

/// Render a log line: parse ANSI escapes first so control sequences never leak
/// into or split prefixes, then style an unstyled leading `[source]` prefix
/// (pod/container/component) in its own stable color and an optional leading
/// RFC3339 timestamp dimmed (k9s style), followed by the styled body with
/// search matches highlighted on top.
pub(super) fn render_log_line_in(line: &str, needle: &str, base: Color) -> Line<'static> {
    let mut runs = ansi_runs(line);
    let mut spans: Vec<Span<'static>> = Vec::new();

    if let Some(first) = runs.first()
        && first.color.is_none()
        && !first.bold
    {
        let next_starts_ws = runs
            .get(1)
            .is_none_or(|next| next.text.starts_with(' ') || next.text.starts_with('\t'));
        let mut start = 0usize;

        // 1. Source prefix in its per-source color (bold).
        if let Some((end, color)) = source_prefix(&first.text[start..]) {
            spans.push(Span::styled(
                first.text[start..start + end].to_string(),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ));
            start += end;
        }

        // 2. Leading timestamp (from `--timestamps`) dimmed, like k9s.
        if let Some(len) = leading_timestamp(&first.text[start..])
            && (start + len < first.text.len() || next_starts_ws)
        {
            spans.push(Span::styled(
                first.text[start..start + len].to_string(),
                theme::dim(),
            ));
            start += len;
        }

        if start > 0 {
            runs[0].text.drain(..start);
        }
    }

    // 3. Message body: honor embedded ANSI colors (from the source app),
    //    falling back to the severity color, with search matches on top.
    for run in runs {
        if run.text.is_empty() {
            continue;
        }
        let mut style = Style::default().fg(run.color.unwrap_or(base));
        if run.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        push_highlighted(&mut spans, &run.text, needle, style);
    }
    Line::from(spans)
}

/// A record view row: the source and timestamp prefixes as on raw lines, then
/// each part of the record in its kind's style. WARN and ERROR rows tint the
/// message, logger and values; the structure (time, keys, separator) stays
/// dim. Search matches are highlighted across part boundaries, so `n=3`
/// matches a key and its value.
pub(super) fn render_record_line(
    line: &str,
    body: usize,
    parts: &[crate::app::RecordSpan],
    needle: &str,
    severity: crate::logfilter::Severity,
) -> Line<'static> {
    use crate::app::RecordPart;
    let mut styled = Vec::with_capacity(parts.len() + 2);
    let prefix = &line[..body.min(line.len())];
    let mut start = 0;
    if let Some((end, color)) = source_prefix(prefix) {
        styled.push((
            0..end,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
        start = end;
    }
    if let Some(len) = leading_timestamp(&prefix[start..]) {
        styled.push((start..start + len, theme::dim()));
    }
    let tint = match severity {
        crate::logfilter::Severity::Error => Some(theme::red()),
        crate::logfilter::Severity::Warning => Some(theme::peach()),
        _ => None,
    };
    let fg = |color: Color| Style::default().fg(tint.unwrap_or(color));
    for (range, kind) in parts {
        let range = body + range.start..body + range.end;
        let Some(text) = line.get(range.clone()) else {
            continue;
        };
        let style = match kind {
            RecordPart::Time | RecordPart::Separator | RecordPart::Key | RecordPart::Null => {
                theme::dim()
            }
            RecordPart::Level => record_level_style(text),
            RecordPart::Logger => fg(theme::teal()),
            RecordPart::Message => fg(theme::text()).add_modifier(Modifier::BOLD),
            RecordPart::Text | RecordPart::Json => fg(theme::text()),
            RecordPart::Quoted => fg(theme::green()),
            RecordPart::Number => fg(theme::peach()),
            RecordPart::Bool => fg(theme::mauve()),
        };
        styled.push((range, style));
    }
    Line::from(styled_spans(line, &styled, needle))
}

/// The level token in its own color: ERROR red, WARN peach, INFO green, DEBUG
/// blue and TRACE dim.
fn record_level_style(level: &str) -> Style {
    let level = level.to_ascii_lowercase();
    let color = match crate::logfilter::parse_level(&level) {
        crate::logfilter::Severity::Error => theme::red(),
        crate::logfilter::Severity::Warning => theme::peach(),
        crate::logfilter::Severity::Debug if level.starts_with("trace") => theme::overlay1(),
        crate::logfilter::Severity::Debug => theme::blue(),
        crate::logfilter::Severity::Other if level.starts_with("info") => theme::green(),
        crate::logfilter::Severity::Other => theme::text(),
    };
    Style::default().fg(color).add_modifier(Modifier::BOLD)
}

/// Spans for `text` from sorted, non-overlapping styled byte ranges; the gaps
/// between them use the default text color. Case-insensitive matches of
/// `needle` are highlighted on top, even where they cross a range boundary.
fn styled_spans(
    text: &str,
    styled: &[(std::ops::Range<usize>, Style)],
    needle: &str,
) -> Vec<Span<'static>> {
    let plain = Style::default().fg(theme::text());
    let mut runs = Vec::with_capacity(styled.len() * 2 + 1);
    let mut at = 0;
    for (range, style) in styled {
        if range.start < at || range.end > text.len() {
            continue;
        }
        if range.start > at {
            runs.push((at..range.start, plain));
        }
        runs.push((range.clone(), *style));
        at = range.end;
    }
    if at < text.len() {
        runs.push((at..text.len(), plain));
    }
    let matches = match_ranges(text, needle);
    let hl = Style::default()
        .bg(theme::yellow())
        .fg(theme::crust())
        .add_modifier(Modifier::BOLD);
    let mut spans = Vec::with_capacity(runs.len() + matches.len() * 2);
    let mut matches = matches.into_iter().peekable();
    for (range, style) in runs {
        let mut at = range.start;
        while at < range.end {
            while matches.next_if(|m| m.end <= at).is_some() {}
            let (end, style) = match matches.peek() {
                Some(m) if m.start <= at => (m.end.min(range.end), hl),
                Some(m) => (m.start.min(range.end), style),
                None => (range.end, style),
            };
            spans.push(Span::styled(text[at..end].to_string(), style));
            at = end;
        }
    }
    spans
}

#[cfg(test)]
pub(super) fn render_log_line(line: &str, needle: &str) -> Line<'static> {
    render_log_line_in(line, needle, log_level_color(line))
}

/// Length of a leading RFC3339 timestamp (`2026-06-30T12:52:20.876Z`,
/// `…+02:00`) **only** when it's terminated by whitespace or end-of-line — so a
/// timestamp glued to the message (`…216Zinfo`) is left alone. Hand-rolled to
/// avoid pulling in a regex dependency.
pub(super) fn leading_timestamp(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let digit = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
    let at = |i: usize, c: u8| b.get(i) == Some(&c);
    // YYYY-MM-DD(T| )HH:MM:SS
    let shape = digit(0)
        && digit(1)
        && digit(2)
        && digit(3)
        && at(4, b'-')
        && digit(5)
        && digit(6)
        && at(7, b'-')
        && digit(8)
        && digit(9)
        && (at(10, b'T') || at(10, b' '))
        && digit(11)
        && digit(12)
        && at(13, b':')
        && digit(14)
        && digit(15)
        && at(16, b':')
        && digit(17)
        && digit(18);
    if !shape {
        return None;
    }
    let mut i = 19;
    if at(i, b'.') {
        i += 1;
        while digit(i) {
            i += 1;
        }
    }
    if at(i, b'Z') || at(i, b'z') {
        i += 1;
    } else if (at(i, b'+') || at(i, b'-'))
        && digit(i + 1)
        && digit(i + 2)
        && at(i + 3, b':')
        && digit(i + 4)
        && digit(i + 5)
    {
        i += 6;
    }
    // Require a whitespace/EOL boundary so glued "…Zinfo" isn't treated as a ts.
    match b.get(i) {
        None => Some(i),
        Some(&c) if c == b' ' || c == b'\t' => Some(i),
        _ => None,
    }
}

/// Detect a leading `[label]` source prefix; returns its byte length (including
/// a trailing space, if any) and a stable color for that label.
pub(super) fn source_prefix(line: &str) -> Option<(usize, Color)> {
    let rest = line.strip_prefix('[')?;
    let close = rest.find(']')?;
    let label = &rest[..close];
    if label.is_empty() {
        return None;
    }
    // `[` + label + `]` = close + 2 bytes; consume a following space too.
    let mut end = close + 2;
    if line[end..].starts_with(' ') {
        end += 1;
    }
    Some((end, source_color(label)))
}

/// Stable color for a source label (FNV-1a hash into a palette). Excludes the
/// severity colors (red/peach) and the search-highlight yellow so a prefix is
/// never mistaken for a level.
pub(super) fn source_color(label: &str) -> Color {
    // One palette snapshot, not ten accessor calls: this runs per prefixed
    // log line, and nine of the ten swatches are discarded every time.
    let p = theme::snapshot();
    let palette: [Color; 10] = [
        p.mauve,
        p.blue,
        p.green,
        p.teal,
        p.pink,
        p.sapphire,
        p.lavender,
        p.flamingo,
        p.sky,
        p.rosewater,
    ];
    let mut h: u32 = 0x811c_9dc5;
    for b in label.bytes() {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    palette[(h as usize) % palette.len()]
}

pub(super) fn log_level_color(line: &str) -> Color {
    severity_color(crate::logfilter::severity(line))
}

pub(super) fn severity_color(severity: crate::logfilter::Severity) -> Color {
    match severity {
        crate::logfilter::Severity::Error => theme::red(),
        crate::logfilter::Severity::Warning => theme::peach(),
        crate::logfilter::Severity::Debug => theme::overlay1(),
        crate::logfilter::Severity::Other => theme::text(),
    }
}
