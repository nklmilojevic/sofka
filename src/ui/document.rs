//! Full-pane document, diff, findings, dashboard, directory, and PVC Explorer views.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Gauge, HighlightSpacing, List, ListItem, ListState, Paragraph,
};
use unicode_width::UnicodeWidthStr;

use super::ansi::{
    clip_to_width, highlight_matches, skip_columns, strip_ansi_if_present, wrap_line,
};
use super::draw_document_scrollbars;
use super::logs::{SELECTION_GUTTER, selection_row, visible_wrapped_rows};
use super::popups::{render_framed_list, render_framed_list_rows};
use crate::app::{App, Pane};
use crate::text::ellipsize as truncate_cols;
use crate::theme;

pub(super) fn draw_scrollable(
    frame: &mut Frame,
    show_scrollbars: bool,
    fullscreen: bool,
    view: &mut crate::app::Scrollable,
    area: Rect,
    accent: ratatui::style::Color,
) {
    draw_document(
        frame,
        show_scrollbars,
        fullscreen,
        view,
        area,
        accent,
        |line| Line::from(highlight_yaml(line)),
    );
}

/// A scrollable document with its search highlights and `V` selection.
/// `style` colors one source line before the highlights are applied.
pub(super) fn draw_document(
    frame: &mut Frame,
    show_scrollbars: bool,
    fullscreen: bool,
    view: &mut crate::app::Scrollable,
    area: Rect,
    accent: ratatui::style::Color,
    style: impl Fn(&str) -> Line<'static>,
) {
    let inner_w = area.width.saturating_sub(if fullscreen { 0 } else { 2 }) as usize;
    let inner_h = area.height.saturating_sub(if fullscreen { 1 } else { 2 }) as usize;
    let selection = view.selection();
    let content_w = if selection.is_some() {
        inner_w.saturating_sub(SELECTION_GUTTER).max(1)
    } else {
        inner_w
    };
    view.set_viewport(content_w, inner_h);
    view.reveal_selection();
    let (start, end, row_offset) = view.visible_source_window();
    let text: Vec<Line> = view
        .lines
        .iter()
        .skip(start)
        .take(end - start)
        .map(|l| highlight_matches(style(&strip_ansi_if_present(l)), &view.filter))
        .collect();
    let text = match selection {
        Some(selection) => {
            let range = selection.range();
            let rows: Vec<_> = text
                .into_iter()
                .zip(start..)
                .flat_map(|(line, i)| {
                    let mark = range.contains(&i).then_some(i == selection.cursor);
                    let rows = if view.wrap {
                        wrap_line(line, content_w)
                    } else {
                        vec![skip_columns(line, view.hscroll)]
                    };
                    rows.into_iter()
                        .enumerate()
                        .map(move |(row, line)| (line, mark.map(|cursor| cursor && row == 0)))
                })
                .skip(row_offset)
                .take(inner_h)
                .map(|(line, mark)| selection_row(line, mark))
                .collect();
            rows
        }
        None if view.wrap => visible_wrapped_rows(text, inner_w, row_offset, inner_h),
        None => text,
    };
    let block = Block::default()
        .borders(if fullscreen {
            Borders::NONE
        } else {
            Borders::ALL
        })
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(accent))
        .title(Span::styled(doc_title(view), theme::title()));
    let p = Paragraph::new(text).block(block);
    // Wrapped lines are already sliced to the exact visible display rows;
    // otherwise honor the horizontal offset for content past the right edge.
    let p = if view.wrap || selection.is_some() {
        p
    } else {
        p.scroll((0, view.hscroll.min(u16::MAX as usize) as u16))
    };
    frame.render_widget(p, area);
    if !fullscreen {
        draw_document_scrollbars(frame, show_scrollbars, view, area);
    }
}

/// Unified-diff view with +/- line coloring.
pub(super) fn draw_diff(
    frame: &mut Frame,
    show_scrollbars: bool,
    fullscreen: bool,
    view: &mut crate::app::Scrollable,
    area: Rect,
) {
    draw_document(
        frame,
        show_scrollbars,
        fullscreen,
        view,
        area,
        theme::peach(),
        |line| {
            let color = match line.chars().next() {
                Some('+') => theme::green(),
                Some('-') => theme::red(),
                _ => theme::overlay1(),
            };
            Line::from(Span::styled(line.to_owned(), Style::default().fg(color)))
        },
    );
}

/// Doc-view title, extended with the active search query and the current
/// match position (` title · /query [2/5] `, or `[no matches]`), vim-style.
pub(super) fn doc_title(view: &crate::app::Scrollable) -> String {
    let selected = view.selection().map_or_else(String::new, |selection| {
        format!("▌{} selected ", selection.range().count())
    });
    if view.filter.is_empty() {
        return format!(" {} {selected}", view.title);
    }
    let matches = view.match_lines();
    if matches.is_empty() {
        format!(" {} · /{} [no matches] {selected}", view.title, view.filter)
    } else {
        let cur = view.match_idx.min(matches.len() - 1) + 1;
        format!(
            " {} · /{} [{}/{}] {selected}",
            view.title,
            view.filter,
            cur,
            matches.len()
        )
    }
}

