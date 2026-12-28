use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnHit {
    pub start_x: u16,
    pub end_x: u16,
    pub header_idx: usize,
}

#[derive(Clone, Default)]
pub(crate) struct TableHit {
    pub header_y: u16,
    pub rows_y: u16,
    pub rows_h: u16,
    pub x_min: u16,
    pub x_max: u16,
    pub cols: Vec<ColumnHit>,
}

impl App {
    pub fn record_table_hit(
        &self,
        header_y: u16,
        rows_y: u16,
        rows_h: u16,
        x_min: u16,
        x_max: u16,
        cols: Vec<ColumnHit>,
    ) {
        *self.table_hit.borrow_mut() = Some(TableHit {
            header_y,
            rows_y,
            rows_h,
            x_min,
            x_max,
            cols,
        });
    }

    // Whether the run loop should keep terminal mouse capture on right now.
    // Document-style views (YAML/describe, diff, events, logs, help) release
    // capture so click-drag uses the terminal's native text selection —
    // nothing in them uses clicks, and scrolling still works because with
    // reporting off terminals translate the wheel into arrow keys in the
    // alternate screen ("alternate scroll"), which these views all handle.
    // The filter-typing overlays keep the same document on screen, so they
    // release too. A wheel burst can split one of those escape sequences
    // mid-read; `crate::altscroll` reassembles them before they reach us.
    pub fn wants_mouse_capture(&self) -> bool {
        self.mouse_enabled
            && !self.plugin_activity_visible()
            && !matches!(
                self.mode,
                Mode::Detail
                    | Mode::Diff
                    | Mode::Events
                    | Mode::Logs
                    | Mode::Help
                    | Mode::DocFilter
                    | Mode::LogFilter
            )
    }

    pub fn handle_mouse(&mut self, m: MouseEvent) -> Result<()> {
        if self.command_failure_visible() {
            let code = match m.kind {
                MouseEventKind::ScrollUp => KeyCode::Up,
                MouseEventKind::ScrollDown => KeyCode::Down,
                _ => return Ok(()),
            };
            self.key_command_failure(KeyEvent::new(code, KeyModifiers::NONE));
            return Ok(());
        }
        if self.plugin_activity_visible() {
            let code = match m.kind {
                MouseEventKind::ScrollUp => KeyCode::Up,
                MouseEventKind::ScrollDown => KeyCode::Down,
                _ => return Ok(()),
            };
            for _ in 0..self.mouse_scroll_lines {
                self.handle_key(KeyEvent::new(code, KeyModifiers::NONE))?;
            }
            return Ok(());
        }
        match m.kind {
            MouseEventKind::ScrollUp
                if self.mode == Mode::Table && self.preview_contains(m.column, m.row) =>
            {
                let step = i32::from(self.mouse_scroll_lines);
                self.scroll_preview(-step);
                self.scrollbar_activity = Some(std::time::Instant::now());
                Ok(())
            }
            MouseEventKind::ScrollDown
                if self.mode == Mode::Table && self.preview_contains(m.column, m.row) =>
            {
                let step = i32::from(self.mouse_scroll_lines);
                self.scroll_preview(step);
                self.scrollbar_activity = Some(std::time::Instant::now());
                Ok(())
            }
            MouseEventKind::ScrollUp => self.wheel(KeyCode::Up),
            MouseEventKind::ScrollDown => self.wheel(KeyCode::Down),
            MouseEventKind::Down(MouseButton::Left) if self.mode == Mode::Table => {
                self.range_selection = None;
                self.table_click(m.column, m.row);
                self.drop_moved_filter_reselect();
                self.sync_preview();
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn wheel(&mut self, code: KeyCode) -> Result<()> {
        let mode = self.mode;
        let action = self
            .keymap
            .wheel_action(self.key_scope(), code == KeyCode::Down);
        for _ in 0..self.mouse_scroll_lines {
            if self.mode != mode {
                break;
            }
            self.handle_input(KeyInput::new(
                action,
                KeyEvent::new(KeyCode::Null, KeyModifiers::NONE),
            ))?;
        }
        Ok(())
    }

    fn table_click(&mut self, x: u16, y: u16) {
        let Some(hit) = self.table_hit.borrow().clone() else {
            return;
        };
        if x < hit.x_min || x >= hit.x_max {
            return;
        }
        if y == hit.header_y {
            let Some(col) = hit.cols.iter().find(|c| x >= c.start_x && x < c.end_x) else {
                return;
            };
            let idx = col.header_idx;
            if self.sort_column == Some(idx) {
                self.sort_desc = !self.sort_desc;
            } else {
                self.sort_column = Some(idx);
                self.sort_desc = false;
            }
            self.invalidate_rows();
            self.remember_sort();
            let label = self.display_headers().get(idx).cloned().unwrap_or_default();
            self.flash = format!(
                "sort by {label} {}",
                if self.sort_desc {
                    "↓ desc"
                } else {
                    "↑ asc"
                }
            );
            self.flash_err = false;
            return;
        }
        if y >= hit.rows_y && y < hit.rows_y + hit.rows_h {
            let idx = self.table_state.offset() + (y - hit.rows_y) as usize;
            if idx < self.row_count() {
                self.table_state.select(Some(idx));
            }
        }
    }
}
