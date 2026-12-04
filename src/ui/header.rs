//! Header bar, compact header, key-hint strips, bottom prompt, and status bar.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::ansi::clip_to_width;
use crate::app::{App, Mode};
use crate::keymap::Action;
use crate::text::ellipsize as truncate_cols;
use crate::theme;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Width reserved for the per-kind key-hint column inside the header box:
/// Three fixed columns with two spaces between columns.
const HEADER_HINT_COLUMNS: [usize; 3] = [16, 13, 13];
pub(super) const HEADER_HINTS_WIDTH: u16 = 46;
/// Minimum width the info cluster keeps before the hint column may appear.
pub(super) const HEADER_INFO_MIN: u16 = 44;
/// Width of the logo column on the right of the header.
pub(super) const HEADER_LOGO_WIDTH: u16 = 26;

pub(super) fn header_title(server_version: &str, update: Option<&str>) -> Line<'static> {
    let mut spans = vec![Span::styled(" sofka ", theme::title())];
    if !server_version.is_empty() {
        spans.push(Span::styled("· K8s Rev: ", theme::dim()));
        spans.push(Span::styled(
            server_version.to_string(),
            Style::default().fg(theme::sapphire()),
        ));
        spans.push(Span::raw(" "));
    }
    if let Some(version) = update {
        spans.push(Span::styled("· ", theme::dim()));
        spans.push(Span::styled(
            format!("v{version} available"),
            Style::default().fg(theme::yellow()),
        ));
        spans.push(Span::raw(" "));
    }
    Line::from(spans)
}

pub(super) fn diagnostic_value<'a>(app: &App, value: &'a str) -> std::borrow::Cow<'a, str> {
    let mode = match app.mode {
        Mode::Command => app.palette_return,
        Mode::DocFilter => app.doc_filter_return,
        mode => mode,
    };
    if mode == Mode::Detail && app.detail.redact_header {
        crate::redact::text(value)
    } else {
        std::borrow::Cow::Borrowed(value)
    }
}

pub(super) fn header_columns(area: Rect, logo_width: u16) -> std::rc::Rc<[Rect]> {
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(30), Constraint::Length(logo_width)])
        .split(area)
}

pub(super) fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let hints = header_hints(app);
    let show_hints = !hints.is_empty() && header_hints_fit(area.width);
    let info_width_in = |box_width: u16| {
        let inner = box_width.saturating_sub(2);
        if show_hints {
            inner.saturating_sub(HEADER_HINTS_WIDTH)
        } else {
            inner
        }
    };

    let ns = if app.all_namespaces() {
        "<all>".to_string()
    } else {
        app.namespace_label()
    };
    let mut kind = app.resource_title();
    if let Some(layout) = app.active_layout() {
        kind = format!("{kind}:{layout}");
    }
    if let Some(scope) = &app.scope_label {
        kind = format!("{kind}  ‹ {scope}");
    }

    let field = |label: &str, val: String, color| {
        Line::from(vec![
            Span::styled(format!("{label:<12}"), theme::dim()),
            Span::styled(
                diagnostic_value(app, &val).into_owned(),
                Style::default().fg(color),
            ),
        ])
    };

    let mut context_line = field("Context:", app.cluster.context.clone(), theme::mauve());
    let cluster_line = field(
        "Cluster:",
        app.cluster.cluster_url.clone(),
        theme::sapphire(),
    );
    let resource_line = field("Resource:", kind, theme::peach());
    let readonly_width = if app.readonly {
        "  [read-only]".width()
    } else {
        0
    };
    let badge_width = app.context_badge.as_ref().map_or(0, |badge| {
        "  []".width() + diagnostic_value(app, &badge.label).width()
    });
    // The logo gives up its column before the hints do, and before the
    // context line, the cluster URL or the resource title would be cut off.
    // Namespace favourites take whatever room is left, so they do not count.
    let info_needed = (context_line.width() + badge_width + readonly_width)
        .max(cluster_line.width())
        .max(resource_line.width());
    let mut cols = header_columns(area, HEADER_LOGO_WIDTH);
    let show_logo = (!show_hints || header_logo_fits(area.width))
        && info_needed <= usize::from(info_width_in(cols[0].width));
    if !show_logo {
        cols = header_columns(area, 0);
    }
    let info_width = info_width_in(cols[0].width);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::border())
        .title(header_title(
            &app.cluster.server_version,
            app.available_update()
                .map(|release| release.version.as_str()),
        ));
    let inner = block.inner(cols[0]);
    frame.render_widget(block, cols[0]);

    let room = usize::from(info_width).saturating_sub(context_line.width() + 2 + readonly_width);
    if let Some(badge) = app
        .context_badge
        .as_ref()
        .and_then(|badge| context_badge_span(app, badge, room))
    {
        context_line.push_span(Span::raw("  "));
        context_line.push_span(badge);
    }
    if app.readonly {
        context_line.push_span(Span::styled(
            "  [read-only]",
            Style::default().fg(theme::red()),
        ));
    }
    let mut namespace_line = field("Namespace:", ns.clone(), theme::green());
    let favorites_width = usize::from(info_width).saturating_sub(12 + ns.width());
    for span in favorite_namespace_spans(app, favorites_width) {
        namespace_line.push_span(span);
    }
    let mut count_line = field("Count:", app.store.len().to_string(), theme::text());
    if app.watch_polling {
        count_line.push_span(Span::styled(
            format!("  {}", polling_label()),
            Style::default().fg(theme::yellow()),
        ));
    }
    let info = vec![
        context_line,
        cluster_line,
        namespace_line,
        resource_line,
        count_line,
    ];

    // Per-kind key hints share the box with the info cluster (k9s-style);
    // narrow terminals collapse back to info-only and keep the full hint
    // line at the bottom instead.
    if show_hints {
        let sub = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(HEADER_INFO_MIN),
                Constraint::Length(HEADER_HINTS_WIDTH),
            ])
            .split(inner);
        frame.render_widget(Paragraph::new(info), sub[0]);
        frame.render_widget(Paragraph::new(hints), sub[1]);
    } else {
        frame.render_widget(Paragraph::new(info), inner);
    }

    if show_logo {
        // Sophie the Russian Blue: tall pointed ears, a narrow watchful stare
        // (not round cutesy eyes), cool grey-blue coat. Lines are equal width so
        // the right-aligned block stays coherent.
        let logo = vec![
            Line::from(Span::styled(
                "  /\\       /\\  ",
                Style::default().fg(theme::overlay1()),
            )),
            Line::from(Span::styled(
                " /  \\_____/  \\ ",
                Style::default().fg(theme::overlay1()),
            )),
            Line::from(Span::styled(
                "(  -       -  )",
                Style::default().fg(theme::green()),
            )),
            Line::from(Span::styled(
                " \\     ᴥ     / ",
                Style::default().fg(theme::maroon()),
            )),
            Line::from(Span::styled(
                "  \\   \\_/   /  ",
                Style::default().fg(theme::overlay1()),
            )),
            Line::from(Span::styled(
                "   '-------'   ",
                Style::default().fg(theme::overlay1()),
            )),
            Line::from(Span::styled(format!("   sofka v{VERSION}"), theme::dim())),
        ];
        frame.render_widget(Paragraph::new(logo).alignment(Alignment::Right), cols[1]);
    }
}

