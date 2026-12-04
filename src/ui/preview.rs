//! Live preview split pane rendered alongside the main resource table.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::ansi::strip_ansi_if_present;
use super::document::highlight_yaml;
use super::draw_border_scrollbar;
use super::logs::visible_wrapped_rows;
use super::table::draw_table;
use crate::app::App;
use crate::app::preview::PreviewBody;
use crate::config::{PREVIEW_PERCENT_MAX, PREVIEW_PERCENT_MIN, PreviewLayout, PreviewMode};
use crate::explain::Level;
use crate::text::ellipsize;
use crate::theme;

/// Render the resource table, splitting the area with the live preview pane
/// when preview is enabled and the terminal meets `min_width`.
pub(super) fn draw_table_with_preview(frame: &mut Frame, app: &mut App, area: Rect) {
    let visible = app.sync_preview_visibility(frame.area().width);
    let geometry_ok = match app.preview.layout {
        PreviewLayout::Right => area.width >= 20 && area.height >= 4,
        PreviewLayout::Bottom => area.width >= 20 && area.height >= 8,
    };
    if !visible || !geometry_ok {
        app.record_preview_hit(None);
        draw_table(frame, app, area);
        return;
    }

    let preview_pct = app
        .preview
        .percent
        .clamp(PREVIEW_PERCENT_MIN, PREVIEW_PERCENT_MAX);
    let table_pct = 100u16.saturating_sub(preview_pct);
    let direction = match app.preview.layout {
        PreviewLayout::Right => Direction::Horizontal,
        PreviewLayout::Bottom => Direction::Vertical,
    };
    let panes = Layout::default()
        .direction(direction)
        .constraints([
            Constraint::Percentage(table_pct),
            Constraint::Percentage(preview_pct),
        ])
        .split(area);

    draw_table(frame, app, panes[0]);
    app.record_preview_hit(Some(panes[1]));
    draw_preview(frame, app, panes[1]);
}

fn preview_accent(mode: PreviewMode) -> Color {
    match mode {
        PreviewMode::Yaml | PreviewMode::Describe => theme::sky(),
        PreviewMode::Events => theme::peach(),
        PreviewMode::Explain => theme::mauve(),
    }
}

fn explain_level_style(level: Level) -> Style {
    match level {
        Level::Heading => Style::default()
            .fg(theme::yellow())
            .add_modifier(Modifier::BOLD),
        Level::Info => Style::default().fg(theme::text()),
        Level::Good => Style::default().fg(theme::green()),
        Level::Warn => Style::default().fg(theme::peach()),
        Level::Critical => Style::default().fg(theme::red()),
        Level::Evidence => Style::default().fg(theme::subtext0()),
    }
}

fn preview_title(app: &App, total_rows: usize, max_width: usize) -> Line<'static> {
    let mode_badge = format!("[{}]", app.preview.mode.label());
    let status = if app.preview.loading {
        " loading…".to_string()
    } else if total_rows > 0
        && !matches!(
            app.preview.body,
            PreviewBody::Empty(_) | PreviewBody::Loading(_)
        )
    {
        let current = app.preview.doc.scroll.saturating_add(1).min(total_rows);
        format!(" {current}/{total_rows}")
    } else {
        String::new()
    };

    let suffix_width = 1 + mode_badge.width() + status.width() + 1;
    let raw_name = if app.preview.target_name.is_empty() {
        "Preview"
    } else {
        app.preview.target_name.as_str()
    };
    let name_budget = max_width.saturating_sub(suffix_width + 1);
    let name = if name_budget == 0 {
        String::new()
    } else {
        ellipsize(raw_name, name_budget)
    };

    let accent = preview_accent(app.preview.mode);
    let mut spans = Vec::with_capacity(4);
    if !name.is_empty() {
        spans.push(Span::styled(format!(" {name} "), theme::title()));
    } else {
        spans.push(Span::raw(" "));
    }
    spans.push(Span::styled(
        mode_badge,
        Style::default().fg(accent).add_modifier(Modifier::BOLD),
    ));
    if !status.is_empty() {
        spans.push(Span::styled(status, theme::dim()));
    }
    spans.push(Span::raw(" "));
    Line::from(spans)
}

fn draw_preview(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let inner_w = usize::from(area.width.saturating_sub(2)).max(1);
    let inner_h = usize::from(area.height.saturating_sub(2)).max(1);
    app.preview.doc.wrap = true;
    app.preview.doc.set_viewport(inner_w, inner_h);

    let (start, end, row_offset) = app.preview.doc.visible_source_window();
    let styled: Vec<Line<'static>> = app
        .preview
        .doc
        .lines
        .iter()
        .enumerate()
        .skip(start)
        .take(end.saturating_sub(start))
        .map(|(i, raw)| {
            let clean = strip_ansi_if_present(raw);
            match &app.preview.body {
                PreviewBody::Yaml | PreviewBody::Describe => Line::from(highlight_yaml(&clean)),
                PreviewBody::Events(normals) => {
                    let style = if i == 0 || clean.starts_with('(') {
                        theme::dim()
                    } else if clean.starts_with("error:") {
                        Style::default().fg(theme::red())
                    } else if normals.get(i) == Some(&false) {
                        Style::default().fg(theme::peach())
                    } else {
                        Style::default().fg(theme::text())
                    };
                    Line::from(Span::styled(clean.into_owned(), style))
                }
                PreviewBody::Explain(levels) => {
                    let style = levels
                        .get(i)
                        .copied()
                        .map(explain_level_style)
                        .unwrap_or_else(|| Style::default().fg(theme::text()));
                    Line::from(Span::styled(clean.into_owned(), style))
                }
                PreviewBody::Empty(_) | PreviewBody::Loading(_) => {
                    Line::from(Span::styled(clean.into_owned(), theme::dim()))
                }
            }
        })
        .collect();

    let rows = visible_wrapped_rows(styled, inner_w, row_offset, inner_h);
    let (total_rows, _) = app.preview.doc.scroll_dimensions();
    let max_scroll = total_rows.saturating_sub(inner_h);
    let title = preview_title(app, total_rows, usize::from(area.width.saturating_sub(2)));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(preview_accent(app.preview.mode)))
        .title(title);

    frame.render_widget(Paragraph::new(rows).block(block), area);
    draw_border_scrollbar(
        frame,
        show_scrollbars,
        area,
        app.preview.doc.scroll,
        max_scroll,
        inner_h,
        false,
    );
}
