use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::ansi::render_line_slice;
use super::draw_border_scrollbar;
use super::popups::util_color;
use crate::app::App;
use crate::{columns, theme};

pub(super) struct RenderCell<'a> {
    content: Text<'a>,
    style: Style,
}

impl<'a, T: Into<Text<'a>>> From<T> for RenderCell<'a> {
    fn from(content: T) -> Self {
        Self {
            content: content.into(),
            style: Style::default(),
        }
    }
}

impl RenderCell<'_> {
    pub(super) fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }

    #[cfg(test)]
    pub(super) fn render(
        &self,
        area: Rect,
        buf: &mut ratatui::buffer::Buffer,
        row: Style,
        selected: Option<Style>,
    ) {
        self.render_slice(usize::from(area.width), 0, area, buf, row, selected);
    }

    pub(super) fn render_slice(
        &self,
        col_width: usize,
        source_start: usize,
        dst: Rect,
        buf: &mut ratatui::buffer::Buffer,
        row: Style,
        selected: Option<Style>,
    ) {
        let dst = dst.intersection(buf.area);
        if dst.is_empty() {
            return;
        }
        let dst = Rect { height: 1, ..dst };
        buf.set_style(dst, row);
        buf.set_style(dst, self.style);
        buf.set_style(dst, self.content.style);

        if let Some(line) = self.content.lines.first() {
            let alignment = line.alignment.or(self.content.alignment);
            let positioning = match alignment {
                Some(Alignment::Center | Alignment::Right) => {
                    let line_width = line.width();
                    if line_width == 0 {
                        None
                    } else if line_width <= col_width {
                        let indent = match alignment {
                            Some(Alignment::Center) => (col_width - line_width) / 2,
                            Some(Alignment::Right) => col_width - line_width,
                            _ => 0,
                        };
                        Some((indent, 0))
                    } else {
                        let skip = match alignment {
                            Some(Alignment::Center) => (line_width - col_width) / 2,
                            Some(Alignment::Right) => line_width - col_width,
                            _ => 0,
                        };
                        Some((0, skip))
                    }
                }
                Some(Alignment::Left) | None => line
                    .spans
                    .iter()
                    .any(|s| s.content.graphemes(true).any(|g| g.width() > 0))
                    .then_some((0, 0)),
            };
            if let Some((virtual_indent, line_skip)) = positioning {
                buf.set_style(dst, line.style);
                let source_end = source_start
                    .saturating_add(usize::from(dst.width))
                    .min(col_width);
                if source_start < source_end {
                    render_line_slice(
                        line,
                        virtual_indent,
                        line_skip,
                        source_start,
                        source_end,
                        dst,
                        buf,
                    );
                }
            }
        }

        if let Some(selected) = selected {
            buf.set_style(dst, selected);
        }
    }
}

enum TableCellText<'a> {
    Borrowed(&'a str),
    Owned(String),
}

impl<'a> TableCellText<'a> {
    fn as_str(&self) -> &str {
        match self {
            TableCellText::Borrowed(value) => value,
            TableCellText::Owned(value) => value,
        }
    }

    fn into_cell(self) -> RenderCell<'a> {
        match self {
            TableCellText::Borrowed(value) => RenderCell::from(value),
            TableCellText::Owned(value) => RenderCell::from(value),
        }
    }

    fn into_cell_aligned(self, align: Option<Alignment>) -> RenderCell<'a> {
        let Some(align) = align else {
            return self.into_cell();
        };
        match self {
            TableCellText::Borrowed(value) => RenderCell::from(Text::from(value).alignment(align)),
            TableCellText::Owned(value) => RenderCell::from(Text::from(value).alignment(align)),
        }
    }
}

fn cell_alignment(align: crate::views::Align) -> Alignment {
    match align {
        crate::views::Align::Left => Alignment::Left,
        crate::views::Align::Center => Alignment::Center,
        crate::views::Align::Right => Alignment::Right,
    }
}