/// `[label]` in the badge's skin color (plain text without one), bold so it
/// reads as a tag rather than part of the context name. The label is clipped
/// to `width` columns so the read-only marker after it stays visible, and
/// `None` when not even `[…]` fits. It is redacted like the context name.
pub(super) fn context_badge_span(
    app: &App,
    badge: &crate::config::ContextBadge,
    width: usize,
) -> Option<Span<'static>> {
    if width < 3 {
        return None;
    }
    let label = clip_to_width(&diagnostic_value(app, &badge.label), width - 2);
    let color = badge
        .color
        .as_deref()
        .and_then(theme::swatch)
        .unwrap_or_else(theme::text);
    Some(Span::styled(
        format!("[{label}]"),
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    ))
}

pub(super) fn favorite_namespace_spans(app: &App, width: usize) -> Vec<Span<'static>> {
    let key_style = Style::default()
        .fg(theme::sky())
        .add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    let mut used = 0;
    for (namespace, action) in app
        .namespace_favorites
        .iter()
        .zip(Action::FAVORITE_NAMESPACES)
    {
        if namespace.is_empty() || app.keymap.chords("table", action).is_empty() {
            continue;
        }
        let key = app.keymap.first_label("table", action);
        let entry_width = 3 + key.width() + namespace.width();
        if used + entry_width > width {
            if used + 3 <= width {
                spans.push(Span::styled("  …", theme::dim()));
            }
            break;
        }
        used += entry_width;
        let name_style = if *namespace == app.namespace {
            Style::default().fg(theme::green())
        } else {
            theme::dim()
        };
        spans.push(Span::raw("  "));
        spans.push(Span::styled(key.to_string(), key_style));
        spans.push(Span::styled(format!(" {namespace}"), name_style));
    }
    spans
}

/// Columns the compact header keeps on the right for the live/sync dot.
const COMPACT_SYNC_WIDTH: u16 = 10;