/// YAML / `kubectl describe` colorization: comments dimmed, section headers in
/// mauve, keys in sky, and values tinted by kind (numbers, booleans, statuses).
pub(super) fn highlight_yaml(line: &str) -> Vec<Span<'static>> {
    let trimmed = line.trim_start();

    // Comments.
    if trimmed.starts_with('#') {
        return vec![Span::styled(line.to_string(), theme::dim())];
    }

    // `key: value` — color the key, keep alignment, tint the value.
    if let Some(idx) = line.find(": ") {
        let (key, rest) = line.split_at(idx);
        if is_keyish(key) {
            let after = &rest[2..]; // value text after the first ": "
            let ws = after.len() - after.trim_start().len();
            let value = &after[ws..];
            let mut spans = vec![
                Span::styled(key.to_string(), Style::default().fg(theme::sky())),
                Span::styled(": ".to_string(), theme::dim()),
            ];
            if ws > 0 {
                spans.push(Span::raw(after[..ws].to_string())); // alignment padding
            }
            if !value.is_empty() {
                spans.push(Span::styled(value.to_string(), value_style(value)));
            }
            return spans;
        }
    }

    // Section header, e.g. `Containers:` / `Events:` (a bare key + colon).
    if let Some(head) = trimmed.strip_suffix(':')
        && is_keyish(head)
    {
        return vec![Span::styled(
            line.to_string(),
            Style::default()
                .fg(theme::mauve())
                .add_modifier(Modifier::BOLD),
        )];
    }

    vec![Span::styled(
        line.to_string(),
        Style::default().fg(theme::text()),
    )]
}

/// A bare identifier (allowing spaces, as in `Start Time`) — used to tell a
/// real key/header from arbitrary text or URLs.
fn is_keyish(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | ' '))
}

/// Tint a value: numbers peach, booleans/null mauve, status words by their
/// status color, everything else default text.
pub(super) fn value_style(value: &str) -> Style {
    let t = value.trim_end();
    if matches!(
        t,
        "true" | "false" | "null" | "<none>" | "<unset>" | "<unknown>"
    ) {
        return Style::default().fg(theme::mauve());
    }
    if t.parse::<f64>().is_ok() {
        return Style::default().fg(theme::peach());
    }
    let sc = theme::status_color(t);
    if sc != theme::text() {
        return Style::default().fg(sc);
    }
    Style::default().fg(theme::text())
}