pub(super) fn draw_table(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let show_ns = app.show_namespace_column();
    let headers = app.display_headers();
    let sort_col = app.sort_column;
    let sort_arrow = if app.sort_desc { " ↓" } else { " ↑" };
    let ns_off = usize::from(show_ns);
    let name_col = (0..headers.len())
        .find(|i| {
            i.checked_sub(ns_off)
                .and_then(|si| app.view_spec().canonical_header(si))
                == Some("NAME")
        })
        .unwrap_or(ns_off);
    let aligns: Vec<Option<Alignment>> = (0..headers.len())
        .map(|i| {
            i.checked_sub(ns_off)
                .and_then(|si| app.view_spec().align_at(si))
                .map(cell_alignment)
        })
        .collect();
    let align_of = |i: usize| aligns.get(i).copied().flatten();

    let header_cells = headers
        .iter()
        .enumerate()
        .map(|(i, h)| {
            if Some(i) == sort_col {
                let mut line = Line::from(vec![
                    Span::raw(h.clone()),
                    Span::styled(
                        sort_arrow,
                        Style::default()
                            .fg(theme::sorter())
                            .add_modifier(Modifier::BOLD),
                    ),
                ]);
                if let Some(a) = align_of(i) {
                    line = line.alignment(a);
                }
                RenderCell::from(line)
            } else {
                match align_of(i) {
                    Some(a) => RenderCell::from(Text::from(h.clone()).alignment(a)),
                    None => RenderCell::from(h.clone()),
                }
            }
        })
        .collect::<Vec<_>>();

    let age_idx = (0..headers.len()).find(|i| {
        i.checked_sub(ns_off)
            .and_then(|si| app.view_spec().canonical_header(si))
            == Some("AGE")
    });
    let ready_idx = (0..headers.len()).find(|i| {
        i.checked_sub(ns_off)
            .and_then(|si| app.view_spec().canonical_header(si))
            == Some("READY")
    });
    let restarts_idx = (0..headers.len()).find(|i| {
        i.checked_sub(ns_off)
            .and_then(|si| app.view_spec().canonical_header(si))
            == Some("RESTARTS")
    });
    let metric_columns: Vec<_> = (0..headers.len())
        .map(|i| {
            i.checked_sub(ns_off)
                .and_then(|si| app.view_spec().metric_at(si))
        })
        .collect();
    let usage_columns: Vec<bool> = (0..headers.len())
        .map(|i| {
            i.checked_sub(ns_off)
                .is_some_and(|si| app.view_spec().usage_at(si))
        })
        .collect();
    let searchable_columns: Vec<bool> = (0..headers.len())
        .map(|i| {
            i.checked_sub(ns_off)
                .is_none_or(|si| app.view_spec().is_text_searchable_at(si))
        })
        .collect();

    let count = app.row_count();
    let visible_rows = area.height.saturating_sub(3).max(1) as usize;
    app.table_page_rows = visible_rows;
    if count == 0 {
        *app.table_state.offset_mut() = 0;
    } else {
        if app.table_state.selected().is_some_and(|i| i >= count) {
            app.table_state.select(Some(count - 1));
        }
        let selected = app.table_state.selected();
        let mut offset = app
            .table_state
            .offset()
            .min(count.saturating_sub(visible_rows));
        if let Some(sel) = selected {
            if sel < offset {
                offset = sel;
            } else if sel >= offset + visible_rows {
                offset = sel + 1 - visible_rows;
            }
        }
        *app.table_state.offset_mut() = offset;
    }
    let offset = app.table_state.offset();
    let selected = app.table_state.selected();

    let mut needed = app.table_column_widths();
    if let Some(i) = sort_col
        && let (Some(width), Some(header)) = (needed.get_mut(i), headers.get(i))
    {
        *width = (*width).max(cell_width(header).saturating_add(2));
    }
    let status_width = if app.kind_plural == "nodes" { 27 } else { 26 };
    if !app.port_forwards.is_empty()
        && (app.workloads_active() || app.action_applies(crate::keymap::Action::PortForward))
        && let Some(n) = needed.get_mut(name_col)
    {
        *n = n.saturating_add(2);
    }
    let col_rules: Vec<(ColWidth, u16)> = headers
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let rule = if let Some(w) = i
                .checked_sub(ns_off)
                .and_then(|si| app.view_spec().width_at(si))
            {
                ColWidth::Exact(w)
            } else if let Some(metric) = metric_columns[i] {
                ColWidth::Exact(match metric {
                    _ if metric.trend() => 12,
                    columns::MetricColumn::NodePods
                    | columns::MetricColumn::NodeCpuUtilization
                    | columns::MetricColumn::NodeMemoryUtilization => 5,
                    _ if metric.percentage() => 7,
                    _ => 8,
                })
            } else {
                match h.as_str() {
                    "NAME" => ColWidth::Flex(6),
                    "NAMESPACE" => ColWidth::Flex(2),
                    "NODE" | "CLAIM" | "VOLUME" | "HOSTS" => ColWidth::Flex(1),
                    "AGE" => ColWidth::Cap(7),
                    "CPU" | "MEM" => ColWidth::Exact(8),
                    "%CPU" | "%MEM" => ColWidth::Exact(5),
                    "PODS" => ColWidth::Exact(5),
                    "STATUS" => ColWidth::Exact(status_width),
                    "READY" | "RESTARTS" => ColWidth::Cap(10),
                    "GROUP" => ColWidth::Cap(30),
                    "KIND" | "VERSIONS" => ColWidth::Cap(20),
                    "SCOPE" => ColWidth::Cap(12),
                    "MESSAGE" => ColWidth::Flex(4),
                    "REVISION" => ColWidth::Flex(2),
                    "SUSPENDED" => ColWidth::Cap(9),
                    _ => ColWidth::Flex(1),
                }
            };
            (rule, needed[i])
        })
        .collect();
    let ncols = col_rules.len() as u16;
    let content_budget = area
        .width
        .saturating_sub(2)
        .saturating_sub(2)
        .saturating_sub(2 * ncols.saturating_sub(1));
    let (order, fixed) = column_order(&headers, app.pinned_headers(), name_col);
    let mut widths = distribute_column_widths(content_budget, &col_rules);
    for (i, (rule, needed)) in col_rules.iter().enumerate() {
        if matches!(rule, ColWidth::Flex(_)) {
            let minimum = if order[..fixed].contains(&i) {
                let share = u16::try_from(2 * fixed).unwrap_or(u16::MAX);
                (*needed).min(area.width.saturating_sub(4) / share)
            } else {
                (*needed).min(MAX_FLEX_SCROLL_WIDTH)
            };
            widths[i] = widths[i].max(minimum);
        }
    }
    let inner = area.inner(ratatui::layout::Margin::new(1, 1));
    let display_widths: Vec<u16> = order.iter().map(|&i| widths[i]).collect();
    let viewport = TableViewport::new(&display_widths, fixed, inner.width);
    app.col_scroll_max = viewport.max_offset;
    app.col_offset = app.col_offset.min(app.col_scroll_max);
    let col_offset = app.col_offset;

    let visible_objects = app.rows_window(offset, visible_rows);
    let spec = app.view_spec();
    let thresholds = app.resolved_thresholds();
    let now = crate::columns::now_secs();
    app.ensure_table_cell_cache_at(&visible_objects, now);
    let cell_cache = app.table_cell_cache();
    let highlight = app.filter_highlights();

    let rows: Vec<Vec<RenderCell>> = visible_objects
        .iter()
        .map(|obj| {
            let row_key = app.key_of(obj);
            let marked_row = !app.marked.is_empty() && app.marked.contains(&row_key);
            let pf_ns = obj.metadata.namespace.as_deref().unwrap_or_default();
            let pf_name = obj.metadata.name.as_deref().unwrap_or_default();
            let pf_plural = app.watched_plural(&row_key);
            let forwarded = (app.workloads_active()
                || app.action_applies(crate::keymap::Action::PortForward))
                && app.has_port_forward(pf_ns, pf_name, pf_plural);
            let (base_cells, status_idx) = cell_cache
                .get(&row_key)
                .expect("visible rows are warmed in the table cell cache");
            let helm_updated = cell_cache.helm_updated(&row_key);
            let mut style_idx = status_idx;
            let mut cells = Vec::with_capacity(headers.len());
            if show_ns {
                cells.push(TableCellText::Borrowed(
                    obj.metadata.namespace.as_deref().unwrap_or_default(),
                ));
                style_idx = status_idx.map(|i| i + 1);
            }
            for (i, cell) in base_cells.iter().enumerate() {
                if let Some(value) = app
                    .live_cell(obj, i)
                    .or_else(|| spec.volatile_cached(obj, &app.kind_plural, i, now, helm_updated))
                {
                    cells.push(TableCellText::Owned(value));
                } else {
                    cells.push(TableCellText::Borrowed(cell.as_str()));
                }
            }
            let status_val = style_idx
                .and_then(|i| cells.get(i))
                .map(TableCellText::as_str)
                .unwrap_or("");
            let running_not_ready = status_val == "Running"
                && (ready_idx
                    .and_then(|i| cells.get(i))
                    .is_some_and(|r| !all_ready(r.as_str()))
                    || (app.kind_plural == "pods" && pod_readiness_blocked(obj)));
            let (row_color, status_badge) = if running_not_ready {
                (
                    theme::transitional_row_color(),
                    theme::transitional_status_color(),
                )
            } else {
                (
                    theme::row_color(status_val),
                    theme::status_color(status_val),
                )
            };
            let render_cells: Vec<RenderCell> = cells
                .into_iter()
                .enumerate()
                .map(|(i, c)| {
                    let align = align_of(i);
                    if i == name_col && (marked_row || Some(i) != style_idx) {
                        let base = if marked_row { theme::mark() } else { row_color };
                        let cell = render_name_cell(
                            app,
                            c.as_str(),
                            base,
                            forwarded,
                            highlight && searchable_columns[i],
                        );
                        return if marked_row {
                            cell.style(
                                Style::default()
                                    .fg(theme::mark())
                                    .add_modifier(Modifier::BOLD),
                            )
                        } else {
                            cell
                        };
                    }
                    let style = if marked_row {
                        Style::default()
                            .fg(theme::mark())
                            .add_modifier(Modifier::BOLD)
                    } else if Some(i) == style_idx {
                        Style::default().fg(status_badge)
                    } else if Some(i) == age_idx {
                        theme::dim()
                    } else if Some(i) == restarts_idx {
                        let n: i64 = c.as_str().trim().parse().unwrap_or(0);
                        let color = thresholds
                            .restarts
                            .severity(n)
                            .map(theme::severity_fg)
                            .unwrap_or(row_color);
                        Style::default().fg(color)
                    } else if usage_columns[i] {
                        let color = columns::usage_percent(c.as_str())
                            .and_then(|p| thresholds.utilization.severity(p))
                            .map(theme::severity_fg)
                            .unwrap_or(row_color);
                        Style::default().fg(color)
                    } else if let Some(metric) = metric_columns[i] {
                        let value = app.metric_value(obj, metric);
                        let color = if metric.percentage() {
                            util_color(value, thresholds.utilization)
                        } else if metric == columns::MetricColumn::NodePods {
                            row_color
                        } else {
                            let band = if metric.cpu() {
                                thresholds.cpu
                            } else {
                                thresholds.memory
                            };
                            value
                                .and_then(|v| band.severity(v))
                                .map(theme::severity_fg)
                                .unwrap_or(row_color)
                        };
                        Style::default().fg(color)
                    } else {
                        Style::default().fg(row_color)
                    };
                    let matched = (highlight && searchable_columns[i])
                        .then(|| app.filter_match_indices(c.as_str()))
                        .flatten()
                        .filter(|idx| !idx.is_empty());
                    match matched {
                        Some(idx) => highlighted_cell(c.as_str(), &idx, align),
                        None => c.into_cell_aligned(align),
                    }
                    .style(style)
                })
                .collect();
            render_cells
        })
        .collect();

    let kind_label = app.list_title();
    let mut title = vec![
        Span::styled(format!(" {kind_label} "), theme::title()),
        Span::styled(format!("[{count}]"), Style::default().fg(theme::counter())),
    ];
    if app.faults_filter_active() {
        title.push(Span::styled(" [faults]", Style::default().fg(theme::red())));
    }
    if col_offset > 0 {
        title.push(Span::styled(" ←", theme::dim()));
    }
    if col_offset < app.col_scroll_max {
        title.push(Span::styled(" →", theme::dim()));
    }
    if !app.marked.is_empty() {
        title.push(Span::styled(
            format!(" ✓{}", app.marked.len()),
            Style::default().fg(theme::mark()),
        ));
    }
    if !app.filter.is_empty() {
        let style = if app.filter_error().is_some() {
            Style::default().fg(theme::red())
        } else {
            Style::default().fg(theme::teal())
        };
        title.push(Span::styled(format!(" /{}", app.filter), style));
        title.push(Span::styled(app.filter_location(), theme::dim()));
    }
    title.push(Span::raw(" "));

    let render_selected = selected
        .filter(|_| count > 0)
        .map(|i| i.saturating_sub(offset));
    let selected_marked = render_selected
        .and_then(|i| visible_objects.get(i))
        .is_some_and(|obj| app.marked.contains(&app.key_of(obj)));
    app.record_table_hit(
        inner.y,
        inner.y.saturating_add(1),
        inner.height.saturating_sub(1),
        inner.x,
        inner.x.saturating_add(inner.width),
        viewport
            .ranges(col_offset)
            .iter()
            .map(|&(start, end, i, _)| crate::app::ColumnHit {
                start_x: inner.x + start,
                end_x: inner.x + end,
                header_idx: order[i],
            })
            .collect(),
    );
    frame.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme::border_focused())
            .title(Line::from(title)),
        area,
    );
    frame.render_widget(
        ScrollingTable {
            header: header_cells,
            rows,
            widths,
            order,
            viewport,
            offset: col_offset,
            selected: render_selected,
            selected_marked,
        },
        inner,
    );
    draw_border_scrollbar(
        frame,
        show_scrollbars,
        Rect {
            y: area.y.saturating_add(1),
            height: area.height.saturating_sub(1),
            ..area
        },
        offset,
        count.saturating_sub(visible_rows),
        visible_rows,
        false,
    );
    draw_border_scrollbar(
        frame,
        show_scrollbars,
        area,
        col_offset,
        app.col_scroll_max,
        usize::from(inner.width),
        true,
    );
}