/// The single-line header for compact mode (`ctrl-e`): kind · count ·
/// namespace · context on the left; a transient flash and the live/sync dot on
/// the right. Everything the full header shows that still matters when you've
/// traded it for screen space.
pub(super) fn draw_compact_header(frame: &mut Frame, app: &App, area: Rect) {
    let ns = if app.all_namespaces() {
        "<all>".to_string()
    } else if app.namespace.is_empty() {
        "<none>".to_string()
    } else {
        app.namespace_label()
    };
    let mut kind = app.resource_title();
    if let Some(layout) = app.active_layout() {
        kind = format!("{kind}:{layout}");
    }
    if let Some(scope) = &app.scope_label {
        kind = format!("{kind} ‹ {scope}");
    }

    let mut spans = vec![
        Span::styled(" sofka ", theme::title()),
        Span::styled(kind, Style::default().fg(theme::peach())),
        Span::styled(format!(" [{}]", app.store.len()), theme::dim()),
    ];
    // Beside the count, ahead of the namespace and context, so a long
    // context cannot clip it off a narrow header.
    if app.watch_polling {
        spans.push(Span::styled(
            format!("  {}", polling_label()),
            Style::default().fg(theme::yellow()),
        ));
    }
    spans.extend([
        Span::styled("  ns:", theme::dim()),
        Span::styled(ns, Style::default().fg(theme::green())),
        Span::styled("  ", theme::dim()),
        Span::styled(
            diagnostic_value(app, &app.cluster.context).into_owned(),
            Style::default().fg(theme::mauve()),
        ),
    ]);
    let readonly_width = if app.readonly { " [ro]".width() } else { 0 };
    let used: usize = spans.iter().map(Span::width).sum();
    let room = usize::from(area.width.saturating_sub(COMPACT_SYNC_WIDTH))
        .saturating_sub(used + 1 + readonly_width);
    if let Some(badge) = app
        .context_badge
        .as_ref()
        .and_then(|badge| context_badge_span(app, badge, room))
    {
        spans.push(Span::raw(" "));
        spans.push(badge);
    }
    if app.readonly {
        spans.push(Span::styled(" [ro]", Style::default().fg(theme::red())));
    }
    // A flash is transient but can carry errors — surface it inline since the
    // status line is hidden in compact mode.
    if !app.flash.is_empty() {
        let style = if app.flash_err {
            Style::default().fg(theme::red())
        } else {
            Style::default().fg(theme::subtext0())
        };
        spans.push(Span::styled("  — ", theme::dim()));
        spans.push(Span::styled(
            diagnostic_value(app, &app.flash).into_owned(),
            style,
        ));
    }
    // After the status text, so a warning keeps its room; it stays once the
    // update notice on the status bar expires.
    if let Some(release) = app.available_update() {
        spans.push(Span::styled(
            format!("  v{} available", release.version),
            Style::default().fg(theme::yellow()),
        ));
    }

    let (synced, sync_color) = if app.refresh_task.is_some() {
        ("● refresh", theme::sky())
    } else if app.resource_refresh_available() {
        ("○ stopped", theme::overlay1())
    } else if (app.ns_resources_active() || app.api_resources_active())
        && app.mode == Mode::Table
        && app.store.synced
    {
        ("○ snapshot", theme::overlay1())
    } else {
        sync_indicator(
            app.mode,
            app.doc_filter_return,
            app.store.synced,
            app.watch_polling,
        )
    };
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(10), Constraint::Length(COMPACT_SYNC_WIDTH)])
        .split(area);
    frame.render_widget(Paragraph::new(Line::from(spans)), cols[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            synced,
            Style::default().fg(sync_color),
        )))
        .alignment(Alignment::Right),
        cols[1],
    );
}

/// Whether the frame is wide enough for the header's key-hint column:
/// box borders (2) + info cluster + hints. The logo gives up its column
/// before the hints do.
pub(super) fn header_hints_fit(frame_width: u16) -> bool {
    frame_width.saturating_sub(2) >= HEADER_INFO_MIN + HEADER_HINTS_WIDTH
}

/// Whether the logo still fits next to the info cluster and the hints.
pub(super) fn header_logo_fits(frame_width: u16) -> bool {
    header_hints_fit(frame_width.saturating_sub(HEADER_LOGO_WIDTH))
}

pub(super) fn hint_key_style() -> Style {
    Style::default()
        .fg(theme::sky())
        .add_modifier(Modifier::BOLD)
}

/// Show the first effective binding for each action. Keys use the header hint
/// style; labels take the style of the line they are rendered in.
pub(super) fn key_hint(app: &App, scope: &str, actions: &[(Action, &str)]) -> Line<'static> {
    let mut spans = Vec::new();
    for &(action, label) in actions {
        if !spans.is_empty() {
            spans.push(Span::raw("  "));
        }
        let key = app.keymap.first_label(scope, action);
        spans.push(Span::styled(key.to_string(), hint_key_style()));
        spans.push(Span::raw(format!(":{label}")));
    }
    Line::from(spans)
}

/// A hint for keys that are not keymap actions. Each label carries its own
/// leading punctuation, so the text reads exactly as written.
pub(super) fn literal_hint(pairs: &[(&str, &str)], separator: &str) -> Line<'static> {
    let mut spans = Vec::new();
    for &(key, label) in pairs {
        if !spans.is_empty() {
            spans.push(Span::raw(separator.to_owned()));
        }
        spans.push(Span::styled(key.to_owned(), hint_key_style()));
        spans.push(Span::raw(label.to_owned()));
    }
    Line::from(spans)
}