/// Background port-forwards (`:pf`). A full-width view, not a popup — closing
/// it (`esc`) does not stop the forwards; only `x`/`s` on a row does.
pub(super) fn draw_port_forwards(frame: &mut Frame, app: &mut App, area: Rect) {
    use crate::k8s::portforward::ForwardState;

    let show_scrollbars = app.scrollbars_visible();
    // Running forwards first, then the saved-but-stopped [[forwards]]
    // entries — one keystroke away instead of retyped.
    let mut items: Vec<ListItem> = app
        .port_forwards
        .iter()
        .map(|pf| {
            let name = pf
                .config_name
                .as_ref()
                .map(|n| format!("{n}: "))
                .unwrap_or_default();
            let mut spans = Vec::with_capacity(4);
            match pf.state() {
                ForwardState::Active { pod, remote_port } => {
                    spans.push(Span::styled("● ", Style::default().fg(theme::green())));
                    spans.push(Span::styled(
                        format!("{name}{}", pf.label()),
                        Style::default().fg(theme::text()),
                    ));
                    let direct_pod = pf.target == format!("pod/{pod}") || pf.target == pod;
                    let remote_part = pf
                        .ports
                        .split_once(':')
                        .map_or(pf.ports.as_str(), |(_, r)| r);
                    let same_port = remote_part.parse::<u16>().ok() == Some(remote_port);
                    if !direct_pod || !same_port {
                        spans.push(Span::styled(
                            format!("  → {pod}:{remote_port}"),
                            theme::dim(),
                        ));
                    }
                    spans.push(Span::styled(
                        "  active",
                        Style::default().fg(theme::green()),
                    ));
                }
                ForwardState::Connecting => {
                    spans.push(Span::styled("○ ", Style::default().fg(theme::yellow())));
                    spans.push(Span::styled(
                        format!("{name}{}", pf.label()),
                        Style::default().fg(theme::text()),
                    ));
                    spans.push(Span::styled(
                        "  connecting…",
                        Style::default().fg(theme::yellow()),
                    ));
                }
                ForwardState::Reconnecting { attempt, reason } => {
                    spans.push(Span::styled("↻ ", Style::default().fg(theme::yellow())));
                    spans.push(Span::styled(
                        format!("{name}{}", pf.label()),
                        Style::default().fg(theme::text()),
                    ));
                    let clean = crate::diagnostics::printable(&reason);
                    let status = if clean.is_empty() {
                        format!("  reconnecting (#{attempt})")
                    } else if attempt > 1 {
                        format!("  reconnecting (#{attempt}): {clean}")
                    } else {
                        format!("  reconnecting: {clean}")
                    };
                    spans.push(Span::styled(status, Style::default().fg(theme::yellow())));
                }
                ForwardState::Error(reason) => {
                    spans.push(Span::styled("✕ ", Style::default().fg(theme::red())));
                    spans.push(Span::styled(
                        format!("{name}{}", pf.label()),
                        Style::default().fg(theme::text()),
                    ));
                    let clean = crate::diagnostics::printable(&reason);
                    let status = if clean.is_empty() {
                        "  error".to_string()
                    } else {
                        format!("  error: {clean}")
                    };
                    spans.push(Span::styled(status, Style::default().fg(theme::red())));
                }
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    for (_, f) in app.stopped_configured_forwards() {
        items.push(ListItem::new(Line::from(vec![
            Span::styled("○ ", theme::dim()),
            Span::styled(
                format!(
                    "{}: {} {} -n {} (stopped)",
                    f.name, f.target, f.ports, f.namespace
                ),
                theme::dim(),
            ),
        ])));
    }
    let title = format!(" Port-forwards [{}] ", app.port_forwards.len());
    render_framed_list(
        frame,
        show_scrollbars,
        area,
        items,
        Span::styled(title, theme::title()),
        &mut app.pf_state,
    );
}

pub(super) fn draw_dir(frame: &mut Frame, app: &mut App, area: Rect) {
    use crate::app::dir::DirEntryKind;
    let show_scrollbars = app.scrollbars_visible();
    let name_w = app
        .dir
        .entries
        .iter()
        .map(|e| e.name.chars().count() + 1)
        .max()
        .unwrap_or(0)
        .max(4);
    let items: Vec<ListItem> = app
        .dir
        .entries
        .iter()
        .map(|e| {
            let name = if e.kind == DirEntryKind::Manifest {
                e.name.clone()
            } else {
                format!("{}/", e.name)
            };
            let size = e
                .size
                .map(crate::pvcexplore::human_size)
                .unwrap_or_default();
            let name_style = if e.kind == DirEntryKind::Manifest {
                Style::default().fg(theme::text())
            } else {
                Style::default().fg(theme::sky())
            };
            ListItem::new(Line::from(vec![
                Span::styled(format!("{name:<name_w$}  "), name_style),
                Span::styled(format!("{:<10}", e.kind.label()), theme::dim()),
                Span::styled(format!("{size:>8}"), theme::dim()),
            ]))
        })
        .collect();
    let count = format!(" [{}] ", app.dir.entries.len());
    let room =
        usize::from(area.width.saturating_sub(4)).saturating_sub(" Dir ".len() + count.len());
    let path = crate::app::dir::display_path(&app.dir.path);
    let chars = path.chars().count();
    let path = if chars > room {
        let tail: String = path.chars().skip(chars - room.saturating_sub(1)).collect();
        format!("…{tail}")
    } else {
        path
    };
    let title = format!(" Dir {path}{count}");
    app.picker_page_items = usize::from(area.height.saturating_sub(2)).max(1);
    if items.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "  no manifests or directories here",
                theme::dim(),
            ))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(theme::border_focused())
                    .title(Span::styled(title, theme::title())),
            ),
            area,
        );
        return;
    }
    render_framed_list(
        frame,
        show_scrollbars,
        area,
        items,
        Span::styled(title, theme::title()),
        &mut app.dir.state,
    );
}

pub(super) fn draw_find(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let items: Vec<ListItem> = app
        .find_items
        .iter()
        .map(|it| {
            let location = if it.ns.is_empty() {
                it.name.clone()
            } else {
                format!("{}/{}", it.ns, it.name)
            };
            ListItem::new(Line::from(vec![
                Span::styled(format!("{:<22} ", it.plural), theme::dim()),
                Span::styled(location, Style::default().fg(theme::text())),
            ]))
        })
        .collect();
    let title = format!(" Find '{}' [{}] ", app.find_query, app.find_items.len());
    render_framed_list(
        frame,
        show_scrollbars,
        area,
        items,
        Span::styled(title, theme::title()),
        &mut app.find_state,
    );
}