pub(super) struct TableViewport {
    columns: Vec<(usize, usize)>,
    anchored: usize,
    frozen_width: usize,
    width: usize,
    max_offset: usize,
}

impl TableViewport {
    fn new(widths: &[u16], anchored: usize, width: u16) -> Self {
        let mut end = 2usize;
        let columns: Vec<_> = widths
            .iter()
            .map(|&width| {
                let start = end;
                end += usize::from(width);
                let range = (start, end);
                end += 2;
                range
            })
            .collect();
        let frozen_width = columns.get(anchored).map_or(end.saturating_sub(2), |c| c.0);
        let width = usize::from(width);
        let max_offset = if frozen_width < width {
            end.saturating_sub(2).saturating_sub(width)
        } else {
            0
        };
        Self {
            columns,
            anchored,
            frozen_width,
            width,
            max_offset,
        }
    }

    fn ranges(&self, offset: usize) -> Vec<(u16, u16, usize, u16)> {
        self.columns
            .iter()
            .enumerate()
            .filter_map(|(i, &(start, end))| {
                let (left, right, shift) = if i < self.anchored {
                    (0, self.width, 0)
                } else {
                    (self.frozen_width + offset, self.width + offset, offset)
                };
                let visible_start = start.max(left);
                let visible_end = end.min(right);
                (visible_start < visible_end).then_some((
                    visible_start.saturating_sub(shift) as u16,
                    visible_end.saturating_sub(shift) as u16,
                    i,
                    visible_start.saturating_sub(start) as u16,
                ))
            })
            .collect()
    }
}

