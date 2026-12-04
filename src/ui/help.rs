//! Help content builder, help cache, and help overlay rendering.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders};
use unicode_width::UnicodeWidthStr;

use super::ansi::{highlight_matches, line_text, wrap_line};
use super::draw_border_scrollbar;
use super::header::key_hint;
use crate::app::{App, Mode};
use crate::keymap::Action;
use crate::theme;

fn wrap_help_span(span: Span<'static>, width: usize, needle: &str) -> Vec<Line<'static>> {
    let highlighted = highlight_matches(Line::from(span.clone()), needle);
    let render = |start: usize, end: usize| {
        let mut offset = 0;
        let mut spans = Vec::new();
        for part in &highlighted.spans {
            let part_end = offset + part.content.len();
            let from = start.max(offset);
            let to = end.min(part_end);
            if from < to {
                spans.push(Span::styled(
                    part.content[from - offset..to - offset].to_string(),
                    part.style,
                ));
            }
            offset = part_end;
        }
        wrap_line(Line::from(spans), width)
    };
    let mut rows = Vec::new();
    let mut start = 0;
    let mut end = 0;
    for word in span.content.split_whitespace() {
        let word_start = end + span.content[end..].find(word).unwrap();
        let word_end = word_start + word.len();
        if start < end && span.content[start..word_end].width() > width {
            rows.extend(render(start, end));
            start = word_start;
        }
        end = word_end;
    }
    rows.extend(render(start, end));
    rows
}

pub(crate) type HelpSections = Vec<(String, u16)>;

pub(crate) fn build_help(app: &App, width: usize) -> (Vec<Line<'static>>, String, HelpSections) {
    let bind = |k: &str, d: &str| {
        Line::from(vec![
            Span::styled(k.to_string(), Style::default().fg(theme::yellow())),
            Span::styled(d.to_string(), theme::dim()),
        ])
    };
    // Config-defined plugins, with their (possibly modified) key chords,
    // follow the table keys they run from. From a table, the plugins for the
    // current kind come first.
    let mut plugin_lines = Vec::new();
    if !app.plugins.is_empty() {
        plugin_lines.push(Line::from(""));
        plugin_lines.push(Line::from(Span::styled("  Plugins", theme::title())));
        let current = |p: &crate::config::Plugin| {
            app.help_return == Mode::Table
                && (p.scopes.is_empty() || p.scopes.contains(&app.kind_plural))
        };
        let (first, rest): (Vec<_>, Vec<_>) = app.plugins.iter().partition(|p| current(p));
        for p in first.into_iter().chain(rest) {
            let mut bindings = Vec::new();
            if !p.key.is_empty() {
                bindings.push(
                    crate::keys::KeyChord::parse(&p.key)
                        .map(|c| c.label())
                        .unwrap_or_else(|_| format!("{}?", p.key)),
                );
            }
            if let Some(command) = &p.palette {
                bindings.push(format!(":{command}"));
            }
            let key = bindings.join(" / ");
            let scope = if p.scopes.is_empty() {
                "all resources".to_string()
            } else {
                p.scopes.join(", ")
            };
            plugin_lines.push(bind(&key, &format!("{} ({scope})", p.name)));
        }
    }
    let mut lines = Vec::new();
    let mut previous_scope = "";
    for (scope, action, _) in app.keymap.entries() {
        let owned;
        if scope != previous_scope {
            if previous_scope == "table" {
                lines.push(Line::from(
                    "  Range selection keeps separate marks; other keys end the range.",
                ));
                lines.append(&mut plugin_lines);
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!("  Keys: {scope}"),
                theme::title(),
            )));
            previous_scope = scope;
        }
        let description = if scope == "table" && action == Action::Drain {
            "open node drain options for the current or marked nodes"
        } else if scope == "drain" {
            match action {
                Action::Accept => "review options; close a completed drain",
                Action::Back | Action::Quit => {
                    "cancel the form or active drain; accepted requests cannot be reversed"
                }
                Action::Toggle => "toggle the selected drain option",
                Action::Down => "select the next drain option",
                Action::Up => "select the previous drain option",
                _ => action.description(),
            }
        } else if scope == "rbac" && action == Action::Toggle {
            "show rules as a resource and verb matrix or as the rule list"
        } else if scope == "table" && action == Action::Describe {
            "describe; experimental native backend: --experimental-describe or experimental.native_describe in config"
        } else if scope == "table" && action == Action::RestartOrRefresh {
            "restart workloads (marked rows, or current); force-sync external secrets; rollback Helm or rollout history; refresh elsewhere"
        } else if scope == "table" && action == Action::SetImage {
            "set container image; Flux HelmRelease: set chart version"
        } else if scope == "table" && action == Action::Faults {
            "toggle faults filter: pods, workloads, Flux, Argo CD, and Events that are not Normal"
        } else if scope == "events" && action == Action::Faults {
            "toggle faults filter: show only events that are not Normal"
        } else if scope == "table" && action == Action::Logs {
            "logs (marked pods, or current row)"
        } else if scope == "table" && action == Action::ActionMenu {
            "action menu: Flux suspend/resume/reconcile (includes HelmChart, flux-operator kinds, and tofu-controller Terraform; HelmRelease, ResourceSetInputProvider, FluxInstance: + force reconcile); Argo CD suspend/resume (Application: + refresh, hard refresh, sync, sync with prune); CronJobs trigger/suspend/resume; pods file transfer"
        } else if scope == "argocd" && action == Action::ActionMenu {
            "action menu for row 0 (current Application/ApplicationSet) or selected/marked local child Applications/ApplicationSets"
        } else if scope == "argocd" && action == Action::Mark {
            "mark/unmark managed resource row for bulk t actions or s selective sync"
        } else if scope == "argocd" && action == Action::SyncSelected {
            "sync selected or marked managed resources in the current Application (with optional prune)"
        } else if scope == "argocd" && action == Action::Back {
            "clear marks, or return to the previous view"
        } else if scope == "port_forward_picker" && action == Action::Edit {
            "edit local port of the selected mapping"
        } else if scope == "logs" && action == Action::Lookback {
            "set lookback (s/m/h/d/w, e.g. 1h30m); kubelet logs also accept tail"
        } else if scope == "logs" && action == Action::Left {
            "scroll left (unwrapped lines)"
        } else if scope == "logs" && action == Action::Right {
            "scroll right (unwrapped lines)"
        } else if scope == "logs" && action == Action::SelectLines {
            "select whole lines the filter shows; movement keys extend it and autoscroll pauses"
        } else if action == Action::SelectLines {
            "select whole lines; movement and match keys extend it"
        } else if scope == "logs" && action == Action::Copy {
            "copy the shown lines, or only the selected ones"
        } else if action == Action::Copy && matches!(scope, "detail" | "diff" | "events") {
            "copy the document, or only the selected lines"
        } else if scope == "logs" && action == Action::Back {
            "cancel the selection, or go back"
        } else if action == Action::Back && matches!(scope, "detail" | "diff" | "events") {
            "cancel the selection, then clear the search, then go back"
        } else if action == Action::LogMarker {
            "add visual marker at the log tail (excluded from copy/save)"
        } else if action == Action::Fullscreen {
            "toggle fullscreen for text selection (no borders or scrollbars)"
        } else if action == Action::Edit && scope == "table" {
            "edit the selected resource as YAML in $KUBE_EDITOR / $EDITOR (native API)"
        } else if action == Action::Edit && scope == "detail" {
            "edit the displayed resource in $KUBE_EDITOR / $EDITOR (native YAML, describe, decoded Secret)"
        } else if action == Action::Save && scope == "logs" {
            "save the shown log lines to a file in save_dir"
        } else if action == Action::Save {
            "save the whole document to a file in save_dir"
        } else if action == Action::ManagedFields && scope == "detail" {
            "show or hide managedFields (YAML only; hidden when a document opens)"
        } else if action == Action::AutoRefresh && scope == "detail" {
            "toggle refresh (YAML, decoded Secret, describe)"
        } else if action == Action::AutoRefresh && scope == "diff" {
            "toggle refresh (keep the comparison baseline)"
        } else if action == Action::Filter && scope == "table" {
            "filter rows: text contiguous, a|b either, ~fuzzy; label:text searches labels locally"
        } else if scope == "table"
            && (action == Action::AllNamespaces || Action::FAVORITE_NAMESPACES.contains(&action))
        {
            owned = format!(
                "{}; also in the namespace switcher while the filter is empty",
                action.description()
            );
            owned.as_str()
        } else {
            action.description()
        };
        lines.push(bind(app.keymap.label(scope, action), description));
    }
    if previous_scope == "table" {
        lines.push(Line::from(
            "  Range selection keeps separate marks; other keys end the range.",
        ));
    }
    lines.append(&mut plugin_lines);
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  Commands (enter in the command palette)",
        theme::title(),
    )));
    lines.push(bind(
        ":<resource>",
        "global command palette - fuzzy over kinds + commands",
    ));
    lines.push(bind(
        app.keymap.label("command", Action::Complete),
        "fill the highlighted palette suggestion and keep typing",
    ));
    lines.push(bind(
        ":<res> <ns>",
        "switch kind and namespace at once (all/* = all namespaces)",
    ));
    lines.push(bind(
        ":ns <name>",
        "change namespace, keep resource (all/* = all; *-crons = wildcard); from Namespaces, return or open Pods",
    ));
    lines.push(bind(
        ":ctx · :pulse",
        "switch context (launch: sofka ctx) · cluster-health dashboard",
    ));
    lines.push(bind(
        ":helm · :hm",
        "Helm releases: ⏎ history → values · y manifest · d notes · r rollback",
    ));
    lines.push(bind(
        ":fleet",
        "cross-context health dashboard for configured contexts",
    ));
    lines.push(bind(
        ":workloads [ns] · :wk",
        "deployments, statefulsets, daemonsets, cronjobs, jobs and pods in one table",
    ));
    lines.push(bind(
        ":ns-resources [ns]",
        "kinds with objects in the namespace and how many; ⏎ opens one · r counts again",
    ));
    lines.push(bind(
        ":api-resources · :aliases",
        "discovered API resources, CRDs, and aliases; ⏎ opens one · r refreshes discovery",
    ));
    lines.push(bind(
        ":xray · :diff [@ctx [ns]]",
        "hierarchical tree · live-vs-last-applied diff, 2 marked rows, or cross-context diff",
    ));
    lines.push(bind(
        ":explain · :timeline",
        "explain why the selection is unhealthy · session-local state-change timeline",
    ));
    lines.push(bind(
        ":adjacent",
        "owners, children, and objects named by or naming the selection",
    ));
    lines.push(bind(
        ":find <text>",
        "global fuzzy find over object names across common kinds, all namespaces",
    ));
    lines.push(bind(
        ":rollout-history",
        "deployment/statefulset/daemonset revisions: ⏎ diff · r rollback",
    ));
    lines.push(bind(
        ":rollout-pause · :rollout-resume",
        "pause or resume Deployment rollout (marked rows, or current)",
    ));
    lines.push(bind(
        ":taint [spec]",
        "add, update, or remove node taints (key[=value]:Effect or key[:Effect]-)",
    ));
    lines.push(bind(
        ":label [pairs] · :annotate [pairs]",
        "bulk set (key=value) or remove (key-) labels or annotations on marked/selected rows",
    ));
    lines.push(bind(
        ":events",
        "browse events in this namespace · 0 for all",
    ));
    lines.push(bind(":pf", "view/stop background port-forwards"));
    lines.push(bind(
        ":vlogs",
        "VictoriaLogs/Loki history or configured log UI link for the selection",
    ));
    lines.push(bind(":skin", "preview and switch color skin"));
    lines.push(bind(
        ":mouse",
        "switch mouse capture on/off for text selection",
    ));
    lines.push(bind(
        ":preview [yaml|describe|events|explain|right|bottom|on|off]",
        "toggle or configure the live preview split pane in wide terminals",
    ));
    lines.push(bind(
        ":reload · :config · :info",
        "reload config · config sources + warnings · runtime diagnostics",
    ));
    lines.push(bind(
        ":config edit [base|cluster|context]",
        "open that config file in $EDITOR, reload when it closes",
    ));
    lines.push(bind(
        ":check-update",
        "check for a newer sofka release and show how to upgrade",
    ));
    lines.push(bind(
        ":users / :groups",
        "subjects from RBAC bindings; Enter shows directly bound rules",
    ));
    lines.push(bind(
        ":policy [u:name | g:name | s:ns/name]",
        "directly bound rules; no argument uses the selected service account",
    ));
    lines.push(bind(
        "Enter on RBAC roles/bindings",
        &format!(
            "show rules; {} switches matrix and list; {} refreshes; {} returns",
            app.keymap.label("rbac", Action::Toggle),
            app.keymap.label("rbac", Action::Refresh),
            app.keymap.label("rbac", Action::Back),
        ),
    ));
    lines.push(bind(
        ":can-i",
        "what you can do here · :can-i <verb> <resource> [ns] checks one action",
    ));
    lines.push(bind(
        ":resource -n ns --context ctx /filter",
        "query resource, namespace, context and filter together",
    ));
    lines.push(bind(
        ":resource @context [namespace]",
        "switch context and resource (select to fill context, then add namespace)",
    ));
    lines.push(bind(
        ":resource -o layout · :layout [name]",
        "open with a named column layout · switch the current kind's layout or pick one",
    ));
    lines.push(bind(":rightsize", "historical right-sizing: P50/P95/P99 usage → suggested requests + patch (needs [providers.metrics])"));
    lines.push(bind(
        ":gitops · :flux",
        "Flux owner, source, revisions & reconciliation chain",
    ));
    lines.push(bind(
        ":argocd · :argo",
        "Argo CD Application sync/health, source, managed resources & what's blocking",
    ));
    lines.push(bind(
        ":journal · :audit",
        "session-local log of the mutating actions you've taken",
    ));
    lines.push(bind(
        "Command error",
        "esc dismiss · PgUp/PgDn scroll · d debug if shell is missing",
    ));
    lines.push(bind(
        ":debug",
        "pod: ephemeral debug container · node: privileged debug pod",
    ));
    lines.push(bind(
        ":debug-clean",
        "delete the node debugger pods launched this session",
    ));
    lines.push(bind(
        ":bundle · :bundle-save",
        "assemble a redacted diagnostic bundle for the selection · write it to a file",
    ));
    lines.push(bind(
        ":snapshot [fmt] · :snapshots",
        "capture the current view (text/json/yaml) · browse saved snapshots",
    ));
    lines.push(bind(
        ":notify [note]",
        "toggle watch notifications on the selection · note prefixes its messages",
    ));
    lines.push(bind(
        ":dir [path]",
        "browse local manifests · a diffs then applies · d deletes their resources",
    ));
    lines.push(bind(
        ":pvc-explore · :pvc-clean",
        "browse the selected PVC (:pvc-browse) · delete leftover helper pods (:pvc-cleanup)",
    ));
    lines.push(bind(
        ":plugin-cancel",
        "cancel the active plugin and its temporary forward",
    ));
    lines.push(bind(
        ":plugin-activity",
        "reopen plugin activity or its completed report",
    ));
    lines.push(bind(":quit · :q", "quit sofka"));
    lines.push(bind(
        "Esc / Ctrl+C (activity)",
        "hide without cancelling / cancel the focused plugin",
    ));
    lines.push(Line::from(Span::styled(
        "  Node drain controls",
        theme::title(),
    )));
    lines.push(bind(
        "PgUp/PgDn (node drain)",
        "scroll options, confirmation, or progress",
    ));
    lines.push(bind("PgUp/PgDn (confirm/input)", "scroll popup text"));
    // Saved bookmarks: their chord (if any) and where they jump.
    if !app.bookmarks.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("  Bookmarks", theme::title())));
        for b in &app.bookmarks {
            let key = b
                .key
                .as_deref()
                .map(|k| {
                    crate::keys::KeyChord::parse(k)
                        .map(|c| c.label())
                        .unwrap_or_else(|_| format!("{k}?"))
                })
                .unwrap_or_else(|| ":".to_string());
            lines.push(bind(&key, &format!("★ {}", b.name)));
        }
    }
    // Saved workspaces: their chord (if any), view count, and Tab hint.
    if !app.workspaces.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("  Workspaces", theme::title())));
        for w in &app.workspaces {
            let key = w
                .key
                .as_deref()
                .map(|k| {
                    crate::keys::KeyChord::parse(k)
                        .map(|c| c.label())
                        .unwrap_or_else(|_| format!("{k}?"))
                })
                .unwrap_or_else(|| ":".to_string());
            lines.push(bind(
                &key,
                &format!("▦ {} ({} views · Tab to cycle)", w.name, w.views.len()),
            ));
        }
    }
    lines.push(Line::from(Span::styled(
        "  Help navigation",
        theme::title(),
    )));
    lines.push(bind(
        app.keymap.label("help", Action::Back),
        "clear the search or close help",
    ));
    lines.push(bind(
        app.keymap.label("help", Action::Close),
        "close help and return to the previous screen",
    ));
    lines.push(bind(
        &format!(
            "{} / {}",
            app.keymap.label("help", Action::NextSection),
            app.keymap.label("help", Action::PreviousSection)
        ),
        "jump to the next / previous section",
    ));
    let key_width = lines
        .iter()
        .filter(|line| line.spans.len() == 2)
        .map(|line| line.spans[0].width())
        .max()
        .unwrap_or(14)
        .min(width.saturating_sub(4) / 2)
        .max(1);
    let is_section = |line: &Line| line.spans.len() == 1 && line.spans[0].style == theme::title();
    // Keep section headings with matching entries so each binding has context,
    // and a whole section when its heading matches.
    let needle = app.help_filter.to_lowercase();
    let (lines, title) = if needle.is_empty() {
        (lines, " Help ".to_string())
    } else {
        let mut shown = Vec::new();
        let mut heading = None;
        let mut whole_section = false;
        let mut matches = 0;
        for line in lines {
            let text = line_text(&line);
            if text.is_empty() {
                continue;
            }
            let matched = text.to_lowercase().contains(&needle);
            if is_section(&line) {
                whole_section = matched;
            }
            let binding = if is_section(&line) {
                heading = Some(line);
                None
            } else {
                Some(line)
            };
            if matched || whole_section {
                if matched {
                    matches += 1;
                }
                if let Some(heading) = heading.take() {
                    if !shown.is_empty() && (is_section(&heading) || !whole_section) {
                        shown.push(Line::default());
                    }
                    shown.push(heading);
                }
                if let Some(binding) = binding {
                    shown.push(binding);
                }
            }
        }
        let title = format!(" Help · /{} [{}] ", app.help_filter, matches);
        (shown, title)
    };
    let mut sections = Vec::new();
    let mut wrapped: Vec<Line> = Vec::new();
    for line in lines {
        if is_section(&line) {
            let row = u16::try_from(wrapped.len()).unwrap_or(u16::MAX);
            sections.push((line_text(&line).trim().to_string(), row));
        }
        wrapped.extend(help_rows(line, key_width, width, &app.help_filter));
    }
    (wrapped, title, sections)
}