pub(super) fn draw_adjacent(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let status = [
        app.child_status.clone(),
        app.adjacent_warning
            .as_ref()
            .map(|w| format!("adjacent: incomplete ({w})"))
            .unwrap_or_default(),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join("\n");
    let area = if status.is_empty() {
        area
    } else {
        let height = status
            .lines()
            .map(|line| line.width().div_ceil(usize::from(area.width.max(1))))
            .sum::<usize>();
        let chunks = Layout::vertical([
            Constraint::Length(
                height
                    .min(4)
                    .min(usize::from(area.height.saturating_sub(3))) as u16,
            ),
            Constraint::Min(0),
        ])
        .split(area);
        frame.render_widget(
            Paragraph::new(status).wrap(ratatui::widgets::Wrap { trim: true }),
            chunks[0],
        );
        chunks[1]
    };
    let items: Vec<ListItem> = if app.adjacent_items.is_empty() {
        let msg = if app.adjacent_pending() {
            "gathering…"
        } else if app.adjacent_warning.is_some() || app.child_status.contains("incomplete") {
            "no results found; lookup is incomplete"
        } else if app.child_status.contains("searching") {
            "searching for children..."
        } else {
            "nothing connected to this object was found"
        };
        vec![ListItem::new(Span::styled(msg, theme::dim()))]
    } else {
        // Columns sized to their widest cell, so a long relation or kind name
        // never pushes its row out of line with the others.
        let relation =
            |it: &crate::store::AdjacentItem| format!("{} {}", it.direction.arrow(), it.relation);
        let relation_w = app
            .adjacent_items
            .iter()
            .map(|it| relation(it).chars().count())
            .max()
            .unwrap_or(0);
        let kind_w = app
            .adjacent_items
            .iter()
            .map(|it| it.kind.chars().count())
            .max()
            .unwrap_or(0);
        app.adjacent_items
            .iter()
            .map(|it| {
                let location = match &it.namespace {
                    Some(ns) if !ns.is_empty() => format!("{ns}/{}", it.name),
                    _ => it.name.clone(),
                };
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{:<relation_w$}  ", relation(it)), theme::dim()),
                    Span::styled(
                        format!("{:<kind_w$}  ", it.kind),
                        Style::default().fg(theme::text()),
                    ),
                    Span::styled(location, Style::default().fg(theme::text())),
                ]))
            })
            .collect()
    };
    let title = format!(
        " {} [{}] {} ",
        app.adjacent_title,
        app.adjacent_items.len(),
        if app.can_discover_children() {
            "(c discover children)"
        } else {
            ""
        },
    );
    render_framed_list(
        frame,
        show_scrollbars,
        area,
        items,
        Span::styled(title, theme::title()),
        &mut app.adjacent_state,
    );
}

/// Xray hierarchical tree (owner → children → containers).
pub(super) fn draw_rbac(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    if app.rbac.pending {
        frame.render_widget(
            Paragraph::new("Reading RBAC data...").block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(app.rbac.document.title.clone()),
            ),
            area,
        );
    } else if matches!(app.rbac.query, Some(crate::app::rbac::Query::Subjects(_))) {
        let mut items: Vec<ListItem> = app
            .rbac
            .subjects
            .iter()
            .map(|(s, count)| ListItem::new(format!("{}    {count} binding(s)", s.label())))
            .collect();
        if items.is_empty() {
            items.push(ListItem::new("No subjects found in the data read."));
        }
        let warning_height = if app.rbac.warnings.is_empty() { 0 } else { 3 };
        let areas =
            Layout::vertical([Constraint::Length(warning_height), Constraint::Min(0)]).split(area);
        if warning_height > 0 {
            frame.render_widget(
                Paragraph::new(format!("INCOMPLETE: {}", app.rbac.warnings.join("; ")))
                    .wrap(ratatui::widgets::Wrap { trim: false })
                    .style(Style::default().fg(theme::yellow())),
                areas[0],
            );
        }
        render_framed_list(
            frame,
            show_scrollbars,
            areas[1],
            items,
            Span::styled(format!(" {} ", app.rbac.document.title), theme::title()),
            &mut app.rbac.selection,
        );
    } else {
        draw_scrollable(
            frame,
            show_scrollbars,
            false,
            &mut app.rbac.document,
            area,
            theme::sky(),
        );
    }
}

