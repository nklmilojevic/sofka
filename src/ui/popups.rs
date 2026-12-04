//! Popups, modals, pickers, menus, command palette, plugin forms, and drain dialog.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, HighlightSpacing, List, ListItem, ListState, Paragraph,
    Sparkline,
};
use unicode_width::UnicodeWidthStr;

use super::ansi::{clip_to_width, wrap_line};
use super::draw_border_scrollbar;
use super::header::{confirm_action_hint, context_badge_span, key_hint, literal_hint, spaced};
use crate::app::{App, DEFAULT_SORT_LABEL, Mode, SuggestKind, TRANSFER_MENU_ITEMS};
use crate::keymap::Action;
use crate::text::ellipsize as truncate_cols;
use crate::theme;

pub(super) fn draw_plugin_activity(frame: &mut Frame, app: &mut App) {
    let toggle = app
        .keymap
        .label(app.key_scope(), Action::PluginActivity)
        .to_string();
    let Some(activity) = &mut app.plugin_activity else {
        return;
    };
    if !activity.visible {
        return;
    }
    activity.refresh();
    let viewport = frame.area();
    let area = centered_rect_exact(
        viewport.width.saturating_sub(4).min(100),
        viewport.height.saturating_sub(4).min(18),
        viewport,
    );
    let elapsed = activity
        .finished
        .unwrap_or_else(|| activity.started.elapsed());
    let spinner = if activity.finished.is_some() {
        "■"
    } else {
        ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]
            [(elapsed.as_millis() / 100 % 10) as usize]
    };
    let dropped = if activity.dropped > 0 {
        " · older tail discarded"
    } else {
        ""
    };
    let title = format!(
        " {spinner} {} · {:.1}s{dropped} ",
        activity.view.title,
        elapsed.as_secs_f64()
    );
    let action = if activity.result.is_some() {
        "Enter report"
    } else {
        "Ctrl+C cancel"
    };
    let hint = format!(" {toggle} toggle · Esc hide · {action} · ↑↓ scroll · G follow ");
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::title())
        .title(title)
        .title_bottom(hint);
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    activity
        .view
        .set_viewport(inner.width as usize, inner.height as usize);
    if activity.follow {
        activity.view.scroll_to_bottom();
    }
    if activity.view.lines.is_empty() {
        frame.render_widget(
            Paragraph::new(if activity.finished.is_some() {
                "(no diagnostics)"
            } else {
                "Waiting for plugin diagnostics…"
            })
            .style(theme::dim()),
            inner,
        );
    } else {
        let lines: Vec<Line> = activity
            .view
            .lines
            .iter()
            .skip(activity.view.scroll)
            .take(inner.height as usize)
            .map(|s| Line::raw(s.as_str()))
            .collect();
        frame.render_widget(
            Paragraph::new(lines).scroll((0, activity.view.hscroll.min(u16::MAX as usize) as u16)),
            inner,
        );
    }
}

pub(super) fn draw_namespaces(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let names = app.filtered_namespaces();
    let browsing = app.ns_filter.is_empty();
    let shortcut = |n: &str| -> Option<String> {
        if !browsing {
            return None;
        }
        let action = if n == "<all>" {
            Action::AllNamespaces
        } else {
            let index = app
                .namespace_favorites
                .iter()
                .position(|favorite| favorite == n)?;
            *Action::FAVORITE_NAMESPACES.get(index)?
        };
        Some(format!("[{}]", app.keymap.label("table", action)))
    };
    let shortcut_width = names
        .iter()
        .filter_map(|n| shortcut(n))
        .map(|label| label.width())
        .max()
        .unwrap_or(0);
    let items: Vec<Text> = names
        .iter()
        .map(|n| {
            let mut spans = Vec::new();
            if shortcut_width > 0 {
                let label = shortcut(n).unwrap_or_default();
                spans.push(Span::styled(
                    format!(
                        "{label}{} ",
                        " ".repeat(shortcut_width.saturating_sub(label.width()))
                    ),
                    theme::dim(),
                ));
            }
            if n == "<all>" {
                spans.push(Span::styled(n.clone(), Style::default().fg(theme::teal())));
            } else {
                // Only tag favourites/recents while browsing (the pinned ordering);
                // a filtered list is ranked by match, so a tag there would mislead.
                let (tag, color) = if !browsing {
                    ("", theme::text())
                } else if app.is_favorite_namespace(n) {
                    ("★ ", theme::yellow())
                } else if app.is_recent_namespace(n) {
                    ("· ", theme::sky())
                } else {
                    ("  ", theme::text())
                };
                spans.push(Span::styled(tag.to_string(), theme::dim()));
                spans.push(Span::styled(n.clone(), Style::default().fg(color)));
            }
            let current = if app.namespace.is_empty() {
                n == "<all>"
            } else {
                n == &app.namespace
            };
            let context_default = n == &app.cluster.default_namespace;
            let label = match (current, context_default) {
                (true, true) => " (current, context default)",
                (true, false) => " (current)",
                (false, true) => " (context default)",
                (false, false) => "",
            };
            spans.push(Span::styled(label, theme::dim()));
            Text::from(Line::from(spans))
        })
        .collect();
    // Show the type-to-filter buffer in the title so it reads like an input.
    let title = if app.ns_filter.is_empty() {
        " Namespaces (★ favorites and recent) ".to_string()
    } else {
        format!(" Namespaces · /{}_ ", app.ns_filter)
    };
    app.picker_page_items = render_popup_list(
        frame,
        show_scrollbars,
        area,
        (70, 60),
        items,
        Span::styled(title, theme::title()),
        &mut app.ns_state,
    );
}