/// Pad a hint with one space on each side, for use inside a border.
pub(super) fn spaced(mut line: Line<'static>) -> Line<'static> {
    line.spans.insert(0, Span::raw(" "));
    line.spans.push(Span::raw(" "));
    line
}

pub(super) fn hint_line(app: &App, pairs: &[(Action, &str)]) -> Line<'static> {
    let key_style = hint_key_style();
    let mut spans = Vec::new();
    for (&(action, label), cell_width) in pairs.iter().zip(HEADER_HINT_COLUMNS) {
        let key = app.keymap.first_label("table", action);
        if !spans.is_empty() {
            spans.push(Span::raw("  "));
        }
        let key = truncate_cols(key, cell_width);
        let remaining = cell_width.saturating_sub(key.width());
        let label = truncate_cols(&format!(" {label}"), remaining);
        let padding = " ".repeat(remaining.saturating_sub(label.width()));
        spans.push(Span::styled(key, key_style));
        spans.push(Span::styled(format!("{label}{padding}"), theme::dim()));
    }
    Line::from(spans)
}

/// Per-kind action hints for the header (k9s-style): only the verbs that
/// actually do something for the current kind — the full reference stays in
/// `?` help, and mode-specific keys stay on the bottom line. Empty when a
/// full-screen view (logs, detail, help, …) replaces the table.
pub(super) fn header_hints(app: &App) -> Vec<Line<'static>> {
    if matches!(
        app.mode,
        Mode::Detail
            | Mode::Diff
            | Mode::Events
            | Mode::Logs
            | Mode::LogFilter
            | Mode::DocFilter
            | Mode::Help
            | Mode::Pulse
            | Mode::Xray
            | Mode::Explain
            | Mode::Timeline
            | Mode::Gitops
            | Mode::Argocd
            | Mode::Adjacent
            | Mode::Rbac
            | Mode::PortForwards
    ) {
        return Vec::new();
    }
    let mut lines = match app.kind_plural.as_str() {
        "pods" => vec![
            hint_line(
                app,
                &[
                    (Action::Open, "containers"),
                    (Action::Logs, "logs"),
                    (Action::PreviousLogs, "prev logs"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::ShellOrScale, "shell"),
                    (Action::ActionMenu, "transfer"),
                    (Action::PortForward, "port-fwd"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Yaml, "yaml"),
                    (Action::Describe, "describe"),
                    (Action::Events, "events"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Edit, "edit"),
                    (Action::Node, "node"),
                    (Action::Owner, "owner"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Explain, "explain"),
                    (Action::Timeline, "timeline"),
                    (Action::Delete, "delete"),
                ],
            ),
        ],
        "deployments" => vec![
            hint_line(
                app,
                &[
                    (Action::Open, "pods"),
                    (Action::Logs, "logs"),
                    (Action::Events, "events"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::ShellOrScale, "scale"),
                    (Action::RestartOrRefresh, "restart"),
                    (Action::SetImage, "image"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Yaml, "yaml"),
                    (Action::Describe, "describe"),
                    (Action::Edit, "edit"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Explain, "explain"),
                    (Action::Timeline, "timeline"),
                    (Action::PortForward, "port-fwd"),
                ],
            ),
            hint_line(
                app,
                &[(Action::RolloutPause, "pause"), (Action::Delete, "delete")],
            ),
        ],
        "statefulsets" => vec![
            hint_line(
                app,
                &[
                    (Action::Open, "pods"),
                    (Action::Logs, "logs"),
                    (Action::Events, "events"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::ShellOrScale, "scale"),
                    (Action::RestartOrRefresh, "restart"),
                    (Action::SetImage, "image"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Yaml, "yaml"),
                    (Action::Describe, "describe"),
                    (Action::Edit, "edit"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Explain, "explain"),
                    (Action::Timeline, "timeline"),
                    (Action::PortForward, "port-fwd"),
                ],
            ),
            hint_line(app, &[(Action::Delete, "delete")]),
        ],
        "daemonsets" => vec![
            hint_line(
                app,
                &[
                    (Action::Open, "pods"),
                    (Action::Logs, "logs"),
                    (Action::Events, "events"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::RestartOrRefresh, "restart"),
                    (Action::SetImage, "image"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Yaml, "yaml"),
                    (Action::Describe, "describe"),
                    (Action::Edit, "edit"),
                ],
            ),
            hint_line(
                app,
                &[(Action::Explain, "explain"), (Action::Delete, "delete")],
            ),
        ],
        "replicasets" | "jobs" => vec![
            hint_line(
                app,
                &[
                    (Action::Open, "pods"),
                    (Action::Logs, "logs"),
                    (Action::Events, "events"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Yaml, "yaml"),
                    (Action::Describe, "describe"),
                    (Action::Edit, "edit"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Explain, "explain"),
                    (Action::Owner, "owner"),
                    (Action::Delete, "delete"),
                ],
            ),
        ],
        "services" => vec![
            hint_line(
                app,
                &[(Action::Open, "pods"), (Action::PortForward, "port-fwd")],
            ),
            hint_line(
                app,
                &[
                    (Action::Yaml, "yaml"),
                    (Action::Describe, "describe"),
                    (Action::Edit, "edit"),
                ],
            ),
            hint_line(
                app,
                &[(Action::CopyCell, "copy cell"), (Action::Delete, "delete")],
            ),
        ],
        "nodes" => vec![
            hint_line(
                app,
                &[
                    (Action::Open, "pods"),
                    (Action::Yaml, "yaml"),
                    (Action::Describe, "describe"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Cordon, "cordon"),
                    (Action::Uncordon, "uncordon"),
                    (Action::Drain, "drain"),
                ],
            ),
            hint_line(app, &[(Action::Delete, "delete")]),
        ],
        "certificatesigningrequests" => vec![
            hint_line(
                app,
                &[
                    (Action::Yaml, "yaml"),
                    (Action::Describe, "describe"),
                    (Action::Approve, "approve"),
                ],
            ),
            hint_line(app, &[(Action::Deny, "deny"), (Action::Delete, "delete")]),
        ],
        "namespaces" => vec![
            hint_line(
                app,
                &[
                    (Action::Open, "switch to"),
                    (Action::Yaml, "yaml"),
                    (Action::Describe, "describe"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Edit, "edit"),
                    (Action::Delete, "delete"),
                    (Action::NsResources, "resources"),
                ],
            ),
        ],
        "api-resources" if app.api_resources_active() => vec![
            hint_line(
                app,
                &[
                    (Action::Open, "open"),
                    (Action::RestartOrRefresh, "refresh"),
                    (Action::Wide, "wide"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Filter, "filter"),
                    (Action::Sort, "sort"),
                    (Action::CopyName, "copy"),
                ],
            ),
        ],
        "helm" => vec![
            hint_line(app, &[(Action::Open, "history")]),
            hint_line(
                app,
                &[(Action::Yaml, "yaml"), (Action::Describe, "describe")],
            ),
            hint_line(app, &[(Action::Delete, "uninstall")]),
        ],
        "helmhistory" => vec![
            hint_line(
                app,
                &[
                    (Action::Open, "values"),
                    (Action::RestartOrRefresh, "rollback"),
                ],
            ),
            hint_line(app, &[(Action::Delete, "uninstall")]),
        ],
        "rollouthistory" => vec![
            hint_line(
                app,
                &[
                    (Action::Open, "diff"),
                    (Action::RestartOrRefresh, "rollback"),
                ],
            ),
            hint_line(
                app,
                &[(Action::Yaml, "yaml"), (Action::Describe, "describe")],
            ),
        ],
        "customresourcedefinitions" => vec![
            hint_line(
                app,
                &[
                    (Action::Open, "resources"),
                    (Action::Yaml, "yaml"),
                    (Action::Describe, "describe"),
                ],
            ),
            hint_line(app, &[(Action::Edit, "edit"), (Action::Delete, "delete")]),
        ],
        "secrets" => vec![
            hint_line(
                app,
                &[
                    (Action::Inspect, "decode"),
                    (Action::Yaml, "yaml"),
                    (Action::Describe, "describe"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Edit, "edit"),
                    (Action::Events, "events"),
                    (Action::CopyName, "copy name"),
                ],
            ),
            hint_line(app, &[(Action::Delete, "delete")]),
        ],
        "persistentvolumeclaims" => vec![
            hint_line(
                app,
                &[
                    (Action::Inspect, "browse"),
                    (Action::ShellOrScale, "shell"),
                    (Action::Describe, "describe"),
                ],
            ),
            hint_line(
                app,
                &[
                    (Action::Yaml, "yaml"),
                    (Action::Events, "events"),
                    (Action::CopyName, "copy name"),
                ],
            ),
            hint_line(app, &[(Action::Delete, "delete")]),
        ],
        "applications" | "applicationsets"
            if app.argocd_kind() && app.configured_drill().is_none() =>
        {
            vec![
                hint_line(
                    app,
                    &[
                        (Action::Open, "argo view"),
                        (Action::Yaml, "yaml"),
                        (Action::Describe, "describe"),
                    ],
                ),
                hint_line(
                    app,
                    &[
                        (Action::Edit, "edit"),
                        (Action::Events, "events"),
                        (Action::CopyName, "copy name"),
                    ],
                ),
                hint_line(app, &[(Action::Delete, "delete")]),
            ]
        }
        _ => {
            // `⏎` follows a configured drill or node pointer before it opens
            // the YAML, the order `App::drill` tries them in.
            let open = match app.configured_drill() {
                Some(drill) => drill.kind,
                None if app.flux_operator_kind()
                    && matches!(app.kind_plural.as_str(), "resourcesets" | "fluxinstances") =>
                {
                    "gitops".to_string()
                }
                None if app.node_pointer().is_some() => "node".to_string(),
                None => "yaml".to_string(),
            };
            let mut first = vec![(Action::Open, open.as_str())];
            if open != "yaml" {
                first.push((Action::Yaml, "yaml"));
            }
            first.extend([(Action::Describe, "describe"), (Action::Events, "events")]);
            vec![
                hint_line(app, &first),
                hint_line(
                    app,
                    &[
                        (Action::Edit, "edit"),
                        (Action::CopyName, "copy name"),
                        (Action::CopyCell, "copy cell"),
                    ],
                ),
                hint_line(app, &[(Action::Delete, "delete")]),
            ]
        }
    };
    if app.kind_plural == "machinedeployments"
        && app.configured_drill().is_none()
        && app
            .kind
            .as_ref()
            .is_some_and(|k| k.ar.group == "cluster.x-k8s.io")
    {
        lines = vec![
            hint_line(
                app,
                &[
                    (Action::Open, "machines"),
                    (Action::Yaml, "yaml"),
                    (Action::Describe, "describe"),
                ],
            ),
            hint_line(app, &[(Action::Edit, "edit"), (Action::Delete, "delete")]),
        ];
    }
    if app.kind.as_ref().is_some_and(|kind| kind.scalable)
        && !matches!(
            app.kind_plural.as_str(),
            "deployments" | "statefulsets" | "pods" | "persistentvolumeclaims"
        )
    {
        lines.insert(1, hint_line(app, &[(Action::ShellOrScale, "scale")]));
    }
    if app.flux_suspendable() {
        lines.push(hint_line(app, &[(Action::ActionMenu, "flux menu")]));
    }
    if app.argocd_kind() {
        lines.push(hint_line(app, &[(Action::ActionMenu, "suspend/sync")]));
    }
    if app.kind_plural == "helmreleases" {
        let mut pairs = vec![(Action::Open, "helm history")];
        if app.flux_helmrelease_kind() {
            pairs.push((Action::SetImage, "version"));
        }
        lines.push(hint_line(app, &pairs));
    }
    if app.cronjob_kind() {
        lines.push(hint_line(app, &[(Action::ActionMenu, "trigger/suspend")]));
    }
    if app.external_secret_kind() {
        lines.push(hint_line(app, &[(Action::RestartOrRefresh, "force-sync")]));
    }
    // The header box has 5 inner rows.
    lines.truncate(5);
    lines
}

