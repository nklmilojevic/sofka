//! All ratatui rendering.

mod ansi;
mod document;
mod header;
mod help;
mod logs;
mod popups;
mod preview;
mod table;
#[cfg(test)]
mod tests;

pub(crate) use ansi::{strip_ansi_if_present, wrapped_height};
#[cfg(test)]
pub(crate) use help::build_help;
pub(crate) use help::{HelpCache, refresh_help};

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Style;
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState};

use self::document::{
    draw_adjacent, draw_argocd, draw_diff, draw_dir, draw_explain, draw_find, draw_fleet,
    draw_gitops, draw_port_forwards, draw_pulse, draw_pvc_explore, draw_rbac, draw_scrollable,
    draw_timeline, draw_xray,
};
use self::header::{draw_compact_header, draw_header, draw_prompt, draw_status};
use self::help::draw_help;
use self::logs::draw_logs;
use self::popups::{
    draw_confirm, draw_containers, draw_contexts, draw_copy_picker, draw_drain, draw_flux_menu,
    draw_namespaces, draw_palette, draw_plugin_activity, draw_plugin_form,
    draw_port_forward_picker, draw_prompt_popup, draw_set_image, draw_skins, draw_snapshots,
    draw_sort_picker, draw_text_popup, draw_transfer_menu,
};
use self::preview::draw_table_with_preview;
use crate::app::{App, Mode};
use crate::theme;

/// Keep terminal output in one synchronized update per frame.
pub fn present<W: std::io::Write>(
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<W>>,
    app: &mut App,
) -> std::io::Result<()> {
    present_with(terminal, |frame| draw(frame, app))
}

/// Run `render` inside a synchronized terminal update with an RAII drop guard
/// so even a panic mid-frame emits `EndSynchronizedUpdate` and flushes.
pub fn present_with<W: std::io::Write>(
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<W>>,
    render: impl FnOnce(&mut Frame),
) -> std::io::Result<()> {
    use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};

    struct SyncUpdateGuard<'a, W: std::io::Write> {
        terminal: &'a mut ratatui::Terminal<ratatui::backend::CrosstermBackend<W>>,
        ended: bool,
    }

    impl<W: std::io::Write> SyncUpdateGuard<'_, W> {
        fn finish(mut self) -> std::io::Result<()> {
            self.ended = true;
            crossterm::execute!(self.terminal.backend_mut(), EndSynchronizedUpdate)
        }
    }

    impl<W: std::io::Write> Drop for SyncUpdateGuard<'_, W> {
        fn drop(&mut self) {
            if !self.ended {
                let _ = crossterm::execute!(self.terminal.backend_mut(), EndSynchronizedUpdate);
            }
        }
    }

    crossterm::queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    let guard = SyncUpdateGuard {
        terminal,
        ended: false,
    };
    let drawn = guard.terminal.draw(render).map(|_| ());
    // Attempt to release the screen even if the draw failed.
    let ended = guard.finish();
    drawn.and(ended)
}

/// Refresh layout after a resize before another input event can use its dimensions.
pub fn resize<B: ratatui::backend::Backend>(
    terminal: &mut ratatui::Terminal<B>,
    app: &mut App,
) -> Result<(), B::Error> {
    terminal.draw(|frame| draw(frame, app))?;
    Ok(())
}

pub fn draw(frame: &mut Frame, app: &mut App) {
    draw_base(frame, app);
    draw_plugin_activity(frame, app);
    if app.command_failure_visible() {
        draw_text_popup(frame, app, false);
    }
}