fn help_rows(
    line: Line<'static>,
    key_width: usize,
    width: usize,
    filter: &str,
) -> Vec<Line<'static>> {
    if line.spans.len() != 2 {
        return wrap_line(highlight_matches(line, filter), width);
    }
    let mut spans = line.spans.into_iter();
    let keys = wrap_help_span(spans.next().unwrap(), key_width, filter);
    let descriptions = wrap_help_span(
        spans.next().unwrap(),
        width.saturating_sub(key_width + 4).max(1),
        filter,
    );
    (0..keys.len().max(descriptions.len()))
        .map(|i| {
            let mut row = vec![Span::raw("  ")];
            let used = keys.get(i).map_or(0, Line::width);
            if let Some(key) = keys.get(i) {
                row.extend(key.spans.clone());
            }
            row.push(Span::raw(" ".repeat(key_width.saturating_sub(used) + 2)));
            if let Some(description) = descriptions.get(i) {
                row.extend(description.spans.clone());
            }
            Line::from(row)
        })
        .collect()
}

pub(crate) struct HelpCache {
    pub(super) key: u64,
    width: usize,
    pub(super) lines: Vec<Line<'static>>,
    pub(super) title: String,
    pub(super) sections: HelpSections,
}

impl HelpCache {
    /// Section headings and the rendered row each one starts on.
    pub(crate) fn sections(&self) -> &[(String, u16)] {
        &self.sections
    }
}