pub(super) fn column_order(
    headers: &[String],
    pin: Option<&[String]>,
    name_col: usize,
) -> (Vec<usize>, usize) {
    let Some(pin) = pin else {
        return (
            (0..headers.len()).collect(),
            (name_col + 1).min(headers.len()),
        );
    };
    let mut order: Vec<usize> = Vec::with_capacity(headers.len());
    for header in pin {
        if let Some(i) = headers.iter().position(|h| h.eq_ignore_ascii_case(header))
            && !order.contains(&i)
        {
            order.push(i);
        }
    }
    let fixed = order.len();
    for i in 0..headers.len() {
        if !order[..fixed].contains(&i) {
            order.push(i);
        }
    }
    (order, fixed)
}

pub(super) struct ScrollingTable<'a> {
    header: Vec<RenderCell<'a>>,
    rows: Vec<Vec<RenderCell<'a>>>,
    widths: Vec<u16>,
    order: Vec<usize>,
    viewport: TableViewport,
    offset: usize,
    selected: Option<usize>,
    selected_marked: bool,
}

impl ratatui::widgets::Widget for ScrollingTable<'_> {
    fn render(self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        let ranges = self.viewport.ranges(self.offset);
        let (selected_style, marker_style) = if self.selected_marked {
            let style = theme::selected_marked_row();
            (style, style)
        } else {
            (theme::cursor_row(), theme::cursor_marker())
        };
        for (y, cells) in std::iter::once(self.header)
            .chain(self.rows)
            .take(usize::from(area.height))
            .enumerate()
        {
            let y_pos = area.y + y as u16;
            let selected = y > 0 && self.selected == Some(y - 1);
            let style = if y == 0 {
                theme::header_row()
            } else if selected {
                selected_style
            } else {
                Style::default()
            };
            buf.set_style(Rect::new(area.x, y_pos, area.width, 1), style);
            if selected {
                buf.set_stringn(area.x, y_pos, "▌ ", usize::from(area.width), marker_style);
            }
            for &(start, end, position, source_start) in &ranges {
                let index = self.order[position];
                let cell_area = Rect::new(area.x + start, y_pos, end - start, 1);
                cells[index].render_slice(
                    usize::from(self.widths[index]),
                    usize::from(source_start),
                    cell_area,
                    buf,
                    style,
                    selected.then_some(selected_style),
                );
            }
        }
    }
}