pub(super) fn draw_xray(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let glyph = |kind: &str| match kind {
        "deployment" => ("◈", theme::blue()),
        "replicaset" => ("◇", theme::sapphire()),
        "statefulset" => ("◈", theme::mauve()),
        "daemonset" => ("◈", theme::pink()),
        "pod" => ("●", theme::green()),
        "container" => ("▪", theme::teal()),
        _ => ("◆", theme::peach()),
    };
    let items: Vec<ListItem> = app
        .xray_items
        .iter()
        .map(|it| {
            let (g, color) = glyph(&it.kind);
            let indent = "  ".repeat(it.depth);
            let label = it.container.clone().unwrap_or_else(|| it.name.clone());
            let mut spans = vec![
                Span::raw(indent),
                Span::styled(format!("{g} "), Style::default().fg(color)),
                Span::styled(label, Style::default().fg(theme::text())),
            ];
            if !it.status.is_empty() {
                let sc = theme::status_color(&it.status);
                spans.push(Span::styled(
                    format!("  {}", it.status),
                    Style::default().fg(sc),
                ));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let title = format!(" Xray [{}] ", app.xray_items.len());
    render_framed_list(
        frame,
        show_scrollbars,
        area,
        items,
        Span::styled(title, theme::title()),
        &mut app.xray_state,
    );
}

pub(super) fn draw_fleet(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    use crate::fleet::FleetStatus;
    let items: Vec<ListItem> = app
        .fleet_rows
        .iter()
        .map(|r| {
            let (glyph, gcolor) = match &r.status {
                FleetStatus::Connecting => ("◐", theme::overlay1()),
                FleetStatus::Error(_) => ("●", theme::red()),
                FleetStatus::Ok if r.is_healthy() => ("●", theme::green()),
                FleetStatus::Ok => ("●", theme::yellow()),
            };
            let mut spans = vec![
                Span::styled(format!("{glyph} "), Style::default().fg(gcolor)),
                Span::styled(
                    format!("{:<26}", truncate_cols(&r.context, 26)),
                    Style::default().fg(theme::text()),
                ),
            ];
            match &r.status {
                FleetStatus::Connecting => {
                    spans.push(Span::styled("connecting…", theme::dim()));
                }
                FleetStatus::Error(e) => {
                    spans.push(Span::styled(
                        format!("error: {e}"),
                        Style::default().fg(theme::red()),
                    ));
                }
                FleetStatus::Ok => {
                    let nodes_color = if r.nodes_ready == r.nodes_total {
                        theme::green()
                    } else {
                        theme::red()
                    };
                    let pods_color = if r.pods_unhealthy == 0 {
                        theme::subtext0()
                    } else {
                        theme::red()
                    };
                    spans.push(Span::styled(
                        format!("{:<12}", truncate_cols(&r.version, 12)),
                        theme::dim(),
                    ));
                    spans.push(Span::styled(
                        format!("nodes {}/{}", r.nodes_ready, r.nodes_total),
                        Style::default().fg(nodes_color),
                    ));
                    spans.push(Span::styled(
                        format!("   pods {}✗/{}", r.pods_unhealthy, r.pods_total),
                        Style::default().fg(pods_color),
                    ));
                    match r.flux_failed {
                        Some(0) => spans.push(Span::styled(
                            "   flux ok".to_string(),
                            Style::default().fg(theme::green()),
                        )),
                        Some(n) => spans.push(Span::styled(
                            format!("   flux {n}✗"),
                            Style::default().fg(theme::red()),
                        )),
                        None => spans.push(Span::styled("   flux —".to_string(), theme::dim())),
                    }
                    match r.argocd_degraded {
                        Some(0) => spans.push(Span::styled(
                            "   argo ok".to_string(),
                            Style::default().fg(theme::green()),
                        )),
                        Some(n) => spans.push(Span::styled(
                            format!("   argo {n}✗"),
                            Style::default().fg(theme::red()),
                        )),
                        None => spans.push(Span::styled("   argo —".to_string(), theme::dim())),
                    }
                    let (pol, pc) = if r.readonly {
                        ("   read-only", theme::yellow())
                    } else {
                        ("   write", theme::overlay1())
                    };
                    spans.push(Span::styled(pol.to_string(), Style::default().fg(pc)));
                }
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let title = format!(" Fleet [{}] ", app.fleet_rows.len());
    render_framed_list(
        frame,
        show_scrollbars,
        area,
        items,
        Span::styled(title, theme::title()),
        &mut app.fleet_state,
    );
}

/// Explain-unhealthy view: a ranked, evidence-backed list of findings for the
/// selected object. Lines carrying a navigation target are marked with a `→`.
/// Render a list of [`crate::explain::Finding`]s (shared by the explain and
/// GitOps views): coloured by level, indented, with a `→` on lines that carry
/// a jump target — `jumps` says which rows have one, since a view may know of
/// jumps its findings do not carry. Shows `empty_msg` while the findings are
/// still gathering. With `wrap`, a finding wider than the list folds onto
/// further rows indented under its first, so the selection still covers the
/// whole finding.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_findings(
    frame: &mut Frame,
    show_scrollbars: bool,
    wrap: bool,
    scroll: &mut crate::app::FindingsScroll,
    area: Rect,
    title: Line<'static>,
    findings: &[crate::explain::Finding],
    jumps: &dyn Fn(usize, &crate::explain::Finding) -> bool,
    marked: &dyn Fn(usize) -> bool,
    empty_msg: &str,
    state: &mut ListState,
) {
    use crate::explain::Level;
    let color = |level: Level| match level {
        Level::Heading => theme::yellow(),
        Level::Info => theme::text(),
        Level::Good => theme::green(),
        Level::Warn => theme::peach(),
        Level::Critical => theme::red(),
        Level::Evidence => theme::subtext0(),
    };

    // Inside the border and the two-column highlight gutter.
    let text_width = usize::from(area.width.saturating_sub(4));
    let visible = usize::from(area.height.saturating_sub(2)).max(1);
    let rows: Vec<Vec<Line>> = if findings.is_empty() {
        vec![vec![Line::from(Span::styled(
            empty_msg.to_string(),
            theme::dim(),
        ))]]
    } else {
        findings
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let is_marked = marked(i);
                let indent = "  ".repeat(f.indent as usize);
                let style = if is_marked {
                    Style::default()
                        .fg(theme::mark())
                        .add_modifier(Modifier::BOLD)
                } else {
                    match f.level {
                        Level::Heading => Style::default()
                            .fg(color(f.level))
                            .add_modifier(Modifier::BOLD),
                        _ => Style::default().fg(color(f.level)),
                    }
                };
                let prefix_span = || {
                    if is_marked && f.indent >= 1 {
                        Span::styled(
                            format!("{}✓ ", "  ".repeat((f.indent - 1) as usize)),
                            Style::default()
                                .fg(theme::mark())
                                .add_modifier(Modifier::BOLD),
                        )
                    } else if is_marked {
                        Span::styled(
                            "✓ ",
                            Style::default()
                                .fg(theme::mark())
                                .add_modifier(Modifier::BOLD),
                        )
                    } else {
                        Span::raw(indent.clone())
                    }
                };
                let mut spans = vec![Span::styled(f.text.clone(), style)];
                if jumps(i, f) {
                    spans.push(Span::styled("  →", theme::dim()));
                }
                if !wrap {
                    spans.insert(0, prefix_span());
                    return vec![Line::from(spans)];
                }
                let hanging = format!("{indent}  ");
                let rows = wrap_line(Line::from(spans), text_width.saturating_sub(hanging.len()));
                rows.into_iter()
                    .enumerate()
                    .map(|(row, mut line)| {
                        let prefix = if row == 0 {
                            prefix_span()
                        } else {
                            Span::raw(hanging.clone())
                        };
                        line.spans.insert(0, prefix);
                        line
                    })
                    .collect()
            })
            .collect()
    };
    // A finding taller than the list shows the window `j`/`k` scrolled to;
    // the list itself only scrolls between findings.
    scroll.heights = rows.iter().map(Vec::len).collect();
    scroll.visible = visible;
    let selected = state.selected();
    let skip = scroll.skip_for(selected, findings);
    let items: Vec<ListItem> = rows
        .into_iter()
        .enumerate()
        .map(|(i, lines)| {
            if Some(i) == selected && lines.len() > visible {
                ListItem::new(
                    lines
                        .into_iter()
                        .skip(skip)
                        .take(visible)
                        .collect::<Vec<_>>(),
                )
            } else {
                ListItem::new(lines)
            }
        })
        .collect();

    render_framed_list_rows(
        frame,
        show_scrollbars,
        area,
        items,
        title,
        state,
        &scroll.heights,
        skip,
    );
}

pub(super) fn draw_explain(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let title = if app.explain_items.is_empty() {
        format!(" {} ", app.explain_title)
    } else {
        format!(
            " {} ({} findings) ",
            app.explain_title,
            app.explain_items.len()
        )
    };
    draw_findings(
        frame,
        show_scrollbars,
        app.findings_wrap,
        &mut app.findings_scroll,
        area,
        Line::from(Span::styled(title, theme::title())),
        &app.explain_items,
        &|_, f| f.target.is_some(),
        &|_| false,
        "gathering evidence…",
        &mut app.explain_state,
    );
}

pub(super) fn draw_argocd(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let mut hint_parts = vec!["c children"];
    if app.argocd_has_managed_resources() {
        hint_parts.push("space mark");
    }
    if app.argocd_can_act() {
        hint_parts.push("t actions");
    }
    if app.argocd_can_selective_sync() {
        hint_parts.push("s sync selected");
    }
    let mut title_spans = vec![Span::styled(
        format!(" {} ", app.argocd_title),
        theme::title(),
    )];
    if !app.argocd_marked.is_empty() {
        title_spans.push(Span::styled(
            format!("✓{} ", app.argocd_marked.len()),
            Style::default()
                .fg(theme::mark())
                .add_modifier(Modifier::BOLD),
        ));
    }
    title_spans.push(Span::styled(
        format!("({}) ", hint_parts.join(" · ")),
        theme::title(),
    ));
    let title = Line::from(title_spans);
    let jumps: Vec<bool> = (0..app.argocd_items.len())
        .map(|i| app.argocd_row_jumps(i))
        .collect();
    let marked: Vec<bool> = (0..app.argocd_items.len())
        .map(|i| app.argocd_row_marked(i))
        .collect();
    draw_findings(
        frame,
        show_scrollbars,
        app.findings_wrap,
        &mut app.findings_scroll,
        area,
        title,
        &app.argocd_items,
        &|i, _| jumps[i],
        &|i| marked[i],
        "reading the Application…",
        &mut app.argocd_state,
    );
}

pub(super) fn draw_gitops(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let title = format!(" {} ", app.gitops_title);
    draw_findings(
        frame,
        show_scrollbars,
        app.findings_wrap,
        &mut app.findings_scroll,
        area,
        Line::from(Span::styled(title, theme::title())),
        &app.gitops_items,
        &|_, f| f.target.is_some(),
        &|_| false,
        "following the reconciliation chain…",
        &mut app.gitops_state,
    );
}

/// The PVC browser: local files on the left, the volume on the right, one
/// cursor per pane and a copy that always runs from the focused pane into the
/// other one.
pub(super) fn draw_pvc_explore(frame: &mut Frame, app: &mut App, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area);

    let local_title = format!(" local · {} ", app.pvc.local_path.display());
    let mut remote_title = format!(" {} · {} ", app.pvc.claim, app.pvc.remote_path);
    if let Some(mount) = &app.pvc.mount {
        if mount.helper {
            remote_title.push_str("· helper pod ");
        } else {
            remote_title.push_str(&format!("· via {} ", mount.pod));
        }
        if mount.read_only {
            remote_title.push_str("· read-only ");
        }
    }
    if app.pvc.loading {
        remote_title.push_str("· loading… ");
    }

    // A copy in flight replaces its row's size with a bar. Looked up per
    // pane *and* directory, so a copy out of a directory the browser has
    // since left does not leave a bar on a same-named row here.
    let local_dir = app.pvc.local_path.to_string_lossy().into_owned();
    let local_items = pvc_pane_items(
        &app.pvc.local,
        app.pvc.local_error.as_deref(),
        cols[0].width,
        app.pvc.local_truncated,
        &app.pane_transfers(Pane::Local, &local_dir),
    );
    let remote_items = pvc_pane_items(
        &app.pvc.remote,
        app.pvc.remote_error.as_deref(),
        cols[1].width,
        app.pvc.truncated,
        &app.pane_transfers(Pane::Remote, app.pvc.current_dir()),
    );
    let focus = app.pvc.focus;

    render_pvc_pane(
        frame,
        cols[0],
        local_items,
        local_title,
        &mut app.pvc.local_state,
        focus == Pane::Local,
    );
    render_pvc_pane(
        frame,
        cols[1],
        remote_items,
        remote_title,
        &mut app.pvc.remote_state,
        focus == Pane::Remote,
    );
}

fn render_pvc_pane(
    frame: &mut Frame,
    area: Rect,
    items: Vec<ListItem<'static>>,
    title: String,
    state: &mut ListState,
    focused: bool,
) {
    let (border, title_style) = if focused {
        (theme::border_focused(), theme::title())
    } else {
        (theme::border(), theme::dim())
    };
    let list = List::new(items)
        .highlight_style(if focused {
            theme::selected_row()
        } else {
            // The unfocused pane keeps its cursor visible but quiet, so you
            // can see where a copy would land without it competing for
            // attention with the pane you are driving.
            Style::default().add_modifier(Modifier::REVERSED)
        })
        .highlight_symbol("▌ ")
        .highlight_spacing(HighlightSpacing::Always)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(border)
                .title(Span::styled(title, title_style)),
        );
    frame.render_stateful_widget(list, area, state);
}

/// One pane's rows. Sizes are right-aligned against the pane width so both
/// sides line up as a pair of columns rather than two ragged lists.
fn pvc_pane_items(
    entries: &[crate::pvcexplore::Entry],
    error: Option<&str>,
    width: u16,
    truncated: bool,
    copying: &[(&str, u64, u64)],
) -> Vec<ListItem<'static>> {
    use crate::pvcexplore::EntryKind;

    if let Some(e) = error {
        let lines: Vec<_> = Text::from(e.to_string())
            .lines
            .into_iter()
            .flat_map(|line| wrap_line(line, usize::from(width.saturating_sub(4)).max(1)))
            .collect();
        return vec![ListItem::new(
            Text::from(lines).style(Style::default().fg(theme::red())),
        )];
    }
    if entries.is_empty() {
        return vec![ListItem::new(Line::from(Span::styled(
            "empty".to_string(),
            theme::dim(),
        )))];
    }
    // 2 borders + the 2-cell highlight symbol.
    let inner = usize::from(width).saturating_sub(4);
    let size_width = 8usize;
    let name_width = inner.saturating_sub(size_width + 1).max(4);

    let mut items: Vec<ListItem<'static>> = entries
        .iter()
        .map(|e| {
            let (label, color) = match e.kind {
                EntryKind::Dir => (format!("{}/", e.name), theme::sapphire()),
                EntryKind::Link if !e.link_target.is_empty() => {
                    (format!("{} → {}", e.name, e.link_target), theme::teal())
                }
                EntryKind::Link => (e.name.clone(), theme::teal()),
                EntryKind::File => (e.name.clone(), theme::text()),
            };
            // Padded by terminal columns, not characters: a CJK filename is
            // twice as wide as it is long, and `{:<n}` would push the size
            // column through the pane border.
            let label = clip_to_width(&label, name_width);
            let pad = name_width.saturating_sub(label.width());
            let size = match (e.kind, e.size) {
                (EntryKind::Dir, _) => String::new(),
                (_, Some(bytes)) => crate::pvcexplore::human_size(bytes),
                // Nothing could stat it — not the same as an empty file.
                (_, None) => "?".to_string(),
            };
            let name = Span::styled(
                format!("{label}{:pad$}", "", pad = pad),
                Style::default().fg(color),
            );
            // A copy of this entry is running: the size is what the bar
            // measures against, so the bar goes where the size was. Both
            // halves together are exactly `size_width` columns, so the rows
            // around it stay aligned.
            match copying.iter().find(|(n, _, _)| *n == e.name) {
                Some(&(_, done, total)) => {
                    let (fill, track) = crate::pvcexplore::progress_bar(done, total, size_width);
                    ListItem::new(Line::from(vec![
                        name,
                        Span::raw(" "),
                        Span::styled(fill, Style::default().fg(theme::peach())),
                        Span::styled(track, Style::default().fg(theme::surface1())),
                    ]))
                }
                None => ListItem::new(Line::from(vec![
                    name,
                    Span::styled(format!(" {size:>size_width$}"), theme::dim()),
                ])),
            }
        })
        .collect();
    if truncated {
        // Not "N more": both panes stop at the cap without counting past it —
        // the volume side because `head` closes the pipe inside the container.
        items.push(ListItem::new(Line::from(Span::styled(
            format!(
                "… showing the first {} entries",
                crate::pvcexplore::MAX_ENTRIES
            ),
            Style::default().fg(theme::peach()),
        ))));
    }
    items
}