pub(super) fn navigation_hint(app: &App, width: u16) -> Line<'static> {
    let scope = app.key_scope();
    if scope == "table" {
        let cycle = [
            Span::styled(
                app.keymap.first_label(scope, Action::NextView).to_string(),
                hint_key_style(),
            ),
            Span::raw("/"),
            Span::styled(
                app.keymap
                    .first_label(scope, Action::PreviousView)
                    .to_string(),
                hint_key_style(),
            ),
            Span::raw(if app.active_workspace.is_some() {
                ": workspace  "
            } else {
                ": resources  "
            }),
        ];
        let mut actions = vec![
            (Action::Command, "command"),
            (Action::Help, "help"),
            (Action::Filter, "filter"),
        ];
        if app.hide_header || !header_hints_fit(width) {
            actions.extend([
                (Action::Yaml, "yaml"),
                (Action::Describe, "describe"),
                (Action::Logs, "logs"),
                (Action::Edit, "edit"),
                (Action::ShellOrScale, "shell/scale"),
                (Action::Delete, "delete"),
            ]);
        }
        actions.extend([
            (Action::Sort, "sort"),
            (Action::Mark, "mark"),
            (Action::Back, "back"),
        ]);
        let mut hint = key_hint(app, scope, &actions);
        hint.spans.splice(0..0, cycle);
        return hint;
    }
    if scope == "port_forward_picker" {
        return key_hint(
            app,
            scope,
            &[
                (Action::Accept, "start"),
                (Action::Edit, "edit local port"),
                (Action::Back, "back"),
            ],
        );
    }
    let selecting = match scope {
        "logs" => app.logs.selecting(),
        "detail" | "diff" | "events" => app.detail.selection().is_some(),
        _ => false,
    };
    if selecting {
        return key_hint(
            app,
            scope,
            &[
                (Action::Down, "extend"),
                (Action::Up, "extend"),
                (Action::SelectionOtherEnd, "other end"),
                (Action::CopyLines, "copy"),
                (Action::Back, "cancel"),
            ],
        );
    }
    let preferred = match scope {
        "logs" => &[
            Action::Back,
            Action::Filter,
            Action::Follow,
            Action::LogMarker,
            Action::LogWarnings,
            Action::Json,
            Action::Wrap,
            Action::Stream,
            Action::Copy,
            Action::Save,
            Action::PageUp,
            Action::PageDown,
        ][..],
        "diff" if app.dir.preview.is_some() => &[
            Action::Apply,
            Action::Back,
            Action::Filter,
            Action::NextMatch,
            Action::PreviousMatch,
            Action::Wrap,
            Action::Copy,
            Action::PageUp,
            Action::PageDown,
        ][..],
        "events" => &[
            Action::Back,
            Action::Filter,
            Action::Faults,
            Action::NextMatch,
            Action::PreviousMatch,
            Action::Wrap,
            Action::Fullscreen,
            Action::Copy,
            Action::Save,
            Action::PageUp,
            Action::PageDown,
        ][..],
        "detail" | "diff" => &[
            Action::Back,
            Action::Filter,
            Action::NextMatch,
            Action::PreviousMatch,
            Action::Wrap,
            Action::Fullscreen,
            Action::Copy,
            Action::Save,
            Action::PageUp,
            Action::PageDown,
        ][..],
        "dir" => &[
            Action::Back,
            Action::Accept,
            Action::Parent,
            Action::Edit,
            Action::Apply,
            Action::Delete,
            Action::Refresh,
        ][..],
        "pvc_explore" => &[
            Action::Back,
            Action::SwitchPane,
            Action::Accept,
            Action::Parent,
            Action::Copy,
            Action::Shell,
            Action::Refresh,
        ][..],
        "port_forwards" => &[
            Action::Back,
            Action::Up,
            Action::Down,
            Action::Start,
            Action::Toggle,
        ][..],
        "contexts" => &[
            Action::Back,
            Action::Accept,
            Action::Rename,
            Action::FleetMark,
        ][..],
        "argocd" => &[
            Action::Back,
            Action::Accept,
            Action::Mark,
            Action::ActionMenu,
            Action::SyncSelected,
            Action::DiscoverChildren,
            Action::Refresh,
            Action::Wrap,
        ][..],
        _ => &[
            Action::Back,
            Action::Up,
            Action::Down,
            Action::Accept,
            Action::Logs,
            Action::Refresh,
            Action::Filter,
            Action::Delete,
            Action::Help,
        ][..],
    };
    let editable = scope == "detail" && app.document_editable() && !app.readonly;
    let available: Vec<_> = preferred
        .iter()
        .flat_map(|&action| {
            let edit = (editable && action == Action::Back).then_some(Action::Edit);
            std::iter::once(action).chain(edit)
        })
        .filter(|&action| {
            app.keymap
                .entries()
                .any(|(s, a, _)| s == scope && a == action)
        })
        .map(|action| (action, action.description()))
        .collect();
    key_hint(app, scope, &available)
}