const MAX_FLEX_SCROLL_WIDTH: u16 = 256;

pub(super) enum ColWidth {
    Exact(u16),
    Cap(u16),
    Flex(u16),
}

pub(super) fn cell_width(s: &str) -> u16 {
    u16::try_from(s.width()).unwrap_or(u16::MAX)
}

pub(super) fn distribute_column_widths(budget: u16, cols: &[(ColWidth, u16)]) -> Vec<u16> {
    let mut widths: Vec<u16> = cols
        .iter()
        .map(|(rule, needed)| match rule {
            ColWidth::Exact(w) => *w,
            ColWidth::Cap(cap) => (*needed).min(*cap),
            ColWidth::Flex(_) => 0,
        })
        .collect();
    let fixed: u32 = widths.iter().map(|&w| u32::from(w)).sum();
    let mut left = u32::from(budget).saturating_sub(fixed);

    let flex: Vec<(usize, u32, u32)> = cols
        .iter()
        .enumerate()
        .filter_map(|(i, (rule, needed))| match rule {
            ColWidth::Flex(w) => Some((i, u32::from(*w), u32::from(*needed))),
            _ => None,
        })
        .collect();

    let mut unsat = flex.clone();
    loop {
        let total: u32 = unsat.iter().map(|&(_, w, _)| w).sum();
        if total == 0 {
            break;
        }
        let Some(p) = unsat
            .iter()
            .position(|&(_, w, need)| left * w / total >= need)
        else {
            break;
        };
        let (i, _, need) = unsat.swap_remove(p);
        widths[i] = need as u16;
        left -= need;
    }

    if unsat.is_empty() {
        share_by_weight(left, &flex, &mut widths);
    } else {
        share_by_weight(left, &unsat, &mut widths);
    }
    widths
}

