use super::ansi::*;
use super::document::*;
use super::header::*;
use super::help::*;
use super::logs::*;
use super::popups::*;
use super::table::*;
use super::*;
use crate::app::SuggestKind;
use crate::keymap::Action;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use unicode_width::UnicodeWidthStr;

#[test]
fn skip_columns_keeps_styles_and_pads_split_wide_glyphs() {
    let red = Style::default().fg(Color::Red);
    let line = Line::from(vec![Span::styled("ab", red), Span::raw("日本c")]);
    let cut = skip_columns(line.clone(), 3);
    assert_eq!(cut.to_string(), " 本c");
    assert_eq!(cut.spans.len(), 1);
    assert_eq!(skip_columns(line.clone(), 1).spans[0].style, red);
    assert_eq!(skip_columns(line, 99).width(), 0);

    let joined = Line::from("👩‍💻xEND");
    assert_eq!(joined.width(), 6);
    assert_eq!(skip_columns(joined.clone(), 2).to_string(), "xEND");
    assert_eq!(skip_columns(joined, 1).to_string(), " xEND");
}

/// The PVC browser pads file names into a fixed column. A CJK name is
/// twice as wide as it is long, so counting characters would push the size
/// column through the pane border.
#[test]
fn clip_to_width_measures_terminal_columns() {
    assert_eq!(clip_to_width("abc", 5), "abc");
    assert_eq!(clip_to_width("abcdef", 4), "abc…");
    // Six characters, twelve columns wide.
    assert_eq!("日本語ファイル".width(), 14);
    let clipped = clip_to_width("日本語ファイル", 8);
    assert!(
        clipped.width() <= 8,
        "{clipped:?} is {} wide",
        clipped.width()
    );
    assert!(clipped.ends_with('…'));
    // No room even for the ellipsis.
    assert_eq!(clip_to_width("abc", 0), "");
}

#[tokio::test]
async fn palette_title_fits_wide_and_narrow_terminals() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};

    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(crate::k8s::Cluster::fake(), tx);
    app.all_contexts = vec!["gke-west".into()];
    for c in ":pods @gke".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
            .unwrap();
    }
    for custom_keys in [false, true] {
        if custom_keys {
            let cfg: crate::config::Config =
                toml::from_str("[keys.command]\ndown = 'ctrl-n'\nup = 'ctrl-p'\naccept = 'ctrl-y'")
                    .unwrap();
            app.keymap = crate::keymap::Keymap::compile(&cfg.keys).unwrap();
        }
        let keys = key_hint(
            &app,
            "command",
            &[
                (Action::Down, "next"),
                (Action::Up, "previous"),
                (Action::Complete, "fill"),
                (Action::Accept, "run"),
            ],
        )
        .to_string();
        for (width, expected) in [
            (100, format!(" commands & resources ({keys}) ")),
            (60, format!(" {keys} ")),
            (
                30,
                format!(
                    " {} ",
                    key_hint(&app, "command", &[(Action::Accept, "run")])
                ),
            ),
        ] {
            let mut terminal = Terminal::new(TestBackend::new(width, 12)).unwrap();
            terminal
                .draw(|f| draw_palette(f, &mut app, f.area()))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let title = (0..width)
                .map(|x| buffer[(x, 8)].symbol())
                .collect::<String>();
            assert!(title.contains(&expected), "width {width}: {title:?}");
            assert!(title.contains('╮'), "missing right border: {title:?}");
        }
    }
}

#[tokio::test]
async fn help_shows_the_contexts_action_unbound_until_configured() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(crate::k8s::Cluster::fake(), tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE))
        .unwrap();
    let row = |app: &App| {
        build_help(app, 120)
            .0
            .iter()
            .map(Line::to_string)
            .find(|line| line.ends_with("context switcher"))
            .unwrap()
    };
    assert!(row(&app).contains("unbound"), "{}", row(&app));
    let cfg: crate::config::Config = toml::from_str("[keys.table]\ncontexts = 'ctrl-y'").unwrap();
    app.keymap = crate::keymap::Keymap::compile(&cfg.keys).unwrap();
    assert!(row(&app).contains("ctrl-y"), "{}", row(&app));
}

#[tokio::test]
async fn help_cache_tracks_inputs_and_reuses_lines_when_scrolling() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(crate::k8s::Cluster::fake(), tx);
    let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
    app.handle_key(key(KeyCode::Char('?'))).unwrap();
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal.draw(|f| draw(f, &mut app)).unwrap();
    let initial = app.help_cache.as_ref().unwrap().lines.as_ptr();
    app.handle_key(key(KeyCode::Down)).unwrap();
    terminal.draw(|f| draw(f, &mut app)).unwrap();
    assert_eq!(initial, app.help_cache.as_ref().unwrap().lines.as_ptr());
    for step in 0..7 {
        match step {
            0 => app.plugins.push(crate::config::Plugin {
                name: "plugin sample".into(),
                key: "ctrl-p".into(),
                ..Default::default()
            }),
            1 => app.bookmarks.push(crate::config::Bookmark {
                name: "bookmark sample".into(),
                ..Default::default()
            }),
            2 => app.workspaces.push(crate::config::Workspace {
                name: "workspace sample".into(),
                ..Default::default()
            }),
            3 => app.workspaces[0]
                .views
                .push(crate::config::WorkspaceView::default()),
            4 => {
                let cfg: crate::config::Config =
                    toml::from_str("[keys.table]\nlogs = [\"ctrl-l\"]").unwrap();
                app.keymap = crate::keymap::Keymap::compile(&cfg.keys).unwrap();
            }
            5 => {
                app.handle_key(key(KeyCode::Char('/'))).unwrap();
                for c in "sample".chars() {
                    app.handle_key(key(KeyCode::Char(c))).unwrap();
                }
                app.handle_key(key(KeyCode::Enter)).unwrap();
            }
            _ => terminal.backend_mut().resize(60, 30),
        }
        // The scrollbar hides on a timer; a slow run must not let it
        // vanish between the cached and the fresh draw.
        app.scrollbar_activity = None;
        let previous_key = app.help_cache.as_ref().unwrap().key;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let width = usize::from(terminal.backend().buffer().area.width.saturating_sub(2));
        let cache = app.help_cache.as_ref().unwrap();
        assert_ne!(previous_key, cache.key, "step {step}");
        assert_eq!(
            (
                cache.lines.clone(),
                cache.title.clone(),
                cache.sections.clone()
            ),
            build_help(&app, width)
        );
        let cached = terminal.backend().buffer().clone();
        app.help_cache = None;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert_eq!(&cached, terminal.backend().buffer());
    }
}