fn draw_base(frame: &mut Frame, app: &mut App) {
    let show_scrollbars = app.scrollbars_visible();
    // Fill the whole frame with the skin's background first (when enabled), so
    // every view that only sets foreground colors sits on it. Widgets that set
    // their own background (the selection bar, gauges, search highlights) still
    // win where they draw.
    if let Some(bg) = theme::background() {
        let area = frame.area();
        frame.buffer_mut().set_style(area, Style::default().bg(bg));
    }

    // Compact mode (ctrl-e) trades the 7-line header + footer for a single
    // header line, so a small tiled pane is almost all table. The prompt line
    // still appears while typing a command/filter; the status line and hint
    // crumbs are folded away (a flash + sync dot ride in the compact header).
    let compact = app.compact;
    let needs_prompt = matches!(
        app.mode,
        Mode::Command | Mode::Filter | Mode::LogFilter | Mode::DocFilter
    );

    // Fullscreen logs (F): the pane takes the whole frame — no header, status
    // line, or crumbs — so terminal text selection copies clean lines. The
    // prompt line stays while typing a filter, and the lookback prompt still
    // pops up over the logs.
    if app.logs.fullscreen
        && (matches!(app.mode, Mode::Logs | Mode::LogFilter)
            || (app.mode == Mode::Prompt && app.prompt_over_logs()))
    {
        let mut constraints = vec![Constraint::Min(3)];
        if needs_prompt {
            constraints.push(Constraint::Length(1));
        }
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(frame.area());
        draw_logs(frame, app, chunks[0]);
        if app.mode == Mode::Prompt {
            draw_prompt_popup(frame, app, chunks[0]);
        }
        if needs_prompt {
            draw_prompt(frame, app, chunks[1]);
        }
        return;
    }
    let document_mode = match app.mode {
        Mode::DocFilter => app.doc_filter_return,
        Mode::Command => app.palette_return,
        Mode::Confirm if app.confirm_over_document() => Mode::Detail,
        Mode::Prompt if app.prompt_over_document() => Mode::Detail,
        mode => mode,
    };
    if app.document_fullscreen && matches!(document_mode, Mode::Detail | Mode::Diff | Mode::Events)
    {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(0),
                Constraint::Length(u16::from(needs_prompt)),
            ])
            .split(frame.area());
        if document_mode == Mode::Diff {
            draw_diff(frame, show_scrollbars, true, &mut app.detail, chunks[0]);
        } else {
            let accent = if document_mode == Mode::Events {
                theme::peach()
            } else {
                theme::sky()
            };
            draw_scrollable(
                frame,
                show_scrollbars,
                true,
                &mut app.detail,
                chunks[0],
                accent,
            );
        }
        if app.mode == Mode::Command {
            draw_palette(frame, app, chunks[0]);
        }
        if app.mode == Mode::Confirm {
            draw_confirm(frame, app, chunks[0]);
        }
        if app.mode == Mode::Prompt {
            draw_prompt_popup(frame, app, chunks[0]);
        }
        if needs_prompt {
            draw_prompt(frame, app, chunks[1]);
        }
        return;
    }
    let mut constraints = vec![
        Constraint::Length(if app.hide_header {
            0
        } else if compact {
            1
        } else {
            7
        }), // header
        Constraint::Min(3), // body
    ];
    let prompt_idx = if !compact || needs_prompt {
        constraints.push(Constraint::Length(1));
        Some(constraints.len() - 1)
    } else {
        None
    };
    let status_idx = if !compact {
        constraints.push(Constraint::Length(1));
        Some(constraints.len() - 1)
    } else {
        None
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(frame.area());

    if !app.hide_header {
        if compact {
            draw_compact_header(frame, app, chunks[0]);
        } else {
            draw_header(frame, app, chunks[0]);
        }
    }

    match app.mode {
        Mode::Detail => draw_scrollable(
            frame,
            show_scrollbars,
            false,
            &mut app.detail,
            chunks[1],
            theme::sky(),
        ),
        Mode::Diff => draw_diff(frame, show_scrollbars, false, &mut app.detail, chunks[1]),
        Mode::Events => draw_scrollable(
            frame,
            show_scrollbars,
            false,
            &mut app.detail,
            chunks[1],
            theme::peach(),
        ),
        Mode::Logs | Mode::LogFilter => draw_logs(frame, app, chunks[1]),
        // The lookback prompt opens from the logs view — keep it underneath.
        Mode::Prompt if app.prompt_over_logs() => draw_logs(frame, app, chunks[1]),
        // While typing a doc search, keep drawing the view it was opened from
        // so the matches narrow live under the prompt.
        Mode::DocFilter => match app.doc_filter_return {
            Mode::Diff => draw_diff(frame, show_scrollbars, false, &mut app.detail, chunks[1]),
            Mode::Events => draw_scrollable(
                frame,
                show_scrollbars,
                false,
                &mut app.detail,
                chunks[1],
                theme::peach(),
            ),
            Mode::Help => draw_help(frame, app, chunks[1]),
            _ => draw_scrollable(
                frame,
                show_scrollbars,
                false,
                &mut app.detail,
                chunks[1],
                theme::sky(),
            ),
        },
        Mode::Help => draw_help(frame, app, chunks[1]),
        Mode::Pulse => draw_pulse(frame, app, chunks[1]),
        Mode::Xray => draw_xray(frame, app, chunks[1]),
        Mode::Rbac => draw_rbac(frame, app, chunks[1]),
        Mode::Explain => draw_explain(frame, app, chunks[1]),
        Mode::Gitops => draw_gitops(frame, app, chunks[1]),
        Mode::Argocd => draw_argocd(frame, app, chunks[1]),
        Mode::Adjacent => draw_adjacent(frame, app, chunks[1]),
        Mode::Timeline => draw_timeline(frame, app, chunks[1]),
        Mode::PortForwards => draw_port_forwards(frame, app, chunks[1]),
        Mode::Fleet => draw_fleet(frame, app, chunks[1]),
        Mode::Find => draw_find(frame, app, chunks[1]),
        Mode::PvcExplore => draw_pvc_explore(frame, app, chunks[1]),
        Mode::Dir => draw_dir(frame, app, chunks[1]),
        Mode::Confirm | Mode::Prompt if app.over_dir_browser() => draw_dir(frame, app, chunks[1]),
        Mode::FluxMenu if app.action_menu_over_argocd() => draw_argocd(frame, app, chunks[1]),
        Mode::Confirm | Mode::Prompt if app.over_argocd_view() => {
            draw_argocd(frame, app, chunks[1])
        }
        // A transfer confirmation or a guardrail prompt raised from the PVC
        // browser keeps the two panes underneath it, so you can still see what
        // is being copied where. Only that dialog: drawing an unrelated one
        // over the panes would suggest it was about them.
        Mode::Confirm | Mode::Prompt if app.over_pvc_browser() => {
            draw_pvc_explore(frame, app, chunks[1])
        }
        // The Flux warning for `e` in a document view, and the decoded Secret
        // update, keep the document underneath, like the view they return to.
        Mode::Confirm if app.confirm_over_document() => draw_scrollable(
            frame,
            show_scrollbars,
            false,
            &mut app.detail,
            chunks[1],
            theme::sky(),
        ),
        Mode::Prompt if app.prompt_over_document() => draw_scrollable(
            frame,
            show_scrollbars,
            false,
            &mut app.detail,
            chunks[1],
            theme::sky(),
        ),
        // While the palette is open, keep drawing the view it was opened
        // from, so a global `:` never flashes the table underneath it.
        Mode::Command => match app.palette_return {
            Mode::Diff => draw_diff(frame, show_scrollbars, false, &mut app.detail, chunks[1]),
            Mode::Events => draw_scrollable(
                frame,
                show_scrollbars,
                false,
                &mut app.detail,
                chunks[1],
                theme::peach(),
            ),
            Mode::Detail => draw_scrollable(
                frame,
                show_scrollbars,
                false,
                &mut app.detail,
                chunks[1],
                theme::sky(),
            ),
            Mode::Logs => draw_logs(frame, app, chunks[1]),
            Mode::Help => draw_help(frame, app, chunks[1]),
            Mode::Pulse => draw_pulse(frame, app, chunks[1]),
            Mode::Xray => draw_xray(frame, app, chunks[1]),
            Mode::Rbac => draw_rbac(frame, app, chunks[1]),
            Mode::Explain => draw_explain(frame, app, chunks[1]),
            Mode::Gitops => draw_gitops(frame, app, chunks[1]),
            Mode::Argocd => draw_argocd(frame, app, chunks[1]),
            Mode::Adjacent => draw_adjacent(frame, app, chunks[1]),
            Mode::Timeline => draw_timeline(frame, app, chunks[1]),
            Mode::PortForwards => draw_port_forwards(frame, app, chunks[1]),
            Mode::Fleet => draw_fleet(frame, app, chunks[1]),
            Mode::Find => draw_find(frame, app, chunks[1]),
            Mode::PvcExplore => draw_pvc_explore(frame, app, chunks[1]),
            Mode::Dir => draw_dir(frame, app, chunks[1]),
            Mode::Containers => {
                draw_table_with_preview(frame, app, chunks[1]);
                draw_containers(frame, app, chunks[1]);
            }
            Mode::Confirm => {
                if app.over_argocd_view() {
                    draw_argocd(frame, app, chunks[1]);
                } else {
                    draw_table_with_preview(frame, app, chunks[1]);
                }
                draw_confirm(frame, app, chunks[1]);
            }
            Mode::FluxMenu => {
                if app.action_menu_over_argocd() {
                    draw_argocd(frame, app, chunks[1]);
                } else {
                    draw_table_with_preview(frame, app, chunks[1]);
                }
                draw_flux_menu(frame, app, chunks[1]);
            }
            Mode::TransferMenu => {
                draw_table_with_preview(frame, app, chunks[1]);
                draw_transfer_menu(frame, app, chunks[1]);
            }
            Mode::Skins => {
                draw_table_with_preview(frame, app, chunks[1]);
                draw_skins(frame, app, chunks[1]);
            }
            Mode::Snapshots => {
                draw_table_with_preview(frame, app, chunks[1]);
                draw_snapshots(frame, app, chunks[1]);
            }
            _ => draw_table_with_preview(frame, app, chunks[1]),
        },
        _ => draw_table_with_preview(frame, app, chunks[1]),
    }

    match app.mode {
        Mode::Drain => draw_drain(frame, app, chunks[1]),
        Mode::Confirm | Mode::Prompt if app.drain_confirmation() => {
            draw_drain(frame, app, chunks[1])
        }
        Mode::Namespaces => draw_namespaces(frame, app, chunks[1]),
        Mode::Contexts => draw_contexts(frame, app, chunks[1]),
        Mode::SortPicker => draw_sort_picker(frame, app, chunks[1]),
        Mode::CopyPicker => draw_copy_picker(frame, app, chunks[1]),
        Mode::Containers => draw_containers(frame, app, chunks[1]),
        Mode::SetImage => draw_set_image(frame, app, chunks[1]),
        Mode::Confirm => draw_confirm(frame, app, chunks[1]),
        // The rename prompt opens from the context switcher — keep the
        // picker visible underneath it.
        Mode::Prompt if app.prompt_over_contexts() => {
            draw_contexts(frame, app, chunks[1]);
            draw_prompt_popup(frame, app, chunks[1]);
        }
        Mode::Prompt => draw_prompt_popup(frame, app, chunks[1]),
        Mode::Command => draw_palette(frame, app, chunks[1]),
        Mode::FluxMenu => draw_flux_menu(frame, app, chunks[1]),
        Mode::TransferMenu => draw_transfer_menu(frame, app, chunks[1]),
        Mode::Skins => draw_skins(frame, app, chunks[1]),
        Mode::Snapshots => draw_snapshots(frame, app, chunks[1]),
        Mode::PortForwardPicker => draw_port_forward_picker(frame, app, chunks[1]),
        Mode::PluginForm => draw_plugin_form(frame, app),
        _ => {}
    }

    if let Some(i) = prompt_idx {
        draw_prompt(frame, app, chunks[i]);
    }
    if let Some(i) = status_idx {
        draw_status(frame, app, chunks[i]);
    }
}