fn share_by_weight(mut left: u32, cols: &[(usize, u32, u32)], widths: &mut [u16]) {
    let total: u32 = cols.iter().map(|&(_, w, _)| w).sum();
    if total == 0 {
        return;
    }
    let budget = left;
    for &(i, w, _) in cols {
        let share = budget * w / total;
        widths[i] = widths[i].saturating_add(share as u16);
        left -= share;
    }
    for &(i, _, _) in cols {
        if left == 0 {
            break;
        }
        widths[i] = widths[i].saturating_add(1);
        left -= 1;
    }
}

pub(super) fn all_ready(ready: &str) -> bool {
    match ready.split_once('/') {
        Some((r, t)) => r == t,
        None => true,
    }
}

pub(super) fn pod_readiness_blocked(obj: &kube::core::DynamicObject) -> bool {
    let conditions = obj
        .data
        .pointer("/status/conditions")
        .and_then(serde_json::Value::as_array);
    let condition = |name: &str| {
        conditions
            .and_then(|conditions| conditions.iter().find(|c| c["type"].as_str() == Some(name)))
    };
    condition("Ready").is_some_and(|c| c["status"].as_str() != Some("True"))
        || obj
            .data
            .pointer("/spec/readinessGates")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|gates| {
                gates.iter().any(|gate| {
                    gate["conditionType"]
                        .as_str()
                        .and_then(condition)
                        .is_none_or(|c| c["status"].as_str() != Some("True"))
                })
            })
}