pub(super) fn draw_contexts(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let current = app.cluster.context.clone();
    let items: Vec<Text> = app
        .filtered_contexts()
        .iter()
        .map(|c| {
            let marker = if *c == current { "● " } else { "  " };
            // Fleet membership (`space` toggles) in the bulk-mark style.
            let fleet = if app.is_fleet_context(c) {
                "✓ "
            } else {
                "  "
            };
            let mut line = Line::from(vec![
                Span::styled(fleet, Style::default().fg(theme::mark())),
                Span::styled(
                    format!("{marker}{c}"),
                    Style::default().fg(if *c == current {
                        theme::green()
                    } else {
                        theme::text()
                    }),
                ),
            ]);
            if let Some(badge) = app
                .ctx_badges
                .get(c)
                .and_then(|badge| context_badge_span(app, badge, usize::MAX))
            {
                line.push_span(Span::raw("  "));
                line.push_span(badge);
            }
            Text::from(line)
        })
        .collect();
    // While typing, show the filter buffer in the title so it reads like an
    // input.
    let title = if app.ctx_filtering {
        format!(" Contexts · /{}_ ", app.ctx_filter)
    } else if !app.ctx_filter.is_empty() {
        format!(" Contexts · /{} ", app.ctx_filter)
    } else {
        " Contexts (type to filter) ".to_string()
    };
    app.picker_page_items = render_popup_list(
        frame,
        show_scrollbars,
        area,
        (50, 60),
        items,
        Span::styled(title, theme::title()),
        &mut app.ctx_state,
    );
}

/// Sort-column picker (`S`): the default ordering pinned first, then the
/// displayed columns in table order (so it doubles as a column reference).
/// The active sort is marked with its direction arrow in the sorter color.
pub(super) fn draw_sort_picker(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let active = app.sort_column.and_then(|i| {
        app.display_headers()
            .get(i)
            .cloned()
            .map(|h| (h, app.sort_desc))
    });
    let items: Vec<Text> = app
        .filtered_sort_entries()
        .iter()
        .map(|e| {
            if e == DEFAULT_SORT_LABEL {
                return Text::from(Span::styled(e.clone(), Style::default().fg(theme::teal())));
            }
            match &active {
                Some((h, desc)) if h == e => Text::from(Span::styled(
                    format!("{e}{}", if *desc { " ↓" } else { " ↑" }),
                    Style::default().fg(theme::sorter()),
                )),
                _ => Text::from(Span::styled(e.clone(), Style::default().fg(theme::text()))),
            }
        })
        .collect();
    // Show the type-to-filter buffer in the title so it reads like an input.
    let title = if app.sort_picker_filter.is_empty() {
        " Sort by ".to_string()
    } else {
        format!(" Sort by · /{}_ ", app.sort_picker_filter)
    };
    app.picker_page_items = render_popup_list(
        frame,
        show_scrollbars,
        area,
        (40, 60),
        items,
        Span::styled(title, theme::title()),
        &mut app.sort_picker_state,
    );
}

/// Copy-field picker (`Y`): each displayed column of the selected row with
/// its full value; ⏎ copies the value to the clipboard. Headers are padded
/// to a common width so the values read as a column.
pub(super) fn draw_copy_picker(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let entries = app.filtered_copy_entries();
    let pad = entries
        .iter()
        .map(|(h, _)| h.chars().count())
        .max()
        .unwrap_or(0);
    let items: Vec<Text> = entries
        .iter()
        .map(|(h, v)| {
            Text::from(Line::from(vec![
                Span::styled(format!("{h:<pad$}  "), Style::default().fg(theme::teal())),
                Span::styled(v.clone(), Style::default().fg(theme::text())),
            ]))
        })
        .collect();
    // Show the type-to-filter buffer in the title so it reads like an input.
    let title = if app.copy_picker_filter.is_empty() {
        " Copy ".to_string()
    } else {
        format!(" Copy · /{}_ ", app.copy_picker_filter)
    };
    app.picker_page_items = render_popup_list(
        frame,
        show_scrollbars,
        area,
        (60, 60),
        items,
        Span::styled(title, theme::title()),
        &mut app.copy_picker_state,
    );
}

/// Flux suspend/resume / CronJob trigger action menu (`t`). Deliberately a
/// menu rather than a single-key toggle, so acting on a live resource always
/// takes an explicit, visible choice.
pub(super) fn draw_flux_menu(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let title = if !app.action_menu_selective.is_empty() {
        let parent = app
            .action_menu_targets
            .first()
            .map(|(name, _)| name.as_str())
            .unwrap_or_default();
        let scope = match app.action_menu_selective.as_slice() {
            [one] => one.label(),
            many => format!("{} resources", many.len()),
        };
        format!(" Sync in {parent}: {scope} ")
    } else {
        let target = if let [(name, _)] = app.action_menu_targets.as_slice() {
            name.clone()
        } else {
            let plural = app
                .action_menu_kind
                .as_ref()
                .map(|k| k.ar.plural.as_str())
                .unwrap_or(&app.kind_plural);
            format!("{} marked {plural}", app.action_menu_targets.len())
        };
        format!(" {}: {target} ", app.action_menu_subject())
    };
    let items: Vec<Text> = app
        .action_menu_items()
        .iter()
        .map(|label| {
            let color = match *label {
                "Suspend" | "Sync with prune" | "Sync selected with prune" => theme::peach(),
                "Resume" | "Trigger now" | "Sync now" | "Sync selected" => theme::green(),
                _ => theme::overlay1(),
            };
            Text::from(Span::styled(*label, Style::default().fg(color)))
        })
        .collect();
    let percent = if app.action_menu_selective.is_empty() {
        (36, 24)
    } else {
        (56, 24)
    };
    app.picker_page_items = render_popup_list(
        frame,
        show_scrollbars,
        area,
        percent,
        items,
        Span::styled(title, theme::title()),
        &mut app.flux_menu_state,
    );
}

/// Port-forward picker (`f` on a pod/service): lists the object's declared
/// ports for single-select, plus a "Custom…" entry for manual input. A
/// mapping whose local port was taken when the picker opened says `in use`.
pub(super) fn draw_port_forward_picker(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let target = app
        .pf_picker_target
        .as_ref()
        .map(|(_, name)| name.clone())
        .unwrap_or_default();
    let items: Vec<Text> = app
        .pf_picker_items
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let color = if *label == "Custom…" {
                theme::overlay1()
            } else {
                theme::green()
            };
            let mut spans = vec![Span::styled(label.as_str(), Style::default().fg(color))];
            if app.pf_picker_in_use.get(i).copied().unwrap_or(false) {
                spans.push(Span::styled(
                    "  in use",
                    Style::default().fg(theme::yellow()),
                ));
            }
            Text::from(Line::from(spans))
        })
        .collect();
    app.picker_page_items = render_popup_list(
        frame,
        show_scrollbars,
        area,
        (40, 24),
        items,
        Span::styled(format!(" Port-forward {target} "), theme::title()),
        &mut app.pf_picker_state,
    );
}