/// Session-local timeline: the state changes observed for one object while
/// sofka has been watching, oldest first.
pub(super) fn draw_timeline(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    use crate::timeline::Level;
    let color = |level: Level| match level {
        Level::Info => theme::text(),
        Level::Good => theme::green(),
        Level::Warn => theme::peach(),
        Level::Bad => theme::red(),
    };
    let (target, entries) = match &app.timeline_target {
        Some((plural, rk)) => (rk.clone(), app.timeline.entries(plural, rk)),
        None => (String::new(), None),
    };
    let count = entries.map(|e| e.len()).unwrap_or(0);

    let items: Vec<ListItem> = match entries {
        Some(e) if !e.is_empty() => e
            .iter()
            .map(|entry| {
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("{}  ", crate::timeline::clock(entry.at)),
                        theme::dim(),
                    ),
                    Span::styled(entry.text.clone(), Style::default().fg(color(entry.level))),
                ]))
            })
            .collect(),
        _ => vec![ListItem::new(Line::from(Span::styled(
            "no changes observed yet — the timeline records what happens while sofka watches",
            theme::dim(),
        )))],
    };

    let title = format!(" {target} — timeline  ({count} events · session-local) ");
    render_framed_list(
        frame,
        show_scrollbars,
        area,
        items,
        Span::styled(title, theme::title()),
        &mut app.timeline_state,
    );
}