pub(super) fn render_name_cell(
    app: &App,
    name: &str,
    base: Color,
    forwarded: bool,
    highlight: bool,
) -> RenderCell<'static> {
    let marker = if forwarded {
        vec![Span::styled("● ", Style::default().fg(theme::teal()))]
    } else {
        Vec::new()
    };
    let Some(matched) = highlight
        .then(|| app.filter_match_indices(name))
        .flatten()
        .filter(|idx| !idx.is_empty())
    else {
        let mut spans = marker;
        spans.push(Span::styled(name.to_string(), Style::default().fg(base)));
        return RenderCell::from(Line::from(spans));
    };
    let mut spans = marker;
    push_match_spans(&mut spans, name, &matched, Style::default().fg(base));
    RenderCell::from(Line::from(spans))
}

pub(super) fn highlighted_cell(
    text: &str,
    matched: &[usize],
    align: Option<Alignment>,
) -> RenderCell<'static> {
    let mut spans = Vec::new();
    push_match_spans(&mut spans, text, matched, Style::default());
    let line = Line::from(spans);
    match align {
        Some(align) => RenderCell::from(Text::from(line).alignment(align)),
        None => RenderCell::from(line),
    }
}

pub(super) fn push_match_spans(
    spans: &mut Vec<Span<'static>>,
    text: &str,
    matched: &[usize],
    plain: Style,
) {
    let hl = Style::default()
        .fg(theme::yellow())
        .add_modifier(Modifier::BOLD);
    let mut next = matched.iter().copied().peekable();
    let mut run = String::new();
    let mut run_matched = false;
    for (i, ch) in text.chars().enumerate() {
        let is_match = next.next_if_eq(&i).is_some();
        if !run.is_empty() && is_match != run_matched {
            spans.push(Span::styled(
                std::mem::take(&mut run),
                if run_matched { hl } else { plain },
            ));
        }
        run_matched = is_match;
        run.push(ch);
    }
    if !run.is_empty() {
        spans.push(Span::styled(run, if run_matched { hl } else { plain }));
    }
}