/// Pod file-transfer menu (`t` on a pod): download from or upload to the pod
/// via `kubectl cp`, then two prompts for the source and destination paths.
pub(super) fn draw_transfer_menu(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let target = match &app.transfer_target {
        Some((_, pod, Some(c))) => format!("{pod}:{c}"),
        Some((_, pod, None)) => pod.clone(),
        None => String::new(),
    };
    let items: Vec<Text> = TRANSFER_MENU_ITEMS
        .iter()
        .map(|label| {
            let color = match *label {
                "Download from pod" => theme::green(),
                "Upload to pod" => theme::peach(),
                _ => theme::overlay1(),
            };
            Text::from(Span::styled(*label, Style::default().fg(color)))
        })
        .collect();
    app.picker_page_items = render_popup_list(
        frame,
        show_scrollbars,
        area,
        (36, 24),
        items,
        Span::styled(format!(" Transfer: {target} "), theme::title()),
        &mut app.transfer_menu_state,
    );
}

pub(super) fn draw_skins(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let items: Vec<Text> = app
        .skin_list
        .iter()
        .map(|name| {
            Text::from(Span::styled(
                name.clone(),
                Style::default().fg(theme::text()),
            ))
        })
        .collect();
    app.picker_page_items = render_popup_list(
        frame,
        show_scrollbars,
        area,
        (42, 58),
        items,
        Span::styled(" Skins ", theme::title()),
        &mut app.skin_state,
    );
}

pub(super) fn draw_snapshots(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let items: Vec<Text> = app
        .snapshot_list
        .iter()
        .map(|(_, label)| {
            Text::from(Span::styled(
                label.clone(),
                Style::default().fg(theme::text()),
            ))
        })
        .collect();
    app.picker_page_items = render_popup_list(
        frame,
        show_scrollbars,
        area,
        (70, 70),
        items,
        Span::styled(" Snapshots ", theme::title()),
        &mut app.snapshot_state,
    );
}

/// Color a resource utilization percentage against the configured band: close
/// to the base (a request or, more importantly, a limit) is dangerous. A
/// missing base dims to a muted tone so it reads as "not set" rather than
/// "healthy"; a present percentage below the warning line reads green.
pub(super) fn util_color(pct: Option<i64>, band: crate::thresholds::Band) -> Color {
    use crate::thresholds::Severity;
    match pct {
        None => theme::overlay1(),
        Some(p) => match band.severity(p) {
            Some(Severity::Critical) => theme::red(),
            Some(Severity::Warn) => theme::yellow(),
            None => theme::green(),
        },
    }
}

/// Build the `%req/%lim` utilization cell for one resource, plus the color that
/// reflects the worse (limit-first) utilization. `usage` is `None` when Metrics
/// Server data is unavailable, in which case percentages cannot be computed.
pub(super) fn util_cell(
    usage: Option<i64>,
    request: Option<i64>,
    limit: Option<i64>,
    band: crate::thresholds::Band,
) -> (String, Color) {
    use crate::columns::{fmt_pct, usage_pct};
    let Some(usage) = usage else {
        return ("-/-".into(), theme::overlay1());
    };
    let req_pct = usage_pct(usage, request);
    let lim_pct = usage_pct(usage, limit);
    let text = format!("{}/{}", fmt_pct(req_pct), fmt_pct(lim_pct));
    (text, util_color(lim_pct.or(req_pct), band))
}

// Numeric column widths for the container table, shared by the header and the
// data rows so they line up exactly. `CPU%`/`MEM%` hold a `%req/%lim` pair.
const C_CPU: usize = 7;
const C_CPU_PCT: usize = 9;
const C_MEM: usize = 8;
const C_MEM_PCT: usize = 9;
const C_GAP: usize = 2;

fn container_columns_width(widths: &[usize; 8]) -> usize {
    widths.iter().sum::<usize>()
        + widths.iter().filter(|&&w| w > 0).count().saturating_sub(1) * C_GAP
}

pub(super) fn container_column_widths(app: &App, available: usize) -> [usize; 8] {
    let name_width = app
        .container_list
        .iter()
        .map(|s| s.width())
        .max()
        .unwrap_or(4)
        .clamp(8, 40);
    let state_width = app
        .container_details
        .values()
        .map(|c| c.state.width())
        .max()
        .unwrap_or(7)
        .clamp(7, 32);
    let restart_width = app
        .container_details
        .values()
        .filter_map(|c| c.restarts)
        .map(|n| n.to_string().len())
        .max()
        .unwrap_or(8)
        .max(8);
    let mut widths = [
        8,
        5,
        state_width,
        restart_width,
        C_CPU,
        C_CPU_PCT,
        C_MEM,
        C_MEM_PCT,
    ];
    for indices in [&[5, 7][..], &[4, 6][..], &[1][..]] {
        if container_columns_width(&widths) <= available {
            break;
        }
        for &i in indices {
            widths[i] = 0;
        }
    }
    if container_columns_width(&widths) > available {
        widths[2] = available
            .saturating_sub(8 + restart_width + 2 * C_GAP)
            .min(state_width);
    }
    widths[0] = 0;
    let other_width = container_columns_width(&widths);
    let gap = if other_width > 0 { C_GAP } else { 0 };
    widths[0] = available.saturating_sub(other_width + gap).min(name_width);
    widths
}

fn container_table_line(
    values: [&str; 8],
    colors: [Color; 8],
    widths: &[usize; 8],
) -> Line<'static> {
    let mut spans = Vec::new();
    for (i, &width) in widths.iter().enumerate().filter(|(_, w)| **w > 0) {
        if !spans.is_empty() {
            spans.push(Span::raw(" ".repeat(C_GAP)));
        }
        let value = truncate_cols(values[i], width);
        let padding = " ".repeat(width.saturating_sub(value.width()));
        let text = if i >= 3 {
            format!("{padding}{value}")
        } else {
            format!("{value}{padding}")
        };
        spans.push(Span::styled(text, Style::default().fg(colors[i])));
    }
    Line::from(spans)
}