pub(super) fn draw_prompt(frame: &mut Frame, app: &App, area: Rect) {
    let line = match app.mode {
        Mode::Command => Line::from(vec![
            Span::styled(
                ":",
                Style::default()
                    .fg(theme::mauve())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(app.command.clone(), Style::default().fg(theme::text())),
            Span::styled("█", Style::default().fg(theme::mauve())),
        ]),
        Mode::Filter => {
            let mut spans = vec![
                Span::styled(
                    "/",
                    Style::default()
                        .fg(theme::teal())
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(app.filter.clone(), Style::default().fg(theme::text())),
                Span::styled("█", Style::default().fg(theme::teal())),
            ];
            // Structured-grammar feedback: a parse error, a `-l`/`-f`
            // selector waiting for ⏎ to restart the watch server-side, or
            // confirmation that the watch is already selector-scoped.
            if let Some(err) = app.filter_error() {
                spans.push(Span::styled(
                    format!("  ✗ {err}"),
                    Style::default().fg(theme::red()),
                ));
            } else if app.filter_selectors_pending() {
                spans.push(Span::styled(
                    format!(
                        "  {} apply server-side",
                        app.keymap.label("filter", Action::Accept)
                    ),
                    Style::default().fg(theme::yellow()),
                ));
            } else {
                spans.push(Span::styled(app.filter_location(), theme::dim()));
            }
            Line::from(spans)
        }
        Mode::LogFilter => Line::from(vec![
            Span::styled(
                "log filter (text · /re/ · !invert) /",
                Style::default()
                    .fg(theme::teal())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(app.logs.filter.clone(), Style::default().fg(theme::text())),
            Span::styled("█", Style::default().fg(theme::teal())),
        ]),
        Mode::DocFilter => {
            let query = if app.doc_filter_return == Mode::Help {
                app.help_filter.clone()
            } else {
                app.detail.filter.clone()
            };
            Line::from(vec![
                Span::styled(
                    "search /",
                    Style::default()
                        .fg(theme::teal())
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(query, Style::default().fg(theme::text())),
                Span::styled("█", Style::default().fg(theme::teal())),
            ])
        }
        Mode::Confirm => confirm_action_hint(app, app.confirm_allows_force_toggle())
            .style(Style::default().fg(theme::yellow())),
        _ => navigation_hint(app, frame.area().width).style(theme::dim()),
    };
    frame.render_widget(Paragraph::new(line), area);
}

/// Header text for a view whose watch RBAC refused, kept current by a list.
pub(super) fn polling_label() -> String {
    format!(
        "polling {}s (watch forbidden)",
        crate::k8s::POLL_INTERVAL.as_secs()
    )
}

/// Status indicator for views without an active resource refresh source.
/// Document content is static; table data follows the watch, or the list
/// poll that replaced it.
pub(super) fn sync_indicator(
    mode: Mode,
    doc_filter_return: Mode,
    synced: bool,
    polling: bool,
) -> (&'static str, Color) {
    let static_doc = match mode {
        Mode::Detail | Mode::Diff | Mode::Explain => true,
        // A directory listing is fetched once by exec, not watched — `r`
        // re-reads it. Calling it live would be a lie.
        Mode::PvcExplore | Mode::Dir => true,
        // `/` search over one of those documents — same underlying snapshot.
        Mode::DocFilter => matches!(doc_filter_return, Mode::Detail | Mode::Diff),
        _ => false,
    };
    if static_doc {
        ("○ static", theme::overlay1())
    } else if synced && polling {
        ("● polling", theme::yellow())
    } else if synced {
        ("● live", theme::green())
    } else {
        ("○ syncing", theme::yellow())
    }
}

pub(super) fn draw_status(frame: &mut Frame, app: &App, area: Rect) {
    let style = if app.flash_err {
        Style::default().fg(theme::red())
    } else {
        Style::default().fg(theme::subtext0())
    };
    let (synced, sync_color) = if app.refresh_task.is_some() {
        ("● refresh", theme::sky())
    } else if app.resource_refresh_available() {
        ("○ stopped", theme::overlay1())
    } else if (app.ns_resources_active() || app.api_resources_active())
        && app.mode == Mode::Table
        && app.store.synced
    {
        ("○ snapshot", theme::overlay1())
    } else {
        sync_indicator(
            app.mode,
            app.doc_filter_return,
            app.store.synced,
            app.watch_polling,
        )
    };
    let pf_pill = port_forward_status_pill(app);
    let pf_width = pf_pill
        .as_ref()
        .map(|(text, _)| unicode_width::UnicodeWidthStr::width(text.as_str()) as u16 + 2)
        .unwrap_or(0);
    if let Some((pf_text, pf_color)) = pf_pill
        && area.width >= pf_width.saturating_add(24)
    {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(10),
                Constraint::Length(pf_width),
                Constraint::Length(12),
            ])
            .split(area);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {}", diagnostic_value(app, &app.flash)),
                style,
            ))),
            cols[0],
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                pf_text,
                Style::default().fg(pf_color),
            )))
            .alignment(Alignment::Right),
            cols[1],
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                synced,
                Style::default().fg(sync_color),
            )))
            .alignment(Alignment::Right),
            cols[2],
        );
    } else {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(10), Constraint::Length(12)])
            .split(area);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {}", diagnostic_value(app, &app.flash)),
                style,
            ))),
            cols[0],
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                synced,
                Style::default().fg(sync_color),
            )))
            .alignment(Alignment::Right),
            cols[1],
        );
    }
}