fn help_cache_key(app: &App, width: usize) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    (
        width,
        &app.help_filter,
        theme::yellow(),
        theme::crust(),
        theme::dim(),
        theme::title(),
    )
        .hash(&mut hash);
    for (scope, action, _) in app.keymap.entries() {
        (scope, action.name(), app.keymap.label(scope, action)).hash(&mut hash);
    }
    (app.help_return == Mode::Table, &app.kind_plural).hash(&mut hash);
    app.plugins.len().hash(&mut hash);
    for plugin in &app.plugins {
        (&plugin.key, &plugin.palette, &plugin.scopes, &plugin.name).hash(&mut hash);
    }
    app.bookmarks.len().hash(&mut hash);
    for bookmark in &app.bookmarks {
        (&bookmark.key, &bookmark.name).hash(&mut hash);
    }
    app.workspaces.len().hash(&mut hash);
    for workspace in &app.workspaces {
        (&workspace.key, &workspace.name, workspace.views.len()).hash(&mut hash);
    }
    hash.finish()
}

fn update_help_cache(app: &mut App, width: usize) {
    let key = help_cache_key(app, width);
    if app.help_cache.as_ref().is_none_or(|cache| cache.key != key) {
        let (lines, title, sections) = build_help(app, width);
        app.help_cache = Some(HelpCache {
            key,
            width,
            lines,
            title,
            sections,
        });
    }
}