fn draw_border_scrollbar(
    frame: &mut Frame,
    show_scrollbars: bool,
    area: Rect,
    position: usize,
    max_offset: usize,
    visible: usize,
    horizontal: bool,
) {
    if !show_scrollbars || max_offset == 0 || visible == 0 || area.width < 3 || area.height < 3 {
        return;
    }
    let (orientation, track) = if horizontal {
        (
            ScrollbarOrientation::HorizontalBottom,
            Rect::new(area.x + 1, area.bottom() - 1, area.width - 2, 1),
        )
    } else {
        (
            ScrollbarOrientation::VerticalRight,
            Rect::new(area.right() - 1, area.y + 1, 1, area.height - 2),
        )
    };
    let track = track.intersection(frame.area());
    if track.is_empty() {
        return;
    }
    // Ratatui uses content_length - 1 as the maximum position, then adds
    // the viewport length to calculate the thumb size.
    let mut state = ScrollbarState::new(max_offset.saturating_add(1))
        .position(position.min(max_offset))
        .viewport_content_length(visible);
    let scrollbar = Scrollbar::new(orientation)
        .thumb_symbol(if horizontal { "─" } else { "│" })
        .track_symbol(Some(if horizontal { "─" } else { "│" }))
        .begin_symbol(None)
        .end_symbol(None)
        .thumb_style(Style::default().fg(theme::text()))
        .track_style(theme::dim());
    frame.render_stateful_widget(scrollbar, track, &mut state);
}

fn draw_document_scrollbars(
    frame: &mut Frame,
    show_scrollbars: bool,
    view: &crate::app::Scrollable,
    area: Rect,
) {
    let (rows, widest) = view.scroll_dimensions();
    let height = usize::from(area.height.saturating_sub(2));
    let width = usize::from(area.width.saturating_sub(2));
    draw_border_scrollbar(
        frame,
        show_scrollbars,
        area,
        view.scroll,
        rows.saturating_sub(height),
        height,
        false,
    );
    if !view.wrap && (widest > width || view.hscroll > 0) {
        draw_border_scrollbar(
            frame,
            show_scrollbars,
            area,
            view.hscroll,
            widest.saturating_sub(1),
            width,
            true,
        );
    }
}