#[test]
fn direct_cells_match_table_rendering() {
    use ratatui::buffer::Buffer;
    use ratatui::widgets::{Cell, Row, StatefulWidget, Table, TableState};
    for width in [0, 1, 2, 5, 20] {
        for alignment in [Alignment::Left, Alignment::Center, Alignment::Right] {
            for selected in [false, true] {
                for value in [
                    "",
                    "plain",
                    "界e\u{301}界",
                    "first\nsecond",
                    "a long clipped value",
                ] {
                    let text = Text::from(Line::from(vec![
                        Span::styled(value, Style::default().fg(Color::Red)),
                        Span::styled("!", Style::default().add_modifier(Modifier::BOLD)),
                    ]))
                    .alignment(alignment);
                    let area = Rect::new(0, 0, width, 1);
                    let mut expected = Buffer::empty(area);
                    let mut actual = Buffer::empty(area);
                    let row = theme::header_row();
                    let cell_style = Style::default().bg(Color::Blue);
                    let mut state = TableState::default().with_selected(selected.then_some(0));
                    StatefulWidget::render(
                        Table::new(
                            [Row::new([Cell::from(text.clone()).style(cell_style)]).style(row)],
                            [Constraint::Length(width)],
                        )
                        .row_highlight_style(theme::selected_row()),
                        area,
                        &mut expected,
                        &mut state,
                    );
                    RenderCell::from(text).style(cell_style).render(
                        area,
                        &mut actual,
                        row,
                        selected.then(theme::selected_row),
                    );
                    // Ratatui's `Span::render` resets trailing cells of
                    // wide glyphs to `Color::Reset`, whereas
                    // `render_line_slice` preserves the cell background.
                    if !selected {
                        let mut x = 0u16;
                        while x < width {
                            let w = expected[(x, 0)].symbol().width().max(1) as u16;
                            for dx in 1..w {
                                if x + dx < width {
                                    expected[(x + dx, 0)].set_bg(Color::Blue);
                                }
                            }
                            x += w;
                        }
                    }
                    assert_eq!(
                        actual, expected,
                        "{width} {alignment:?} {selected} {value:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn render_slice_matches_full_render_across_scroll_offsets() {
    use ratatui::buffer::Buffer;
    for col_width in [0usize, 1, 4, 8, 15] {
        for alignment in [Alignment::Left, Alignment::Center, Alignment::Right] {
            for selected in [false, true] {
                for value in ["", "plain", "界e\u{301}界", "a long clipped value"] {
                    let text = Text::from(Line::from(vec![
                        Span::styled(value, Style::default().fg(Color::Red)),
                        Span::styled("!", Style::default().add_modifier(Modifier::BOLD)),
                    ]))
                    .alignment(alignment);
                    let row = theme::header_row();
                    let cell_style = Style::default().bg(Color::Blue);
                    let sel = selected.then(theme::selected_row);
                    let cell = RenderCell::from(text).style(cell_style);
                    let full_area = Rect::new(0, 0, col_width as u16, 1);
                    let mut full = Buffer::empty(full_area);
                    cell.render(full_area, &mut full, row, sel);

                    for start in 0..=col_width {
                        for vis_width in [0usize, 1, 2, 5, col_width.saturating_sub(start)] {
                            let vis_width = vis_width.min(col_width.saturating_sub(start));
                            let dst = Rect::new(0, 0, vis_width as u16, 1);
                            let mut actual = Buffer::empty(dst);
                            cell.render_slice(col_width, start, dst, &mut actual, row, sel);

                            // Build expected slice by copying whole symbols from the full render,
                            // leaving split wide glyphs at either edge as spaces.
                            let mut expected = Buffer::empty(dst);
                            expected.set_style(dst, row);
                            expected.set_style(dst, cell_style);
                            if let Some(s) = sel {
                                expected.set_style(dst, s);
                            }
                            let end = start + vis_width;
                            let mut x = 0usize;
                            while x < end {
                                let src = &full[(x as u16, 0)];
                                let w = src.symbol().width().max(1);
                                if x >= start && x + w <= end {
                                    let target = &mut expected[((x - start) as u16, 0)];
                                    target.set_symbol(src.symbol());
                                    target.set_style(src.style());
                                    for dx in 1..w {
                                        expected[((x - start + dx) as u16, 0)] =
                                            full[((x + dx) as u16, 0)].clone();
                                    }
                                }
                                x += w;
                            }
                            assert_eq!(
                                actual, expected,
                                "col={col_width} start={start} vis={vis_width} {alignment:?} {selected} {value:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn render_slice_handles_u16_max_column_and_oversized_content() {
    use ratatui::buffer::Buffer;
    let col_width = usize::from(u16::MAX);
    // Exceeds u16::MAX so ratatui's Span::render into a Rect(0, 0, u16::MAX, 1)
    // would have panicked at index (65535, 0) (#1123).
    let huge = format!("{}TAIL", "a".repeat(col_width + 500));
    for alignment in [Alignment::Left, Alignment::Center, Alignment::Right] {
        let cell = RenderCell::from(Text::from(huge.as_str()).alignment(alignment));
        for source_start in [0usize, 100, col_width - 10] {
            let dst = Rect::new(0, 0, 10, 1);
            let mut buf = Buffer::empty(dst);
            cell.render_slice(
                col_width,
                source_start,
                dst,
                &mut buf,
                Style::default(),
                None,
            );
            let rendered: String = (0..10).map(|x| buf[(x, 0)].symbol()).collect();
            match (alignment, source_start) {
                (Alignment::Right, s) if s == col_width - 10 => {
                    assert_eq!(rendered, "aaaaaaTAIL");
                }
                _ => {
                    assert_eq!(rendered, "aaaaaaaaaa");
                }
            }
        }
    }
}

/// A describe/YAML/diff document is a snapshot — the status bar must not
/// claim it's live (#175 follow-up report from Discord).
#[test]
fn sync_indicator_labels_static_documents() {
    assert_eq!(
        sync_indicator(Mode::Table, Mode::Detail, true, false).0,
        "● live"
    );
    assert_eq!(
        sync_indicator(Mode::Table, Mode::Detail, false, false).0,
        "○ syncing"
    );
    assert_eq!(
        sync_indicator(Mode::Detail, Mode::Detail, true, false).0,
        "○ static"
    );
    assert_eq!(
        sync_indicator(Mode::Diff, Mode::Detail, true, false).0,
        "○ static"
    );
    // `/` search inside a document keeps the static label…
    assert_eq!(
        sync_indicator(Mode::DocFilter, Mode::Detail, true, false).0,
        "○ static"
    );
    // …but searching help (not resource data) doesn't.
    assert_eq!(
        sync_indicator(Mode::DocFilter, Mode::Help, true, false).0,
        "● live"
    );
    // Events are watch-backed, genuinely live.
    assert_eq!(
        sync_indicator(Mode::Events, Mode::Detail, true, false).0,
        "● live"
    );
    // A view RBAC only lets list is current to the last poll, not live.
    assert_eq!(
        sync_indicator(Mode::Table, Mode::Detail, true, true).0,
        "● polling"
    );
    assert_eq!(
        sync_indicator(Mode::Table, Mode::Detail, false, true).0,
        "○ syncing"
    );
    assert_eq!(
        sync_indicator(Mode::Detail, Mode::Detail, true, true).0,
        "○ static"
    );
}

#[test]
fn header_title_shows_connected_kubernetes_revision() {
    assert_eq!(line_text(&header_title("", None)), " sofka ");
    assert_eq!(
        line_text(&header_title("v1.36.2-eks-bca9cf6", None)),
        " sofka · K8s Rev: v1.36.2-eks-bca9cf6 "
    );
}

#[test]
fn header_title_shows_an_available_update() {
    assert_eq!(
        line_text(&header_title("v1.36.2", Some("0.32.0"))),
        " sofka · K8s Rev: v1.36.2 · v0.32.0 available "
    );
}

/// Deficit: a Flex column whose content fits inside its weight-share takes
/// only what it needs — the padding it would have hoarded under a pure
/// Fill split goes to the column that's actually starved (#166).
#[test]
fn width_deficit_trims_padding_before_data() {
    // NAME needs 10 but weighs 6; EXTERNAL-IP needs 15 and weighs 1.
    let cols = [
        (ColWidth::Flex(6), 10),
        (ColWidth::Flex(1), 15),
        (ColWidth::Cap(7), 3),
    ];
    let widths = distribute_column_widths(28, &cols);
    // 28 - AGE(3) = 25 for the flex pair: NAME's share (25*6/7 = 21)
    // covers its 10, so EXTERNAL-IP gets the remaining 15 in full.
    assert_eq!(widths, vec![10, 15, 3]);
}

/// Surplus: everyone gets their content width, then the leftover spreads
/// by weight so NAME still dominates a wide window.
#[test]
fn width_surplus_spreads_by_weight() {
    let cols = [(ColWidth::Flex(6), 10), (ColWidth::Flex(2), 5)];
    let widths = distribute_column_widths(55, &cols);
    // 55 - 15 needed = 40 surplus → 30/10 by weight.
    assert_eq!(widths, vec![40, 15]);
    assert_eq!(widths.iter().map(|&w| u32::from(w)).sum::<u32>(), 55);
}

/// A genuinely too-narrow window falls back to weight shares for the
/// unsatisfiable columns — the old Fill behavior, minus the padding.
#[test]
fn width_hard_deficit_shares_by_weight() {
    let cols = [(ColWidth::Flex(6), 100), (ColWidth::Flex(1), 100)];
    let widths = distribute_column_widths(21, &cols);
    assert_eq!(widths, vec![18, 3]);
}

/// Exact widths are honored verbatim; caps shrink to content but never
/// grow past the ceiling.
#[test]
fn width_exact_and_cap_rules() {
    let cols = [
        (ColWidth::Exact(12), 3),
        (ColWidth::Cap(19), 7),
        (ColWidth::Cap(19), 25),
        (ColWidth::Flex(1), 5),
    ];
    let widths = distribute_column_widths(60, &cols);
    assert_eq!(widths[0], 12, "user width kept even when content is short");
    assert_eq!(widths[1], 7, "cap shrinks to the widest visible value");
    assert_eq!(widths[2], 19, "cap still bounds long content");
    // Flex takes its 5 plus the whole surplus (60 - 12 - 7 - 19 = 22).
    assert_eq!(widths[3], 22);
}

/// `set_background(true)` fills the whole frame — including cells no widget
/// draws on and popup regions cleared by `Clear` — with the skin's `base`,
/// while `false` leaves the terminal background (Reset) untouched.
#[tokio::test]
async fn background_fill_paints_base_when_enabled() {
    use crate::app::Suggestion;
    use crate::k8s::Cluster;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let _theme = theme::test_guard();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(Cluster::fake(), tx);
    app.command = "de".into();
    app.mode = Mode::Command; // draw a popup so a Clear region is exercised
    app.cmd_suggestions = vec![Suggestion {
        label: "deployments".into(),
        kind: SuggestKind::Resource,
    }];

    let render = |app: &mut App| {
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        term.backend().buffer().clone()
    };

    // Assertions avoid the exact palette value (theme state is a shared
    // global that parallel tests mutate); they check the fill *behavior*.
    theme::set_background(false);
    let off = render(&mut app);
    // Off: an untouched corner keeps the terminal default background.
    assert_eq!(off[(0, 0)].bg, ratatui::style::Color::Reset);

    theme::set_background(true);
    let on = render(&mut app);
    // On: the corner (no widget draws there) is now a solid fill, and at
    // least one full row — popup interior included — shares that one color.
    let fill = on[(0, 0)].bg;
    assert_ne!(fill, ratatui::style::Color::Reset);
    assert!(
        (0..on.area.height).any(|y| (0..on.area.width).all(|x| on[(x, y)].bg == fill)),
        "expected a row uniformly filled with the background color"
    );

    theme::set_background(false); // don't leak global state to other tests
}

#[tokio::test]
async fn a_running_copy_draws_its_bar_in_the_size_column() {
    use crate::app::{TransferAnchor, TransferProgress};
    use crate::k8s::Cluster;
    use crate::pvcexplore::{Entry, EntryKind};
    use ratatui::{Terminal, backend::TestBackend};

    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(Cluster::fake(), tx);
    let entry = |name: &str, size| Entry {
        name: name.into(),
        kind: EntryKind::File,
        size: Some(size),
        link_target: String::new(),
    };
    app.mode = Mode::PvcExplore;
    app.pvc.active = true;
    app.pvc.claim = "data".into();
    app.pvc.namespace = "default".into();
    app.pvc.remote_path = "/srv".into();
    app.pvc.remote = vec![entry("big.tar", 5_368_709_120), entry("small.txt", 12)];
    app.pvc.remote_state.select(Some(0));
    app.transfers.push(TransferProgress::fake(
        app.generation,
        TransferAnchor {
            pane: crate::app::Pane::Remote,
            claim: "default/data".into(),
            dir: "/srv".into(),
            name: "big.tar".into(),
        },
        5_368_709_120 / 2,
        5_368_709_120,
    ));

    let mut term = Terminal::new(TestBackend::new(80, 20)).unwrap();
    term.draw(|f| draw(f, &mut app)).unwrap();
    let buffer = term.backend().buffer().clone();
    let row = |y: u16| {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
    };
    // The volume pane is the right half; find the two rows in it.
    let copying = (0..buffer.area.height)
        .map(row)
        .find(|line| line.contains("big.tar"))
        .unwrap_or_default();
    let idle = (0..buffer.area.height)
        .map(row)
        .find(|line| line.contains("small.txt"))
        .unwrap_or_default();

    // Half of a 5 GB copy: four filled cells and four of track, in the
    // eight columns the size would have occupied.
    assert!(
        copying.contains("\u{2588}\u{2588}\u{2588}\u{2588}\u{2591}\u{2591}\u{2591}\u{2591}"),
        "{copying:?}"
    );
    assert!(!copying.contains("5.0G"), "the bar replaces the size");
    // And the row next to it is untouched, so the column still lines up.
    assert!(idle.contains("12B"), "{idle:?}");
    // Char columns, not byte offsets: a box-drawing cell is three bytes.
    let column = |line: &str, needle: &str| {
        line.find(needle)
            .map(|at| line[..at].chars().count())
            .unwrap_or_default()
    };
    assert_eq!(
        column(&copying, "\u{2588}\u{2588}\u{2588}\u{2588}"),
        column(&idle, "     12B"),
        "the bar starts where the size column does"
    );
}

#[tokio::test]
async fn a_local_row_wears_its_bar_too() {
    // The two panes are looked up by different strings — the volume's
    // directory and the local path — so a renderer that asked for one
    // when it meant the other would lose every upload's bar.
    use crate::app::{TransferAnchor, TransferProgress};
    use crate::k8s::Cluster;
    use crate::pvcexplore::{Entry, EntryKind};
    use ratatui::{Terminal, backend::TestBackend};

    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(Cluster::fake(), tx);
    app.mode = Mode::PvcExplore;
    app.pvc.active = true;
    app.pvc.claim = "data".into();
    app.pvc.namespace = "default".into();
    app.pvc.remote_path = "/srv".into();
    app.pvc.local_path = std::path::PathBuf::from("/tmp/here");
    app.pvc.local = vec![Entry {
        name: "notes.txt".into(),
        kind: EntryKind::File,
        size: Some(4_000),
        link_target: String::new(),
    }];
    app.transfers.push(TransferProgress::fake(
        app.generation,
        TransferAnchor {
            pane: crate::app::Pane::Local,
            claim: "default/data".into(),
            dir: "/tmp/here".into(),
            name: "notes.txt".into(),
        },
        2_000,
        4_000,
    ));

    let mut term = Terminal::new(TestBackend::new(80, 20)).unwrap();
    term.draw(|f| draw(f, &mut app)).unwrap();
    let buffer = term.backend().buffer().clone();
    let row = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .find(|line| line.contains("notes.txt"))
        .unwrap_or_default();
    assert!(
        row.contains("\u{2588}\u{2588}\u{2588}\u{2588}\u{2591}\u{2591}\u{2591}\u{2591}"),
        "{row:?}"
    );
}

#[test]
fn all_ready_requires_full_fraction() {
    assert!(all_ready("2/2"));
    assert!(all_ready("0/0"));
    assert!(!all_ready("1/2"));
    assert!(!all_ready("0/1"));
    // Non-fraction cells (other kinds' status columns) never trigger it.
    assert!(all_ready("Ready"));
}

/// The scroll math (`wrapped_height`) and the renderer (`wrap_line`) must
/// produce the same row count for any input, or follow/clamping drifts.
#[test]
fn wrapped_height_matches_wrap_line() {
    let cases = [
        "",
        "short",
        "exactly-ten",
        "a much longer plain ascii log line that wraps a few times over",
        // Tabs and other ASCII controls are zero-width.
        "column\tvalue\tthat wraps near a boundary",
        // ANSI escapes are zero-width.
        "\x1b[33mwarn\x1b[0m something colorful happened in the reconcile loop",
        // Wide CJK glyphs take two columns and never straddle a break.
        "日本語のログ行 with mixed ascii ワイド文字",
        // Combining mark (zero width) + multi-byte.
        "cafe\u{301} naïve élan über — dash",
        // Lone ESC and non-SGR CSI are swallowed.
        "\x1bodd \x1b[2Kcleared line",
    ];
    for w in [1usize, 3, 10, 37, 120] {
        for raw in cases {
            let rendered = render_log_line(raw, "");
            let rows = wrap_line(rendered, w).len();
            assert_eq!(
                wrapped_height(raw, w),
                rows,
                "height/split disagree for {raw:?} at width {w}"
            );
        }
    }
}

#[test]
fn wrapped_height_counts_columns_not_bytes() {
    assert_eq!(wrapped_height("", 10), 1); // empty line still takes a row
    assert_eq!(wrapped_height("aaaaaaaaaa", 10), 1); // exact fit
    assert_eq!(wrapped_height("aaaaaaaaaab", 10), 2);
    // 5 wide chars = 10 columns → one row at width 10, not "5 chars fit".
    assert_eq!(wrapped_height("五五五五五", 10), 1);
    assert_eq!(wrapped_height("五五五五五五", 10), 2);
    // ANSI escapes don't consume columns.
    assert_eq!(wrapped_height("\x1b[31maaaaaaaaaa\x1b[0m", 10), 1);
}

#[test]
fn centered_rect_with_min_keeps_popups_readable() {
    let area = Rect {
        x: 10,
        y: 20,
        width: 100,
        height: 20,
    };
    assert_eq!(
        centered_rect_with_min(50, 20, 56, 7, area),
        Rect {
            x: 32,
            y: 26,
            width: 56,
            height: 7,
        }
    );

    let tiny = Rect {
        x: 3,
        y: 4,
        width: 40,
        height: 5,
    };
    assert_eq!(centered_rect_with_min(50, 20, 56, 7, tiny), tiny);
}

#[tokio::test]
async fn confirm_hint_mentions_force_only_when_supported() {
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let app = App::new(crate::k8s::Cluster::fake(), tx);
    assert!(
        confirm_action_hint(&app, true)
            .to_string()
            .contains("toggle force")
    );
    assert!(
        !confirm_action_hint(&app, false)
            .to_string()
            .contains("toggle force")
    );
    assert!(
        confirm_action_hint(&app, true)
            .to_string()
            .contains("cascade")
    );
    assert!(
        !confirm_action_hint(&app, false)
            .to_string()
            .contains("cascade")
    );
}

/// `⏎` on an Argo CD row opens the Argo CD view, so the hint must not
/// also call it YAML.
#[tokio::test]
async fn argocd_rows_hint_enter_as_the_argo_view() {
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(crate::k8s::Cluster::fake(), tx);
    app.switch_kind("applications");
    let text: Vec<String> = header_hints(&app).iter().map(line_text).collect();
    let text = text.join("\n");
    assert!(text.contains("argo view"), "{text}");
    assert_eq!(text.matches("yaml").count(), 1, "{text}");
}

#[tokio::test]
async fn helmrelease_rows_hint_the_chart_version_key() {
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(crate::k8s::Cluster::fake(), tx);
    app.switch_kind("helmreleases");
    let text: Vec<String> = header_hints(&app).iter().map(line_text).collect();
    let text = text.join("\n");
    assert!(text.contains("i version"), "{text}");
}

#[tokio::test]
async fn namespace_rows_hint_the_ns_resources_key() {
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(crate::k8s::Cluster::fake(), tx);
    app.switch_kind("namespaces");
    let text: Vec<String> = header_hints(&app).iter().map(line_text).collect();
    let text = text.join("\n");
    assert!(text.contains("R resources"), "{text}");
}

#[tokio::test]
async fn csr_rows_hint_both_approve_and_deny() {
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(crate::k8s::Cluster::fake(), tx);
    app.switch_kind("certificatesigningrequests");
    let text: Vec<String> = header_hints(&app).iter().map(line_text).collect();
    let text = text.join("\n");
    assert!(text.contains("V approve"), "{text}");
    assert!(text.contains("N deny"), "{text}");
}

/// `⏎` on a ResourceSet or FluxInstance opens the GitOps view; the same
/// plural in another group still opens YAML.
#[tokio::test]
async fn flux_operator_owner_rows_hint_enter_as_the_gitops_view() {
    for (group, gitops) in [("fluxcd.controlplane.io", true), ("example.com", false)] {
        for (kind, plural) in [
            ("ResourceSet", "resourcesets"),
            ("FluxInstance", "fluxinstances"),
        ] {
            let (tx, _rx) = tokio::sync::mpsc::channel(16);
            let mut app = App::new(crate::k8s::Cluster::fake(), tx);
            app.cluster.register_kind(group, kind, plural, true);
            app.switch_kind(plural);
            let text: Vec<String> = header_hints(&app).iter().map(line_text).collect();
            let text = text.join("\n");
            assert_eq!(text.contains("gitops"), gitops, "{group} {text}");
            assert_eq!(text.matches("yaml").count(), 1, "{text}");
        }
    }
}

#[tokio::test]
async fn the_header_names_a_non_default_layout() {
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(crate::k8s::Cluster::fake(), tx);
    let cfg: crate::config::Config =
        toml::from_str("[views.\"pods:images\"]\ncolumns = [{ name = \"X\", path = \"/x\" }]\n")
            .unwrap();
    app.user_views = crate::views::compile(&cfg.views).0;
    app.switch_kind("pods");
    let header = |app: &mut App| {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        let buffer = term.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .find(|line| line.contains("Resource:"))
            .unwrap_or_default()
    };
    assert!(!header(&mut app).contains("pods:"), "{}", header(&mut app));
    app.switch_kind("pods:images");
    assert!(
        header(&mut app).contains("pods:images"),
        "{}",
        header(&mut app)
    );
}

/// With a configured drill, `⏎` runs the drill, so the hint names its
/// target and keeps YAML on its own key.
#[tokio::test]
async fn a_configured_drill_is_hinted_instead_of_yaml() {
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(crate::k8s::Cluster::fake(), tx);
    let (views, warnings) = crate::views::compile(&std::collections::HashMap::from([(
        "applications".to_string(),
        crate::config::ViewConfig {
            drill: Some(crate::config::DrillConfig {
                kind: "secrets".to_string(),
                labels: None,
                fields: Some("metadata.name={name}".to_string()),
            }),
            ..Default::default()
        },
    )]));
    assert!(warnings.is_empty(), "{warnings:?}");
    app.user_views = views;
    app.switch_kind("applications");
    let text: Vec<String> = header_hints(&app).iter().map(line_text).collect();
    let text = text.join("\n");
    assert!(text.contains("secrets"), "{text}");
    assert!(!text.contains("argo view"), "{text}");
    assert_eq!(text.matches("yaml").count(), 1, "{text}");
}

#[tokio::test]
async fn machinedeployment_header_hint_matches_enter_target() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    for configured in [false, true] {
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let mut app = App::new(crate::k8s::Cluster::fake(), tx);
        app.cluster.register_kind(
            "cluster.x-k8s.io",
            "MachineDeployment",
            "machinedeployments",
            true,
        );
        app.cluster
            .register_kind("cluster.x-k8s.io", "Machine", "machines", true);
        if configured {
            app.user_views.insert(
                "machinedeployments".to_string(),
                crate::views::View {
                    drill: Some(crate::views::Drill {
                        kind: "secrets".to_string(),
                        labels: None,
                        fields: None,
                    }),
                    ..Default::default()
                },
            );
        }
        app.switch_kind("machinedeployments.cluster.x-k8s.io");
        let obj = serde_json::from_value(serde_json::json!({
            "apiVersion": "cluster.x-k8s.io/v1beta1",
            "kind": "MachineDeployment",
            "metadata": {"name": "workers", "namespace": "default"},
            "spec": {"selector": {"matchLabels": {"app": "x"}}}
        }))
        .unwrap();
        app.handle_msg(crate::store::Msg::Applied {
            generation: app.generation,
            key: crate::store::row_key(&obj),
            obj: Box::new(obj),
        });
        app.table_state.select(Some(0));

        let target = if configured { "secrets" } else { "machines" };
        let text = header_hints(&app)
            .iter()
            .map(line_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains(&format!("enter {target}")), "{text}");
        assert_eq!(text.contains("machines"), !configured, "{text}");
        assert_eq!(text.matches("yaml").count(), 1, "{text}");

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.kind_plural, target);
    }
}

#[test]
fn log_levels_colorize() {
    // Space-delimited level, with "error" later in the message: warn wins.
    assert_eq!(
        log_level_color("pod vmagent 2026-06-30T12:00:26.985Z warn lib: the last error: x"),
        theme::peach()
    );
    // Glued-after-timestamp info (config-reloader style) stays default.
    assert_eq!(
        log_level_color("[config-reloader] 2026-06-27T04:56:24.216Zinfo k8s_watch.go:153 x"),
        theme::text()
    );
    // Tab-delimited info.
    assert_eq!(
        log_level_color("ts 2026\tinfo\tVictoriaMetrics added targets"),
        theme::text()
    );
    // Plain error level.
    assert_eq!(
        log_level_color("2026-06-30T12 error connection refused"),
        theme::red()
    );
    // klog prefix.
    assert_eq!(
        log_level_color("E0627 12:00:00.000 controller failed"),
        theme::red()
    );
    assert_eq!(
        log_level_color("W0627 12:00:00.000 retrying"),
        theme::peach()
    );
    // logfmt level=debug.
    assert_eq!(
        log_level_color("msg=hi level=debug caller=x"),
        theme::overlay1()
    );
}

#[test]
fn json_log_levels_colorize() {
    let line = |lvl: &str, msg: &str| {
        format!(
            "[main] {{\"timestamp\":\"2026-06-30T12:52:20.876Z\",\"level\":\"{lvl}\",\"message\":\"{msg}\",\"service\":\"screenshoter\"}}"
        )
    };
    assert_eq!(
        log_level_color(&line("DEBUG", "request_started")),
        theme::overlay1()
    );
    assert_eq!(
        log_level_color(&line("INFO", "request_completed")),
        theme::text()
    );
    assert_eq!(
        log_level_color(&line("WARN", "unauthorized_request")),
        theme::peach()
    );
    assert_eq!(log_level_color(&line("ERROR", "boom")), theme::red());
    // JSON level is authoritative: "error" in the message can't override WARN.
    assert_eq!(
        log_level_color(&line("WARN", "the last error occurred")),
        theme::peach()
    );
    // Whitespace after the colon is tolerated.
    assert_eq!(log_level_color(r#"{"level": "warning"}"#), theme::peach());
    // Non-structured rod lines have no level → default color.
    assert_eq!(log_level_color("[rod] Killed PID: 25258"), theme::text());
}

#[test]
fn source_prefix_detection() {
    // "[rod] " is 6 bytes including the trailing space.
    assert_eq!(source_prefix("[rod] Close ws://x").map(|(e, _)| e), Some(6));
    assert_eq!(
        source_prefix("[main] {\"level\":\"info\"}").map(|(e, _)| e),
        Some(7)
    );
    // No trailing space still detected.
    assert_eq!(source_prefix("[x]done").map(|(e, _)| e), Some(3));
    assert_eq!(source_prefix("no prefix here"), None);
    assert_eq!(source_prefix("[]empty"), None);
}

#[test]
fn source_color_is_stable_and_distinct() {
    // Same label → same color across calls.
    assert_eq!(source_color("rod"), source_color("rod"));
    // Reserved severity/highlight colors are never used for a source.
    for label in ["rod", "main", "istio-proxy", "app", "vmagent"] {
        let c = source_color(label);
        assert_ne!(c, theme::red());
        assert_ne!(c, theme::peach());
        assert_ne!(c, theme::yellow());
    }
    // The two prefixes in the screenshot land on different colors.
    assert_ne!(source_color("rod"), source_color("main"));
}

#[test]
fn render_colors_prefix_then_body() {
    let line = render_log_line("[rod] Killed PID: 25258", "");
    // First span is the colored source prefix, kept verbatim.
    assert_eq!(line.spans[0].content, "[rod] ");
    assert_eq!(line.spans[0].style.fg, Some(source_color("rod")));
}

#[test]
fn leading_timestamp_detection() {
    // Space-terminated RFC3339 → dimmed.
    assert_eq!(
        leading_timestamp("2026-06-30T12:52:20.876Z hello"),
        Some(24)
    );
    assert_eq!(leading_timestamp("2026-06-30T12:52:20Z msg"), Some(20));
    assert_eq!(
        leading_timestamp("2026-06-30T12:52:20.5+02:00 msg"),
        Some(27)
    );
    // Glued to the message (config-reloader style) → NOT a timestamp.
    assert_eq!(
        leading_timestamp("2026-06-27T04:56:24.216Zinfo k8s_watch"),
        None
    );
    // Not a timestamp at all.
    assert_eq!(leading_timestamp("Close ws://127.0.0.1"), None);
}

#[test]
fn strips_and_interprets_ansi() {
    // Caddy-style line: level token wrapped in an SGR color, escapes must
    // not survive into the rendered text.
    let raw = "2026/07/01 08:43:13 \x1b[34mINFO\x1b[0m WAF started";
    let line = render_log_line(raw, "");
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    assert_eq!(text, "2026/07/01 08:43:13 INFO WAF started");
    assert!(!text.contains('\x1b') && !text.contains("[34m"));
    // The "INFO" run picked up the ANSI blue → theme blue.
    let info = line.spans.iter().find(|s| s.content == "INFO").unwrap();
    assert_eq!(info.style.fg, Some(theme::blue()));
}

#[test]
fn ansi_runs_plain_string_is_single_run() {
    let runs = ansi_runs("plain text");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].text, "plain text");
    assert_eq!(runs[0].color, None);
}

#[test]
fn ansi_truecolor_passes_through() {
    let runs = ansi_runs("\x1b[38;2;10;20;30mX\x1b[0m");
    assert_eq!(runs[0].text, "X");
    assert_eq!(runs[0].color, Some(Color::Rgb(10, 20, 30)));
    assert_eq!(strip_ansi("\x1b[1;31mE\x1b[0mrror"), "Error");
}

#[test]
fn ecma48_parser_handles_csi_osc_strings_esc_and_truncated_sequences() {
    // Private CSI (`?`, `>`), intermediates, and colon-separated SGR.
    assert_eq!(
        strip_ansi("\x1b[?25l\x1b[?2004h\x1b[>4;2m\x1b[2 qvisible\x1b[?25h"),
        "visible"
    );
    let colon_rgb = ansi_runs("\x1b[1;38:2::255:0:128;4:3mhi\x1b[0m");
    assert_eq!(colon_rgb.len(), 1);
    assert_eq!(colon_rgb[0].text, "hi");
    assert_eq!(colon_rgb[0].color, Some(Color::Rgb(255, 0, 128)));
    assert!(colon_rgb[0].bold);

    let colon_short = ansi_runs("\x1b[38:2:10:20:30mA\x1b[38:5:196mB\x1b[39mC");
    assert_eq!(colon_short[0].color, Some(Color::Rgb(10, 20, 30)));
    assert_eq!(colon_short[1].color, Some(Color::Indexed(196)));
    assert_eq!(colon_short[2].color, None);

    // Extended background/underline codes must not corrupt foreground/bold.
    let bg = ansi_runs("\x1b[48;5;31mX\x1b[48;2;1;32;0mY\x1b[58;5;33mZ");
    assert_eq!(bg.len(), 1);
    assert_eq!(bg[0].text, "XYZ");
    assert_eq!(bg[0].color, None);
    assert!(!bg[0].bold);

    // OSC terminated by BEL, 7-bit ST, and 8-bit ST (U+009C).
    assert_eq!(
        strip_ansi("\x1b]8;;https://example.com\x07click\x1b]8;;\x07"),
        "click"
    );
    assert_eq!(
        strip_ansi("\x1b]0;window 日本語\x1b\\body\x1b]0;u\u{009c}end"),
        "bodyend"
    );

    // DCS, SOS, PM, APC control strings.
    assert_eq!(
        strip_ansi("a\x1bP+q544e\x1b\\b\x1bXsos\x1b\\c\x1b^pm\x1b\\d\x1b_Gapc\x1b\\e"),
        "abcde"
    );

    // 2-byte / nF ESC sequences.
    assert_eq!(strip_ansi("\x1b(B\x1b7hello\x1b8\x1b)0"), "hello");

    // Truncated, cancelled (CAN/SUB), and interrupted escapes never panic
    // and preserve subsequent text/escapes.
    for truncated in [
        "\x1b",
        "ok\x1b",
        "ok\x1b[",
        "ok\x1b[31",
        "ok\x1b[?25",
        "ok\x1b]0;title",
        "ok\x1bPpayload",
        "ok\x1b(",
    ] {
        let stripped = strip_ansi(truncated);
        assert!(
            !stripped.contains('\x1b'),
            "leaked ESC in {truncated:?} -> {stripped:?}"
        );
        assert_eq!(stripped, if truncated == "\x1b" { "" } else { "ok" });
    }
    assert_eq!(strip_ansi("\x1b[31\x18after"), "after");
    assert_eq!(strip_ansi("\x1b[31\x1aafter"), "after");
    assert_eq!(strip_ansi("\x1b]0;title\x1b\x1b\\visible"), "visible");
    assert_eq!(strip_ansi("\x1b日本語"), "日本語");
    let recovered = ansi_runs("\x1b]0;broken\x1b[31mred\x1b[0m");
    assert_eq!(recovered[0].text, "red");
    assert_eq!(recovered[0].color, Some(theme::red()));
}

#[test]
fn render_log_line_parses_ansi_before_source_prefix() {
    // ANSI SGR inside `[...]` must not leak ESC bytes or lose its color.
    let colored_level = render_log_line("[\x1b[34mINFO\x1b[0m] WAF started", "");
    let text: String = colored_level
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert_eq!(text, "[INFO] WAF started");
    assert!(!text.contains('\x1b'));
    let info = colored_level
        .spans
        .iter()
        .find(|s| s.content == "INFO")
        .unwrap();
    assert_eq!(info.style.fg, Some(theme::blue()));

    // OSC (`ESC ]`) inside `[...]` must not split the OSC at `]`.
    let osc = render_log_line("[pod\x1b]0;title\x07] hello", "");
    let osc_text: String = osc.spans.iter().map(|s| s.content.as_ref()).collect();
    assert_eq!(osc_text, "[pod] hello");
    assert!(!osc_text.contains('\x1b'));

    // A leading app-colored `[ERROR]` keeps its ANSI red color.
    let app_colored = render_log_line("\x1b[31m[ERROR]\x1b[0m failed", "");
    assert_eq!(app_colored.spans[0].content, "[ERROR]");
    assert_eq!(app_colored.spans[0].style.fg, Some(theme::red()));

    // Plain `[source]` followed by ANSI keeps both source color and body color.
    let prefixed = render_log_line("[rod] \x1b[31mboom\x1b[0m", "");
    assert_eq!(prefixed.spans[0].content, "[rod] ");
    assert_eq!(prefixed.spans[0].style.fg, Some(source_color("rod")));
    assert_eq!(prefixed.spans[1].content, "boom");
    assert_eq!(prefixed.spans[1].style.fg, Some(theme::red()));
}

#[test]
fn wrap_line_and_wrapped_height_keep_grapheme_clusters_intact() {
    let cases = [
        "cafe\u{301}!",
        "👩‍💻x👩‍💻",
        "🇺🇸🇷🇸!",
        "⚠️⚠️x",
        "\x1b[38:2::255:0:0m日本語\x1b[0m 👩‍💻 \x1b]8;;https://example.com\x07link\x1b]8;;\x07",
        "[\x1b[34mINFO\x1b[0m] cafe\u{301} 日本語 👩‍💻",
        "日\t",
        "\x1b[?25l\x1b[31mwarn\x1b[0m",
    ];
    for width in [1usize, 2, 3, 4, 5, 8, 20] {
        for raw in cases {
            let rendered = render_log_line(raw, "");
            let wrapped = wrap_line(rendered, width);
            assert_eq!(
                wrapped_height(raw, width),
                wrapped.len(),
                "height/wrap disagree for {raw:?} at width {width}"
            );
            // Rejoining wrapped rows preserves every grapheme cluster intact.
            let rejoined: String = wrapped.iter().map(Line::to_string).collect();
            assert_eq!(rejoined, strip_ansi(raw));
        }
    }
    // Combining mark stays attached to its base character on wrap.
    let rows: Vec<String> = wrap_line(Line::from("cafe\u{301}"), 3)
        .into_iter()
        .map(|l| l.to_string())
        .collect();
    assert_eq!(rows, ["caf", "e\u{301}"]);
    // ZWJ emoji is 2 columns, not 4, and stays on one row at width 2.
    let emoji_rows: Vec<String> = wrap_line(Line::from("👩‍💻a"), 2)
        .into_iter()
        .map(|l| l.to_string())
        .collect();
    assert_eq!(emoji_rows, ["👩‍💻", "a"]);
}

#[test]
fn wide_char_preserves_cell_and_span_background() {
    use ratatui::buffer::Buffer;

    let _theme = theme::test_guard();
    let area = Rect::new(0, 0, 6, 1);
    let mut buf = Buffer::empty(area);
    let base_bg = Color::Rgb(30, 30, 46);
    let hl_bg = Color::Rgb(249, 226, 175);
    buf.set_style(area, Style::default().bg(base_bg));

    let text = Text::from(Line::from(vec![
        Span::raw("界"),
        Span::styled("日", Style::default().bg(hl_bg)),
        Span::raw("a"),
    ]));
    RenderCell::from(text).render(area, &mut buf, Style::default(), None);

    // Both the leading and trailing cells of "界" keep the base background.
    assert_eq!(buf[(0, 0)].symbol(), "界");
    assert_eq!(buf[(0, 0)].bg, base_bg);
    assert_eq!(buf[(1, 0)].symbol(), " ");
    assert_eq!(buf[(1, 0)].bg, base_bg);
    // Both cells of highlighted "日" carry the span's highlight background.
    assert_eq!(buf[(2, 0)].symbol(), "日");
    assert_eq!(buf[(2, 0)].bg, hl_bg);
    assert_eq!(buf[(3, 0)].symbol(), " ");
    assert_eq!(buf[(3, 0)].bg, hl_bg);
    assert_eq!(buf[(4, 0)].symbol(), "a");
    assert_eq!(buf[(4, 0)].bg, base_bg);
}

#[tokio::test]
async fn help_places_range_selection_note_under_table_keys_and_filters_cleanly() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(crate::k8s::Cluster::fake(), tx);
    let key = |c| KeyEvent::new(c, KeyModifiers::NONE);

    // Drive `?` through handle_key.
    app.handle_key(key(KeyCode::Char('?'))).unwrap();
    assert_eq!(app.mode, Mode::Help);
    let (lines, _, sections) = build_help(&app, 120);
    let texts: Vec<String> = lines.iter().map(Line::to_string).collect();
    let table_idx = sections
        .iter()
        .position(|(name, _)| name == "Keys: table")
        .expect("Keys: table section");
    let table_start = usize::from(sections[table_idx].1);
    let table_end = usize::from(sections[table_idx + 1].1);
    let note_row = texts
        .iter()
        .position(|line| line.contains("Range selection keeps separate marks"))
        .expect("range selection note");
    assert!(
        note_row > table_start && note_row < table_end,
        "note at row {note_row} must sit inside Keys: table ({table_start}..{table_end})"
    );

    // Filtering for the note via `/` keeps its `Keys: table` heading.
    app.handle_key(key(KeyCode::Char('/'))).unwrap();
    for c in "separate marks".chars() {
        app.handle_key(key(KeyCode::Char(c))).unwrap();
    }
    app.handle_key(key(KeyCode::Enter)).unwrap();
    let (filtered, _, filtered_sections) = build_help(&app, 120);
    assert_eq!(filtered_sections.len(), 1);
    assert_eq!(filtered_sections[0].0, "Keys: table");
    assert!(
        filtered
            .iter()
            .map(Line::to_string)
            .any(|line| line.contains("Range selection keeps separate marks"))
    );
}

#[test]
fn render_dims_leading_timestamp() {
    let line = render_log_line("2026-06-30T12:52:20.876Z request done", "");
    assert_eq!(line.spans[0].content, "2026-06-30T12:52:20.876Z");
    assert_eq!(line.spans[0].style.fg, theme::dim().fg);
}

#[test]
fn value_styling() {
    assert_eq!(value_style("3").fg, Some(theme::peach()));
    assert_eq!(value_style("true").fg, Some(theme::mauve()));
    assert_eq!(value_style("<none>").fg, Some(theme::mauve()));
    assert_eq!(value_style("Running").fg, Some(theme::green()));
    assert_eq!(value_style("nginx:1.25").fg, Some(theme::text()));
}

#[test]
fn yaml_highlighting() {
    // Comment dimmed.
    assert_eq!(highlight_yaml("  # note")[0].style.fg, theme::dim().fg);
    // Section header in mauve.
    assert_eq!(
        highlight_yaml("Containers:")[0].style.fg,
        Some(theme::mauve())
    );
    // key: value — key in sky, value tinted by status.
    let spans = highlight_yaml("Status:    Running");
    assert_eq!(spans[0].content, "Status");
    assert_eq!(spans[0].style.fg, Some(theme::sky()));
    assert_eq!(spans.last().unwrap().content, "Running");
    assert_eq!(spans.last().unwrap().style.fg, Some(theme::green()));
}

/// Fullscreen logs (`F`) own the entire frame: no header above, no status
/// line below, and no border glyphs anywhere — so a terminal text
/// selection copies clean log lines.
#[tokio::test]
async fn fullscreen_logs_take_the_whole_frame_without_borders() {
    use crate::k8s::Cluster;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(Cluster::fake(), tx);
    app.mode = Mode::Logs;
    app.logs.view.title = "web — logs".into();
    app.logs.view.lines = (0..3).map(|i| format!("log line {i}")).collect();

    let render = |app: &mut App| {
        let mut term = Terminal::new(TestBackend::new(60, 12)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        let buffer = term.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<String>>()
    };

    // Bordered by default: the pane sits under the 7-line header.
    let normal = render(&mut app);
    assert!(
        normal.iter().any(|r| r.contains('╭')),
        "normal logs view should draw its border"
    );
    assert!(!normal[0].contains("web — logs"), "header owns the top row");

    app.logs.fullscreen = true;
    let full = render(&mut app);
    assert!(
        full[0].contains("web — logs"),
        "fullscreen title owns the top row: {:?}",
        full[0]
    );
    assert!(
        full.iter().any(|r| r.starts_with("log line")),
        "lines start at column 0 (no left border)"
    );
    for r in &full {
        assert!(
            !r.contains('╭') && !r.contains('│') && !r.contains('╰'),
            "no border glyphs in fullscreen: {r:?}"
        );
    }
}

#[tokio::test]
async fn narrowing_a_scrolled_table_pulls_earlier_rows_into_view() {
    use crate::k8s::Cluster;
    use crate::store::{Msg, row_key};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};

    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(Cluster::fake(), tx);
    app.switch_kind("pods");

    let generation = app.generation;
    let pod = |name: &str| {
        let obj: kube::core::DynamicObject = serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": name, "namespace": "default" },
            "status": { "phase": "Running" }
        }))
        .unwrap();
        Msg::Applied {
            generation,
            key: row_key(&obj),
            obj: Box::new(obj),
        }
    };

    // 10 pods matching `a` plus 4 pods matching `ap`, all sorted in order.
    for i in 0..10 {
        app.handle_msg(pod(&format!("alpha-{i:02}")));
    }
    for i in 1..=4 {
        app.handle_msg(pod(&format!("api-{i}")));
    }
    app.handle_msg(Msg::Synced { generation });

    // 18 rows = 7 header + 9 table (6 data rows) + 1 prompt + 1 status.
    let mut term = Terminal::new(TestBackend::new(80, 18)).unwrap();
    let render = |term: &mut Terminal<TestBackend>, app: &mut App| {
        term.draw(|f| draw(f, app)).unwrap();
        let buffer = term.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<String>>()
            .join("\n")
    };
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

    // Scroll to the last pod (`api-4`) so the table has a non-zero offset.
    render(&mut term, &mut app);
    for _ in 0..13 {
        app.handle_key(key(KeyCode::Down)).unwrap();
        render(&mut term, &mut app);
    }
    assert_eq!(app.table_state.selected(), Some(13));
    assert!(app.table_state.offset() > 0);

    // `/a` keeps all 14 pods; all 4 `api-*` pods remain in the viewport.
    app.handle_key(key(KeyCode::Char('/'))).unwrap();
    app.handle_key(key(KeyCode::Char('a'))).unwrap();
    let screen = render(&mut term, &mut app);
    for i in 1..=4 {
        assert!(screen.contains(&format!("api-{i}")), "{screen}");
    }

    // `/ap` narrows to the 4 `api-*` pods while keeping `api-4` selected:
    // the offset must pull back to 0 so earlier matches stay visible.
    app.handle_key(key(KeyCode::Char('p'))).unwrap();
    let screen = render(&mut term, &mut app);
    assert_eq!(app.table_state.selected(), Some(3));
    assert_eq!(app.table_state.offset(), 0);
    for i in 1..=4 {
        assert!(screen.contains(&format!("api-{i}")), "{screen}");
    }

    // Deleting rows from a scrolled table with more rows than the viewport
    // still keeps the viewport filled instead of leaving blank lines below.
    app.handle_key(key(KeyCode::Esc)).unwrap();
    render(&mut term, &mut app);
    for _ in 0..13 {
        app.handle_key(key(KeyCode::Down)).unwrap();
        render(&mut term, &mut app);
    }
    assert_eq!(app.table_state.offset(), 8);
    for i in 0..6 {
        app.handle_msg(Msg::Deleted {
            generation,
            key: format!("default/alpha-{i:02}"),
        });
    }
    let screen = render(&mut term, &mut app);
    assert_eq!(app.table_state.offset(), 2);
    for name in ["alpha-08", "alpha-09", "api-1", "api-2", "api-3", "api-4"] {
        assert!(screen.contains(name), "missing {name}:\n{screen}");
    }
}

#[tokio::test]
async fn argocd_view_renders_marks_and_action_menu_titles() {
    use crate::argocd::{ArgocdSubject, ManagedResource, ResourceRef};
    use crate::explain::{Finding, Level};
    use crate::k8s::Cluster;
    use ratatui::{Terminal, backend::TestBackend};

    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut app = App::new(Cluster::fake(), tx);
    app.switch_kind("deployments");
    app.mode = Mode::Argocd;
    app.argocd_title = "root — Argo CD".into();
    app.argocd_subject = Some(ArgocdSubject {
        is_app: true,
        name: "root".into(),
        namespace: "argocd".into(),
    });
    app.argocd_resources = vec![ManagedResource {
        group: String::new(),
        kind: "ConfigMap".into(),
        plural: "configmaps".into(),
        namespace: "default".into(),
        name: "cfg".into(),
        sync: "OutOfSync".into(),
        health: String::new(),
        requires_pruning: false,
        syncing_in_parent: false,
        child_state: None,
    }];
    app.argocd_items = vec![
        Finding {
            indent: 0,
            level: Level::Warn,
            text: "Application/root: OutOfSync / Healthy".into(),
            target: None,
        },
        Finding {
            indent: 0,
            level: Level::Heading,
            text: "Managed resources (1)".into(),
            target: None,
        },
        Finding {
            indent: 1,
            level: Level::Warn,
            text: "ConfigMap/cfg: OutOfSync".into(),
            target: None,
        },
    ];
    app.argocd_state.select(Some(2));
    app.argocd_marked.insert(ResourceRef {
        group: String::new(),
        kind: "ConfigMap".into(),
        namespace: "default".into(),
        name: "cfg".into(),
    });

    let render = |app: &mut App| {
        let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        let buffer = term.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<String>>()
            .join("\n")
    };

    let screen = render(&mut app);
    assert!(screen.contains("✓1"), "{screen}");
    assert!(screen.contains("✓ ConfigMap/cfg: OutOfSync"), "{screen}");

    // Selective sync menu names the parent Application and the selected resource.
    app.mode = Mode::FluxMenu;
    app.action_menu_return = Mode::Argocd;
    app.action_menu_kind = app.cluster.resolve_in_group("Application", "argoproj.io");
    app.action_menu_targets = vec![("root".into(), "argocd".into())];
    app.action_menu_selective = vec![ResourceRef {
        group: String::new(),
        kind: "ConfigMap".into(),
        namespace: "default".into(),
        name: "cfg".into(),
    }];
    app.flux_menu_state.select(Some(0));
    let selective_screen = render(&mut app);
    assert!(
        selective_screen.contains("Sync in root: ConfigMap/default/cfg"),
        "{selective_screen}"
    );

    // Bulk child `t` menu uses the target kind's plural ("applications"),
    // not the underlying table's plural ("deployments").
    app.action_menu_selective.clear();
    app.action_menu_targets = vec![
        ("child-a".into(), "argocd".into()),
        ("child-b".into(), "argocd".into()),
    ];
    let bulk_screen = render(&mut app);
    assert!(
        bulk_screen.contains("ArgoCD: 2 marked applications"),
        "{bulk_screen}"
    );
}

fn render_buffer(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
    use ratatui::{Terminal, backend::TestBackend};
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|f| draw(f, app)).unwrap();
    terminal.backend().buffer().clone()
}

fn buffer_text(buf: &ratatui::buffer::Buffer) -> String {
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn preview_split_pane_renders_right_bottom_and_autohides_below_min_width() {
    use crate::config::PreviewLayout;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_json::json;

    let _theme = theme::test_guard();
    let (tx, _rx) = tokio::sync::mpsc::channel(32);
    let mut app = App::new(crate::k8s::Cluster::fake(), tx);
    app.switch_kind("pods");
    let pod: kube::core::DynamicObject = serde_json::from_value(json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": "web-0", "namespace": "default", "uid": "u1", "resourceVersion": "1"},
        "spec": {"containers": [{"name": "nginx", "image": "nginx:1.27"}]},
        "status": {"phase": "Running"}
    }))
    .unwrap();
    app.handle_msg(crate::store::Msg::Applied {
        generation: app.generation,
        key: "default/web-0".into(),
        obj: Box::new(pod),
    });

    // Enable preview via handle_key (`alt-p`).
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT))
        .unwrap();
    assert!(app.preview.enabled);

    // Wide terminal (140 >= 120): right split pane renders with header & YAML content.
    let wide = buffer_text(&render_buffer(&mut app, 140, 28));
    assert!(wide.contains("web-0"), "{wide}");
    assert!(wide.contains("[YAML]"), "{wide}");
    assert!(wide.contains("nginx:1.27"), "{wide}");
    assert!(app.preview.hit.borrow().is_some());

    // Narrow terminal (100 < 120): auto-hides split pane without losing `enabled`.
    let narrow = buffer_text(&render_buffer(&mut app, 100, 28));
    assert!(app.preview.enabled, "narrow hide must keep toggle enabled");
    assert!(!narrow.contains("[YAML]"), "{narrow}");
    assert!(app.preview.hit.borrow().is_none());

    // Widening back restores the split pane automatically.
    let restored = buffer_text(&render_buffer(&mut app, 140, 28));
    assert!(restored.contains("[YAML]"), "{restored}");
    assert!(restored.contains("nginx:1.27"), "{restored}");

    // Switch to bottom layout and verify vertical split geometry.
    app.preview.layout = PreviewLayout::Bottom;
    let bottom = buffer_text(&render_buffer(&mut app, 140, 28));
    assert!(bottom.contains("[YAML]"), "{bottom}");
    let hit = app.preview.hit.borrow().expect("bottom preview rect");
    assert_eq!(hit.x, 0);
    assert_eq!(hit.width, 140);
    assert!(hit.y > 7, "bottom preview should sit below table: {hit:?}");
}

#[tokio::test]
async fn preview_renders_explain_severity_events_and_scroll_indicator() {
    use crate::config::PreviewMode;
    use crate::explain::{Finding, Level};
    use crate::store::{EventLine, Msg, PreviewContent};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_json::json;

    let _theme = theme::test_guard();
    let (tx, _rx) = tokio::sync::mpsc::channel(32);
    let mut app = App::new(crate::k8s::Cluster::fake(), tx);
    app.switch_kind("pods");
    let pod: kube::core::DynamicObject = serde_json::from_value(json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": "api-0", "namespace": "default", "uid": "u1", "resourceVersion": "1"},
        "status": {"phase": "Running"}
    }))
    .unwrap();
    app.handle_msg(Msg::Applied {
        generation: app.generation,
        key: "default/api-0".into(),
        obj: Box::new(pod),
    });

    // Drive preview Explain mode through the real key path (`alt-p` then cycle to Explain),
    // then deliver the matching PreviewReady payload.
    app.preview.debounce = std::time::Duration::from_secs(10);
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT))
        .unwrap();
    for _ in 0..3 {
        app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT))
            .unwrap();
    }
    assert_eq!(app.preview.mode, PreviewMode::Explain);
    let (epoch, generation, request) = (app.context_epoch, app.generation, app.preview.request);
    app.handle_msg(Msg::PreviewReady {
        epoch,
        generation,
        request,
        mode: PreviewMode::Explain,
        content: PreviewContent::Explain(vec![
            Finding {
                indent: 0,
                level: Level::Heading,
                text: "Summary".into(),
                target: None,
            },
            Finding {
                indent: 1,
                level: Level::Critical,
                text: "OOMKilled container".into(),
                target: None,
            },
        ]),
    });

    let buf = render_buffer(&mut app, 140, 24);
    let text = buffer_text(&buf);
    assert!(text.contains("[Explain]"), "{text}");
    assert!(text.contains("OOMKilled container"), "{text}");

    // Verify Critical finding renders in red, matching by cell column rather
    // than UTF-8 byte offset so multi-byte box-drawing borders cannot shift x.
    let needle: Vec<String> = "OOMKilled".chars().map(|c| c.to_string()).collect();
    let mut found_red = false;
    for y in 0..buf.area.height {
        let cells: Vec<&str> = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
        if let Some(col) = cells
            .windows(needle.len())
            .position(|win| win.iter().zip(&needle).all(|(cell, ch)| *cell == ch))
        {
            assert_eq!(buf[(col as u16, y)].fg, theme::red());
            found_red = true;
        }
    }
    assert!(
        found_red,
        "expected Critical finding line in buffer:\n{text}"
    );

    // Cycle to Events (Explain -> YAML -> Describe -> Events) and deliver Events payload.
    for _ in 0..3 {
        app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT))
            .unwrap();
    }
    assert_eq!(app.preview.mode, PreviewMode::Events);
    let mut events = vec![EventLine::status("LAST SEEN TYPE REASON COUNT MESSAGE")];
    events.push(EventLine {
        text: "1m Warning BackOff 4 restarting failed container".into(),
        normal: false,
    });
    for i in 0..30 {
        events.push(EventLine {
            text: format!("{i}m Normal Pulled 1 pulled image"),
            normal: true,
        });
    }
    app.handle_msg(Msg::PreviewReady {
        epoch: app.context_epoch,
        generation: app.generation,
        request: app.preview.request,
        mode: PreviewMode::Events,
        content: PreviewContent::Events(events),
    });

    let ev_buf = render_buffer(&mut app, 140, 24);
    let ev_text = buffer_text(&ev_buf);
    assert!(ev_text.contains("[Events]"), "{ev_text}");
    assert!(ev_text.contains(" 1/"), "{ev_text}");

    // Scroll preview down and confirm the header scroll indicator advances.
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT))
        .unwrap();
    let scrolled_text = buffer_text(&render_buffer(&mut app, 140, 24));
    assert!(scrolled_text.contains(" 4/"), "{scrolled_text}");
}