fn container_detail_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let selected = app
        .container_state
        .selected()
        .and_then(|i| app.container_list.get(i));
    let Some((name, details)) =
        selected.and_then(|name| app.container_details.get(name).map(|d| (name, d)))
    else {
        return vec![Line::styled(
            if app.container_list.is_empty() {
                "No containers available."
            } else {
                "Select a container to see its details."
            },
            theme::dim(),
        )];
    };
    let [startup, readiness, liveness] = details
        .probes
        .map(|present| if present { "configured" } else { "absent" });
    [
        Line::styled(
            format!("Container: {name} ({})", details.kind),
            theme::title(),
        ),
        Line::from(format!("Image: {}", details.image)),
        Line::from(format!("Ports: {}", details.ports)),
        Line::from(format!(
            "Probes: startup={startup}, readiness={readiness}, liveness={liveness}"
        )),
    ]
    .into_iter()
    .flat_map(|line| wrap_line(line, width))
    .collect()
}

pub(super) fn draw_containers(frame: &mut Frame, app: &mut App, area: Rect) {
    if area.width < 4 || area.height < 4 {
        return;
    }
    let show_scrollbars = app.scrollbars_visible();
    let thresholds = app.resolved_thresholds();
    let qos = if app.container_qos.is_empty() {
        String::new()
    } else {
        format!(" · {}", app.container_qos)
    };
    let title = format!(" Containers{qos} ");
    let footer = spaced(key_hint(
        app,
        "containers",
        &[
            (Action::Logs, "logs"),
            (Action::PreviousLogs, "previous"),
            (Action::Shell, "shell"),
            (Action::Transfer, "transfer"),
            (Action::Debug, "debug"),
            (Action::ProviderLogs, "provider"),
        ],
    ))
    .style(theme::dim());
    let desired_width = container_columns_width(&container_column_widths(app, usize::MAX)) + 4;
    let popup_w = desired_width
        .max(84)
        .max(footer.width() + 2)
        .min(usize::from(area.width)) as u16;
    let widths = container_column_widths(app, usize::from(popup_w.saturating_sub(4)));
    let details = container_detail_lines(app, usize::from(popup_w.saturating_sub(6)));
    let rows = app.container_list.len().max(1).min(usize::from(u16::MAX)) as u16;
    let content_height = area.height.saturating_sub(3);
    let min_rows = rows.min(3).min(content_height);
    let section_gap = u16::from(
        area.height >= 16 && details.len() < usize::from(content_height.saturating_sub(min_rows)),
    );
    let content_height = content_height.saturating_sub(section_gap);
    let detail_height = details
        .len()
        .min(usize::from(content_height.saturating_sub(min_rows))) as u16;
    let trend_height = if popup_w >= 84
        && !app.container_list.is_empty()
        && content_height >= min_rows + detail_height + section_gap + 3
    {
        3
    } else {
        0
    };
    let trend_gap = if trend_height > 0 { section_gap } else { 0 };
    let list_height =
        rows.min(content_height.saturating_sub(detail_height + trend_gap + trend_height));
    let popup_h = 3 + list_height + section_gap + detail_height + trend_gap + trend_height;
    let popup = centered_rect_exact(popup_w, popup_h, area);
    clear_region(frame, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::border_focused())
        .title(Span::styled(title, theme::title()))
        .title_bottom(footer.centered());
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let [header_area, list_area, _, detail_area, _, trend_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(list_height),
        Constraint::Length(section_gap),
        Constraint::Length(detail_height),
        Constraint::Length(trend_gap),
        Constraint::Length(trend_height),
    ])
    .areas(inner);
    let header = container_table_line(
        [
            "NAME", "READY", "STATE", "RESTARTS", "CPU", "%R/L", "MEM", "%R/L",
        ],
        [theme::overlay1(); 8],
        &widths,
    );
    frame.render_widget(
        Paragraph::new(header),
        Rect {
            x: header_area.x + 2,
            width: header_area.width.saturating_sub(2),
            ..header_area
        },
    );
    let items: Vec<ListItem> = app
        .container_list
        .iter()
        .map(|container| {
            let details = app.container_details.get(container);
            let ready = match details.and_then(|d| d.ready) {
                Some(true) => "true",
                Some(false) => "false",
                None => "-",
            };
            let state = details.map(|d| d.state.as_str()).unwrap_or("Unknown");
            let restarts = details.and_then(|d| d.restarts);
            let restart_text = restarts
                .map(|n| n.to_string())
                .unwrap_or_else(|| "-".into());
            let restart_color = restarts
                .and_then(|n| i64::try_from(n).ok())
                .and_then(|n| thresholds.restarts.severity(n))
                .map(theme::severity_fg)
                .unwrap_or_else(theme::text);
            let usage = app.selected_pod_container_metrics(container);
            let (cpu, memory) = usage
                .map(|(cpu, memory)| {
                    (
                        crate::columns::fmt_cpu(cpu),
                        crate::columns::fmt_mem(memory),
                    )
                })
                .unwrap_or_else(|| ("-".into(), "-".into()));
            let res = app
                .container_resources
                .get(container)
                .cloned()
                .unwrap_or_default();
            let (cpu_pct, cpu_pct_color) = util_cell(
                usage.map(|(c, _)| c),
                res.cpu_request,
                res.cpu_limit,
                thresholds.utilization,
            );
            let (mem_pct, mem_pct_color) = util_cell(
                usage.map(|(_, m)| m),
                res.mem_request,
                res.mem_limit,
                thresholds.utilization,
            );
            ListItem::new(container_table_line(
                [
                    container,
                    ready,
                    state,
                    &restart_text,
                    &cpu,
                    &cpu_pct,
                    &memory,
                    &mem_pct,
                ],
                [
                    theme::text(),
                    match ready {
                        "true" => theme::green(),
                        "false" => theme::yellow(),
                        _ => theme::overlay1(),
                    },
                    theme::status_color(state),
                    restart_color,
                    theme::yellow(),
                    cpu_pct_color,
                    theme::teal(),
                    mem_pct_color,
                ],
                &widths,
            ))
        })
        .collect();
    let list = List::new(items)
        .highlight_style(theme::selected_row())
        .highlight_symbol("▌ ")
        .highlight_spacing(HighlightSpacing::Always);
    frame.render_stateful_widget(list, list_area, &mut app.container_state);
    app.picker_page_items = usize::from(list_area.height);
    draw_border_scrollbar(
        frame,
        show_scrollbars,
        Rect {
            y: list_area.y.saturating_sub(1),
            height: list_area.height.saturating_add(2),
            ..popup
        },
        app.container_state.offset(),
        app.container_list
            .len()
            .saturating_sub(usize::from(list_area.height)),
        usize::from(list_area.height),
        false,
    );
    frame.render_widget(
        Paragraph::new(details).style(Style::default().fg(theme::text())),
        Rect {
            x: detail_area.x + 2,
            width: detail_area.width.saturating_sub(4),
            ..detail_area
        },
    );
    if trend_height > 0 {
        draw_container_trends(
            frame,
            app,
            Rect {
                x: trend_area.x + 2,
                width: trend_area.width.saturating_sub(4),
                ..trend_area
            },
        );
    }
}