fn port_forward_status_pill(app: &App) -> Option<(String, Color)> {
    let total = app.port_forwards.len();
    if total == 0 {
        return None;
    }
    let mut errors = 0usize;
    let mut reconnecting = 0usize;
    for pf in &app.port_forwards {
        let st = pf.state();
        if st.is_error() {
            errors += 1;
        } else if st.is_reconnecting() {
            reconnecting += 1;
        }
    }
    if errors > 0 {
        let text = if errors == total {
            format!("✕ pf:{total} error")
        } else {
            format!("✕ pf:{total} ({errors} error)")
        };
        Some((text, theme::red()))
    } else if reconnecting > 0 {
        let text = if reconnecting == total {
            format!("↻ pf:{total} reconnecting")
        } else {
            format!("↻ pf:{total} ({reconnecting} reconnecting)")
        };
        Some((text, theme::yellow()))
    } else {
        Some((format!("● pf:{total} active"), theme::green()))
    }
}

pub(super) fn confirm_action_hint(app: &App, allows_force: bool) -> Line<'static> {
    let mut actions = vec![(Action::Accept, "confirm"), (Action::Back, "cancel")];
    if allows_force {
        actions.extend([
            (Action::Force, "toggle force"),
            (Action::Cascade, "cascade"),
        ]);
    }
    key_hint(app, "confirm", &actions)
}