/// Pulse dashboard: cluster-health tiles.
pub(super) fn draw_pulse(frame: &mut Frame, app: &App, area: Rect) {
    let p = &app.pulse;
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area);
    let cols = |r: Rect| {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(34),
                Constraint::Percentage(33),
                Constraint::Percentage(33),
            ])
            .split(r)
    };
    let top = cols(rows[0]);
    let bot = cols(rows[1]);

    gauge_tile(frame, top[0], "Nodes Ready", p.nodes_ready, p.nodes_total);
    pods_tile(frame, top[1], p);
    gauge_tile(
        frame,
        top[2],
        "Deployments",
        p.deploys_ready,
        p.deploys_total,
    );
    gauge_tile(frame, bot[0], "StatefulSets", p.sts_ready, p.sts_total);
    gauge_tile(frame, bot[1], "DaemonSets", p.ds_ready, p.ds_total);
    counts_tile(frame, bot[2], p);
}

fn gauge_tile(frame: &mut Frame, area: Rect, label: &str, ready: usize, total: usize) {
    let ratio = if total == 0 {
        1.0
    } else {
        ready as f64 / total as f64
    };
    let color = if total == 0 {
        theme::overlay1()
    } else if ready == total {
        theme::green()
    } else if ratio >= 0.5 {
        theme::yellow()
    } else {
        theme::red()
    };
    let g = Gauge::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(theme::border())
                .title(Span::styled(format!(" {label} "), theme::title())),
        )
        .gauge_style(Style::default().fg(color).bg(theme::surface0()))
        .ratio(ratio.clamp(0.0, 1.0))
        .label(format!("{ready}/{total}"));
    frame.render_widget(g, area);
}