fn draw_container_trends(frame: &mut Frame, app: &App, area: Rect) {
    frame.render_widget(
        Line::styled(
            "Selected container: last 5 min, 5 s bins; · = no sample",
            theme::dim(),
        ),
        Rect::new(area.x, area.y, area.width, 1),
    );
    for (row, cpu, name, color) in [
        (1, true, "CPU", theme::yellow()),
        (2, false, "MEM", theme::teal()),
    ] {
        let bars = app.container_trend_bars(cpu);
        let maximum = bars.iter().flatten().copied().max().unwrap_or(0);
        let scale = if cpu {
            crate::columns::fmt_cpu_sample(Some(maximum as i64))
        } else if maximum == 0 {
            "0B".into()
        } else {
            crate::columns::fmt_mem(maximum as i64)
        };
        frame.render_widget(
            Line::styled(format!("{name} 0..{scale}"), theme::dim()),
            Rect::new(area.x, area.y + row, 18, 1),
        );
        let sparkline = Sparkline::default()
            .data(bars)
            .max(maximum.max(1))
            .style(Style::default().fg(color))
            .absent_value_symbol("·")
            .absent_value_style(theme::dim());
        frame.render_widget(sparkline, Rect::new(area.x + 18, area.y + row, 60, 1));
    }
}

pub(super) fn draw_prompt_popup(frame: &mut Frame, app: &mut App, _area: Rect) {
    draw_text_popup(frame, app, true);
}

pub(super) fn draw_set_image(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let items: Vec<Text> = app
        .container_list
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let img = app.image_values.get(i).map(String::as_str).unwrap_or("");
            Text::from(Line::from(vec![
                Span::styled(format!("{c}  "), Style::default().fg(theme::text())),
                Span::styled("→ ", theme::dim()),
                Span::styled(img.to_string(), Style::default().fg(theme::peach())),
            ]))
        })
        .collect();
    app.picker_page_items = render_popup_list(
        frame,
        show_scrollbars,
        area,
        (70, 60),
        items,
        Span::styled(" Set Image ", theme::title()),
        &mut app.container_state,
    );
}