/// Rebuild help at the last drawn width when its content changed since that
/// frame. Keys queued behind a filter change are handled before the redraw.
pub(crate) fn refresh_help(app: &mut App) {
    let Some(width) = app.help_cache.as_ref().map(|cache| cache.width) else {
        return;
    };
    update_help_cache(app, width);
    let lines = app.help_cache.as_ref().map_or(0, |cache| cache.lines.len());
    app.help_max_scroll =
        (lines.min(usize::from(u16::MAX)) as u16).saturating_sub(app.help_viewport_h);
}

pub(super) fn draw_help(frame: &mut Frame, app: &mut App, area: Rect) {
    let show_scrollbars = app.scrollbars_visible();
    let width = usize::from(area.width.saturating_sub(2)).max(1);
    update_help_cache(app, width);
    let cache = app.help_cache.as_ref().expect("help content is ready");
    // Record the content height for paging and clamp the offset after layout changes.
    let inner_h = area.height.saturating_sub(2);
    app.help_viewport_h = inner_h;
    let max_scroll = (cache.lines.len().min(usize::from(u16::MAX)) as u16).saturating_sub(inner_h);
    app.help_max_scroll = max_scroll;
    if std::mem::take(&mut app.help_find_section) {
        let heading = format!("Keys: {}", app.scope_for(app.help_return));
        app.help_scroll = cache
            .sections
            .iter()
            .find(|(text, _)| *text == heading)
            .map_or(0, |&(_, row)| row);
    }
    let scroll = app.help_scroll.min(max_scroll);
    app.help_scroll = scroll;
    let title = &cache.title;
    let title = if max_scroll > 0 {
        let mut hint = key_hint(
            app,
            "help",
            &[(Action::Down, "scroll"), (Action::Filter, "search")],
        );
        hint.spans.insert(0, Span::raw(format!("{title} ")));
        hint.spans.push(Span::raw(" "));
        hint
    } else {
        Line::from(title.clone())
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::border_focused())
        .title(title.style(theme::title()));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    for (y, line) in cache
        .lines
        .iter()
        .skip(usize::from(scroll))
        .take(usize::from(inner.height))
        .enumerate()
    {
        frame.render_widget(line, Rect::new(inner.x, inner.y + y as u16, inner.width, 1));
    }
    draw_border_scrollbar(
        frame,
        show_scrollbars,
        area,
        usize::from(scroll),
        usize::from(max_scroll),
        usize::from(inner_h),
        false,
    );
}