fn pods_tile(frame: &mut Frame, area: Rect, p: &crate::store::Pulse) {
    let row = |label: &str, n: usize, color| {
        Line::from(vec![
            Span::styled(format!("  {label:<11}"), Style::default().fg(color)),
            Span::styled(n.to_string(), Style::default().fg(theme::text())),
        ])
    };
    let lines = vec![
        row("Running", p.pods_running, theme::green()),
        row("Pending", p.pods_pending, theme::yellow()),
        row("Failed", p.pods_failed, theme::red()),
        row("Succeeded", p.pods_succeeded, theme::blue()),
        row("Total", p.pods_total, theme::subtext0()),
    ];
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(theme::border())
                .title(Span::styled(" Pods ", theme::title())),
        ),
        area,
    );
}

fn counts_tile(frame: &mut Frame, area: Rect, p: &crate::store::Pulse) {
    let lines = vec![
        Line::from(vec![
            Span::styled("  PVCs Bound  ", Style::default().fg(theme::teal())),
            Span::styled(
                format!("{}/{}", p.pvc_bound, p.pvc_total),
                Style::default().fg(theme::text()),
            ),
        ]),
        Line::from(vec![
            Span::styled("  Jobs        ", Style::default().fg(theme::mauve())),
            Span::styled(p.jobs_total.to_string(), Style::default().fg(theme::text())),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(theme::border())
                .title(Span::styled(" Storage / Batch ", theme::title())),
        ),
        area,
    );
}