pub(super) fn draw_drain(frame: &mut Frame, app: &mut App, area: Rect) {
    let styled = |text: String, style| Line::from(Span::styled(text, style));
    clear_region(frame, area);
    let review = app.drain_confirmation();
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Node drain | PgUp/PgDn: scroll ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut lines = vec![
        Line::from(format!(
            "Context: {} | {} node(s)",
            app.cluster.context,
            app.drain.targets.len()
        )),
        Line::from(""),
    ];
    let footer;
    if app.drain.started() {
        lines.extend(app.drain.message.lines().map(|line| {
            styled(
                line.to_owned(),
                if app.drain.err {
                    Style::default().fg(theme::red())
                } else {
                    Style::default().fg(theme::text())
                },
            )
        }));
        footer = vec![if app.drain.done {
            literal_hint(&[("Enter/Esc", ": close")], "")
        } else {
            literal_hint(
                &[(
                    "Esc/Ctrl-C",
                    ": cancel. Accepted requests cannot be reversed.",
                )],
                "",
            )
        }];
    } else {
        for (i, row) in app.drain.rows().into_iter().enumerate() {
            let selected = !review && app.drain.field == i;
            lines.push(styled(
                format!("{} {row}", if selected { ">" } else { " " }),
                if selected {
                    theme::selected_row()
                } else {
                    Style::default().fg(theme::text())
                },
            ));
        }
        lines.extend([
            Line::from(""),
            Line::from(
                "Grace: seconds; empty uses the pod default. Zero requests immediate termination.",
            ),
            Line::from("Timeout: 0 (unlimited), 30s, 5m, or 1h30m. One deadline covers all nodes."),
            Line::from(
                "Force does not ensure pod replacement. Nodes stay cordoned after this operation.",
            ),
        ]);
        if review {
            footer = if app.mode == Mode::Prompt {
                let mut footer: Vec<Line> =
                    format!("{}\n> {}█", app.prompt_label, app.prompt_input)
                        .lines()
                        .map(|line| Line::from(line.to_owned()))
                        .collect();
                footer.push(literal_hint(
                    &[("Enter", ": confirm"), ("Esc", ": cancel")],
                    "   ",
                ));
                footer
            } else {
                vec![
                    Line::from("Confirm drain with these options?"),
                    confirm_action_hint(app, false),
                ]
            };
        } else {
            footer = vec![
                key_hint(
                    app,
                    "drain",
                    &[
                        (Action::Down, "next"),
                        (Action::Up, "previous"),
                        (Action::Toggle, "toggle"),
                        (Action::Accept, "review"),
                        (Action::Back, "cancel"),
                    ],
                ),
                Line::from("Type to edit. Backspace: remove character. Ctrl-U: clear."),
            ];
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from("Targets:"));
    lines.extend(
        app.drain
            .targets
            .iter()
            .map(|target| Line::from(format!("  {target}"))),
    );
    let footer = if !review && !app.drain.started() && !app.drain.error.is_empty() {
        app.drain
            .error
            .lines()
            .map(|line| Line::from(line.to_owned()))
            .chain(footer)
            .collect()
    } else {
        footer
    };
    let footer_lines: Vec<_> = footer
        .into_iter()
        .flat_map(|line| wrap_line(line, usize::from(inner.width).max(1)))
        .collect();
    let footer_height = footer_lines
        .len()
        .min(usize::from(inner.height.saturating_sub(3))) as u16;
    let parts =
        Layout::vertical([Constraint::Min(0), Constraint::Length(footer_height)]).split(inner);
    if app.drain.focus_field && !review && !app.drain.started() {
        let position: usize = lines
            .iter()
            .take(2 + app.drain.field)
            .map(|line| wrap_line(line.clone(), usize::from(inner.width).max(1)).len())
            .sum();
        let row_height = wrap_line(
            lines[2 + app.drain.field].clone(),
            usize::from(inner.width).max(1),
        )
        .len();
        let bottom = position
            .saturating_add(row_height)
            .saturating_sub(usize::from(parts[0].height));
        app.drain.scroll = app.drain.scroll.min(position as u16).max(bottom as u16);
        app.drain.focus_field = false;
    }
    let lines: Vec<_> = lines
        .into_iter()
        .flat_map(|line| wrap_line(line, usize::from(parts[0].width).max(1)))
        .collect();
    let max_scroll = lines
        .len()
        .saturating_sub(usize::from(parts[0].height))
        .min(usize::from(u16::MAX)) as u16;
    app.drain.scroll = app.drain.scroll.min(max_scroll);
    frame.render_widget(
        Paragraph::new(lines).scroll((app.drain.scroll, 0)),
        parts[0],
    );
    frame.render_widget(Paragraph::new(footer_lines), parts[1]);
}

pub(super) fn draw_confirm(frame: &mut Frame, app: &mut App, _area: Rect) {
    draw_text_popup(frame, app, false);
}

pub(super) fn draw_text_popup(frame: &mut Frame, app: &mut App, input: bool) {
    let screen = frame.area();
    let bounds = centered_rect_with_min(90, 70, 0, 0, screen);
    let initial = if input {
        centered_rect_with_min(60, 34, 44, 8, bounds)
    } else {
        centered_rect_with_min(50, 20, 56, 7, bounds)
    };
    let color = if input { theme::peach() } else { theme::red() };
    let (label, scope, title, hint) = if app.command_failure_visible() {
        let failure = app.command_failure.as_ref().unwrap();
        (
            &failure.message,
            "confirm",
            " Command failed ",
            if failure.target.is_some() {
                literal_hint(
                    &[
                        ("d", " Start debug container"),
                        ("esc/enter", " dismiss"),
                        ("PgUp/PgDn", " scroll"),
                    ],
                    " · ",
                )
            } else {
                literal_hint(
                    &[("esc/enter", " dismiss"), ("PgUp/PgDn", " scroll")],
                    " · ",
                )
            },
        )
    } else if input {
        (
            &app.prompt_label,
            "prompt",
            " Input ",
            key_hint(
                app,
                "prompt",
                &[(Action::Accept, "apply"), (Action::Back, "cancel")],
            ),
        )
    } else {
        (
            &app.confirm_label,
            "confirm",
            " Confirm ",
            confirm_action_hint(app, app.confirm_allows_force_toggle()),
        )
    };
    let mut content = Text::from(label.clone()).lines;
    if input {
        content.push(Line::from(""));
        content.push(Line::from(vec![
            Span::styled("▸ ", Style::default().fg(theme::peach())),
            Span::raw(app.prompt_input.clone()),
            Span::styled("█", Style::default().fg(theme::peach())),
        ]));
    }
    let width = usize::from(initial.width.saturating_sub(2));
    let content: Vec<_> = content
        .into_iter()
        .flat_map(|line| wrap_line(line, width))
        .collect();
    let mut footer = wrap_line(hint.style(Style::default().fg(theme::yellow())), width);
    if content.len() + footer.len() + 2 > usize::from(bounds.height) {
        footer.extend(wrap_line(
            key_hint(
                app,
                scope,
                &[(Action::PageUp, "up"), (Action::PageDown, "down")],
            )
            .style(theme::dim()),
            width,
        ));
    }
    let height = (content.len() + footer.len() + 2).min(usize::from(u16::MAX)) as u16;
    let popup = centered_rect_exact(initial.width, initial.height.max(height), bounds);
    clear_region(frame, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color))
        .title(Span::styled(title, Style::default().fg(color)));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let footer_height = footer
        .len()
        .min(usize::from(inner.height.saturating_sub(1))) as u16;
    let [body, controls] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(footer_height)]).areas(inner);
    app.popup_viewport = usize::from(body.height);
    app.popup_max_scroll = content.len().saturating_sub(app.popup_viewport);
    app.popup_scroll = app.popup_scroll.min(app.popup_max_scroll);
    frame.render_widget(
        Paragraph::new(
            content
                .into_iter()
                .skip(app.popup_scroll)
                .take(app.popup_viewport)
                .collect::<Vec<_>>(),
        )
        .style(Style::default().fg(theme::text())),
        body,
    );
    frame.render_widget(Paragraph::new(footer), controls);
    draw_border_scrollbar(
        frame,
        app.scrollbars_visible(),
        popup,
        app.popup_scroll,
        app.popup_max_scroll,
        app.popup_viewport,
        false,
    );
}

pub(super) fn draw_plugin_form(frame: &mut Frame, app: &App) {
    let Some(form) = app.plugin_form.as_ref() else {
        return;
    };
    let screen = frame.area();
    let bounds = centered_rect_with_min(90, 70, 0, 0, screen);
    let initial = centered_rect_with_min(60, 0, 50, 0, bounds);
    let width = usize::from(initial.width.saturating_sub(2));
    let name_width = form
        .fields
        .iter()
        .map(|f| f.name.width())
        .max()
        .unwrap_or(0);
    let mut content = Vec::new();
    let mut focus_rows = 0..0;
    for (i, field) in form.fields.iter().enumerate() {
        let focused = i == form.focus;
        let start = content.len();
        let spec = form.spec(i);
        let mut spans = vec![
            Span::styled(
                if focused { "▸ " } else { "  " },
                Style::default().fg(theme::peach()),
            ),
            Span::styled(
                format!("{:name_width$}  ", field.name),
                if focused {
                    Style::default()
                        .fg(theme::text())
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme::text())
                },
            ),
        ];
        if form.options(i).is_some() {
            spans.push(Span::styled(
                format!("‹ {} ›", field.value),
                Style::default().fg(theme::peach()),
            ));
        } else {
            spans.push(Span::styled(
                field.value.clone(),
                Style::default().fg(theme::peach()),
            ));
            if focused {
                spans.push(Span::styled("█", Style::default().fg(theme::peach())));
            }
        }
        let range = match (spec.min, spec.max) {
            (None, None) => String::new(),
            (min, max) => format!(
                " {}..{}",
                min.map(|n| n.to_string()).unwrap_or_default(),
                max.map(|n| n.to_string()).unwrap_or_default()
            ),
        };
        let unit = if spec.kind == "duration" && !range.is_empty() {
            " seconds"
        } else {
            ""
        };
        let required = if spec.default.is_none() {
            ", required"
        } else {
            ""
        };
        spans.push(Span::styled(
            format!("  {}{range}{unit}{required}", spec.kind),
            theme::dim(),
        ));
        content.extend(wrap_line(Line::from(spans), width));
        if let Some(error) = &field.error {
            content.extend(wrap_line(
                Line::styled(
                    format!("  {:name_width$}  {error}", ""),
                    Style::default().fg(theme::red()),
                ),
                width,
            ));
        }
        if focused {
            focus_rows = start..content.len();
        }
    }
    let footer = wrap_line(
        key_hint(
            app,
            "plugin_form",
            &[
                (Action::Down, "next"),
                (Action::Up, "previous"),
                (Action::Right, "change"),
                (Action::Accept, "run"),
                (Action::Back, "cancel"),
            ],
        )
        .style(Style::default().fg(theme::yellow())),
        width,
    );
    let height = (content.len() + footer.len() + 3).min(usize::from(u16::MAX)) as u16;
    let popup = centered_rect_exact(initial.width, height, bounds);
    clear_region(frame, popup);
    let color = theme::peach();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color))
        .title(Span::styled(
            format!(" {} ", form.plugin.name),
            Style::default().fg(color),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let footer_height = footer
        .len()
        .min(usize::from(inner.height.saturating_sub(1))) as u16;
    let [body, _, controls] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(footer_height),
    ])
    .areas(inner);
    // Keep the focused field and its wrapped rows visible when the form is
    // taller than the screen.
    let skip = focus_rows
        .end
        .saturating_sub(usize::from(body.height))
        .min(focus_rows.start);
    frame.render_widget(
        Paragraph::new(content.into_iter().skip(skip).collect::<Vec<_>>()),
        body,
    );
    frame.render_widget(Paragraph::new(footer), controls);
}