#[tokio::test]
async fn preview_works_with_compact_mode_overlays_and_mouse_wheel() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
    use serde_json::json;

    let _theme = theme::test_guard();
    let (tx, _rx) = tokio::sync::mpsc::channel(32);
    let mut app = App::new(crate::k8s::Cluster::fake(), tx);
    app.switch_kind("pods");
    for i in 0..3 {
        let pod: kube::core::DynamicObject = serde_json::from_value(json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": format!("svc-{i}"),
                "namespace": "default",
                "uid": format!("u-{i}"),
                "resourceVersion": "1",
                "labels": {
                    "a": "1", "b": "2", "c": "3", "d": "4", "e": "5",
                    "f": "6", "g": "7", "h": "8", "i": "9", "j": "10",
                    "k": "11", "l": "12", "m": "13", "n": "14", "o": "15"
                }
            },
            "status": {"phase": "Running"}
        }))
        .unwrap();
        app.handle_msg(crate::store::Msg::Applied {
            generation: app.generation,
            key: format!("default/svc-{i}"),
            obj: Box::new(pod),
        });
    }

    // Enable preview (`alt-p`) and compact mode (`Ctrl+E`).
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT))
        .unwrap();
    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL))
        .unwrap();
    assert!(app.compact);
    assert!(app.preview.enabled);

    let compact_text = buffer_text(&render_buffer(&mut app, 140, 20));
    assert!(compact_text.contains("[YAML]"), "{compact_text}");
    let hit = app.preview.hit.borrow().expect("preview hit rect");

    // Mouse wheel over preview pane scrolls preview, leaving table selection at row 0.
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: hit.x + 2,
        row: hit.y + 2,
        modifiers: KeyModifiers::NONE,
    })
    .unwrap();
    assert_eq!(app.table_state.selected(), Some(0));
    assert!(app.preview.doc.scroll > 0);

    // Mouse wheel over table pane moves table selection and updates preview to the new row.
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 2,
        row: hit.y + 2,
        modifiers: KeyModifiers::NONE,
    })
    .unwrap();
    assert!(app.table_state.selected().unwrap() > 0);
    assert_eq!(app.preview.doc.scroll, 0);

    // Command palette (`:`) and help (`?`) overlays render cleanly over table + preview.
    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE))
        .unwrap();
    let palette_screen = buffer_text(&render_buffer(&mut app, 140, 20));
    assert!(palette_screen.contains("[YAML]"), "{palette_screen}");
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .unwrap();

    app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE))
        .unwrap();
    let help_screen = buffer_text(&render_buffer(&mut app, 140, 20));
    assert!(help_screen.contains("Keys:"), "{help_screen}");
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .unwrap();
    assert!(app.preview.enabled);
}