pub(super) fn draw_palette(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    if app.cmd_suggestions.is_empty() {
        return;
    }
    let keys = key_hint(
        app,
        "command",
        &[
            (Action::Down, "next"),
            (Action::Up, "previous"),
            (Action::Complete, "fill"),
            (Action::Accept, "run"),
        ],
    );
    let mut full_title = keys.clone();
    full_title
        .spans
        .insert(0, Span::raw(" commands & resources ("));
    full_title.spans.push(Span::raw(") "));
    let w = area
        .width
        .saturating_sub(4)
        .min(full_title.width().saturating_add(2).max(46) as u16);
    let title_width = usize::from(w.saturating_sub(2));
    let hint = [
        full_title,
        spaced(keys),
        spaced(key_hint(app, "command", &[(Action::Accept, "run")])),
    ]
    .into_iter()
    .find(|title| title.width() <= title_width)
    .unwrap_or_else(|| Line::from(clip_to_width(" commands ", title_width)));
    let items: Vec<Text> = app
        .cmd_suggestions
        .iter()
        .map(|s| match s.kind {
            // Commands stand out (peach `:name` + a tag) so they read as actions
            // rather than resource kinds.
            SuggestKind::Command => Text::from(Line::from(vec![
                Span::styled(format!(":{}", s.label), Style::default().fg(theme::peach())),
                Span::styled("  cmd", theme::dim()),
            ])),
            SuggestKind::Resource => Text::from(Span::styled(
                s.label.clone(),
                Style::default().fg(theme::text()),
            )),
            // Argument completions echo the header colors (namespace green,
            // context mauve) with a tag, so they read as an argument choice.
            SuggestKind::Namespace => Text::from(Line::from(vec![
                Span::styled(s.label.clone(), Style::default().fg(theme::green())),
                Span::styled("  ns", theme::dim()),
            ])),
            SuggestKind::Context => Text::from(Line::from(vec![
                Span::styled(s.label.clone(), Style::default().fg(theme::mauve())),
                Span::styled("  ctx", theme::dim()),
            ])),
            SuggestKind::Layout => Text::from(Line::from(vec![
                Span::styled(s.label.clone(), Style::default().fg(theme::peach())),
                Span::styled("  layout", theme::dim()),
            ])),
            SuggestKind::ConfigArg => Text::from(Line::from(vec![
                Span::styled(s.label.clone(), Style::default().fg(theme::peach())),
                Span::styled("  config", theme::dim()),
            ])),
            SuggestKind::PreviewArg => Text::from(Line::from(vec![
                Span::styled(s.label.clone(), Style::default().fg(theme::sky())),
                Span::styled("  preview", theme::dim()),
            ])),
            // Saved bookmarks read as a distinct, high-value jump (a ★ tag).
            SuggestKind::Bookmark => Text::from(Line::from(vec![
                Span::styled(
                    format!("★ {}", s.label),
                    Style::default().fg(theme::yellow()),
                ),
                Span::styled("  bookmark", theme::dim()),
            ])),
            SuggestKind::Workspace => Text::from(Line::from(vec![
                Span::styled(format!("▦ {}", s.label), Style::default().fg(theme::sky())),
                Span::styled("  workspace", theme::dim()),
            ])),
        })
        .collect();
    let items = wrap_popup_items(&items, w);
    let shown: usize = items.iter().take(12).map(ListItem::height).sum();
    let h = shown
        .saturating_add(2)
        .min(usize::from(area.height.saturating_sub(1))) as u16;
    let rect = Rect {
        x: area.x + 1,
        y: area.y + area.height.saturating_sub(h + 1),
        width: w,
        height: h,
    };
    clear_region(frame, rect);
    let mut state = ListState::default();
    state.select(Some(app.cmd_sel));
    render_framed_list(
        frame,
        show_scrollbars,
        rect,
        items,
        hint.style(theme::title()),
        &mut state,
    );
}

/// Clear a popup region before drawing on top of it. `Clear` resets the cells
/// to the terminal default; with the skin background enabled that would punch a
/// transparent hole through the fill, so repaint `base` over the cleared cells.
pub(super) fn clear_region(frame: &mut Frame, area: Rect) {
    frame.render_widget(Clear, area);
    if let Some(bg) = theme::background() {
        frame.buffer_mut().set_style(area, Style::default().bg(bg));
    }
}

fn wrap_popup_items<'a>(items: &[Text<'a>], width: u16) -> Vec<ListItem<'a>> {
    let width = usize::from(width.saturating_sub(4));
    items
        .iter()
        .map(|item| {
            let lines: Vec<_> = item
                .lines
                .iter()
                .cloned()
                .flat_map(|line| wrap_line(line, width))
                .collect();
            ListItem::new(lines).style(item.style)
        })
        .collect()
}

pub(super) fn render_popup_list<'a, T>(
    frame: &mut Frame,
    show_scrollbars: bool,
    area: Rect,
    percent: (u16, u16),
    items: Vec<Text<'a>>,
    title: T,
    state: &mut ListState,
) -> usize
where
    T: Into<Line<'a>>,
{
    let area = centered_rect_with_min(90, 80, 0, 0, area);
    let initial = centered_rect_with_min(percent.0, percent.1, 32, 8, area);
    let title = title.into();
    let title_overflows = title.width() > usize::from(initial.width.saturating_sub(2));
    let title_rows = |width: u16| {
        if title_overflows {
            wrap_line(title.clone(), usize::from(width.saturating_sub(2)))
        } else {
            Vec::new()
        }
    };
    let mut popup = initial;
    let mut wrapped;
    loop {
        wrapped = wrap_popup_items(&items, popup.width);
        let heading_height = title_rows(popup.width).len();
        let tallest = wrapped.iter().map(ListItem::height).max().unwrap_or(0);
        let needed = tallest.saturating_add(heading_height).saturating_add(2);
        if needed > usize::from(area.height) && popup.width < area.width {
            popup.width = area.width;
            continue;
        }
        let total = wrapped
            .iter()
            .map(ListItem::height)
            .sum::<usize>()
            .saturating_add(heading_height)
            .saturating_add(2);
        popup = centered_rect_exact(
            popup.width,
            initial
                .height
                .max(total.min(usize::from(area.height)) as u16),
            area,
        );
        break;
    }
    clear_region(frame, popup);
    if title_overflows {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme::border_focused());
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        let heading = title_rows(popup.width);
        let height = heading
            .len()
            .min(usize::from(inner.height.saturating_sub(1))) as u16;
        frame.render_widget(Paragraph::new(heading), Rect { height, ..inner });
        // Keep one item per selection, including items with multiple rows.
        let list_area = Rect {
            y: inner.y + height,
            height: inner.height.saturating_sub(height),
            ..inner
        };
        let heights: Vec<_> = wrapped.iter().map(ListItem::height).collect();
        let list = List::new(wrapped)
            .highlight_style(theme::selected_row())
            .highlight_symbol("▌ ")
            .highlight_spacing(HighlightSpacing::Always);
        frame.render_stateful_widget(list, list_area, state);
        let visible = usize::from(list_area.height);
        let page = visible_items(&heights, state.offset(), visible);
        draw_border_scrollbar(
            frame,
            show_scrollbars,
            Rect {
                y: popup.y + height,
                height: popup.height.saturating_sub(height),
                ..popup
            },
            heights.iter().take(state.offset()).sum(),
            heights.iter().sum::<usize>().saturating_sub(visible),
            visible,
            false,
        );
        page
    } else {
        let heights: Vec<_> = wrapped.iter().map(ListItem::height).collect();
        render_framed_list(frame, show_scrollbars, popup, wrapped, title, state);
        visible_items(
            &heights,
            state.offset(),
            usize::from(popup.height.saturating_sub(2)),
        )
    }
}

/// How many items starting at `offset` fit in `rows`, so a page move skips
/// what is on screen even when items wrap onto several rows.
fn visible_items(heights: &[usize], offset: usize, rows: usize) -> usize {
    let mut used = 0;
    let fit = heights
        .iter()
        .skip(offset)
        .take_while(|&&h| {
            used += h;
            used <= rows
        })
        .count();
    fit.max(1)
}

pub(super) fn render_framed_list<'a, T>(
    frame: &mut Frame,
    show_scrollbars: bool,
    area: Rect,
    items: Vec<ListItem<'a>>,
    title: T,
    state: &mut ListState,
) where
    T: Into<Line<'a>>,
{
    let heights: Vec<_> = items.iter().map(ListItem::height).collect();
    render_framed_list_rows(
        frame,
        show_scrollbars,
        area,
        items,
        title,
        state,
        &heights,
        0,
    );
}

/// [`render_framed_list`] with the scrollbar measured from `heights`, the full
/// row count of each item, plus `skip` rows already scrolled inside the item at
/// the top. A findings view shortens a tall finding to the rows on screen, so
/// the items alone would hide how much of it is left.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_framed_list_rows<'a, T>(
    frame: &mut Frame,
    show_scrollbars: bool,
    area: Rect,
    items: Vec<ListItem<'a>>,
    title: T,
    state: &mut ListState,
    heights: &[usize],
    skip: usize,
) where
    T: Into<Line<'a>>,
{
    let total: usize = heights.iter().sum();
    let list = List::new(items)
        .highlight_style(theme::selected_row())
        .highlight_symbol("▌ ")
        .highlight_spacing(HighlightSpacing::Always)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(theme::border_focused())
                .title(title.into()),
        );
    frame.render_stateful_widget(list, area, state);
    let visible = usize::from(area.height.saturating_sub(2));
    let position = heights.iter().take(state.offset()).sum::<usize>() + skip;
    draw_border_scrollbar(
        frame,
        show_scrollbars,
        area,
        position,
        total.saturating_sub(visible),
        visible,
        false,
    );
}

/// Center a fixed-size rectangle within `r`, clamped to `r`'s bounds. Used by
/// popups that size themselves to their content rather than a percentage.
pub(super) fn centered_rect_exact(width: u16, height: u16, r: Rect) -> Rect {
    let width = width.min(r.width);
    let height = height.min(r.height);
    Rect {
        x: r.x + (r.width - width) / 2,
        y: r.y + (r.height - height) / 2,
        width,
        height,
    }
}

pub(super) fn centered_rect_with_min(
    percent_x: u16,
    percent_y: u16,
    min_width: u16,
    min_height: u16,
    r: Rect,
) -> Rect {
    let pct_w = (u32::from(r.width) * u32::from(percent_x.min(100)) / 100) as u16;
    let pct_h = (u32::from(r.height) * u32::from(percent_y.min(100)) / 100) as u16;
    let width = pct_w.max(min_width).min(r.width);
    let height = pct_h.max(min_height).min(r.height);
    Rect {
        x: r.x + (r.width - width) / 2,
        y: r.y + (r.height - height) / 2,
        width,
        height,
    }
}
