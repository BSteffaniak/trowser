//! The console panel: what the pages of the active tab logged, over the lower part of the page.
//!
//! It asks the daemon only while it is open.

use std::collections::VecDeque;
use std::time::Duration;

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::event::{MouseEvent, MouseEventKind};
use bmux_tui::geometry::Rect;
use bmux_tui::text_width::wrap_text_with_continuation_character;
use bmux_tui_components::toast_stack::ToastSeverity;
use bmux_tui_runtime::Update;
use trowser_browser::{ConsoleCursor, ConsoleEntry, ConsoleKind, ConsoleLevel, ConsolePart};
use trowser_session_models::TabId;

use super::{BrowserAction, BrowserMessage, BrowserProgram};
use crate::keymap::KeyAction;

/// Entries the panel holds, as many as the daemon keeps.
const MAX_ENTRIES: usize = 500;
/// How long after an answer the panel asks again.
const ASK_AGAIN: Duration = Duration::from_millis(500);
/// Most text `y` copies, in bytes. (Terminals bound what they take.)
const MAX_COPIED: usize = 64 * 1024;
/// Rows of the panel, with its title.
const MIN_ROWS: u16 = 6;
/// What a wrapped line goes on with. (Only an entry starts at the left edge.)
const WRAPPED: &str = "    ";
/// Rows a notch of the wheel scrolls.
const WHEEL_ROWS: isize = 3;

/// The open console panel.
#[derive(Debug, Clone, Default)]
pub struct ConsolePanel {
    /// The tab it shows; `None` until it asked for the first time.
    tab: Option<TabId>,
    entries: VecDeque<ConsoleEntry>,
    cursor: Option<ConsoleCursor>,
    /// Whether only errors are shown.
    pub errors_only: bool,
    /// Rows below the ones shown. At 0 the panel follows what is logged.
    below: usize,
    /// Why there is nothing to show.
    pub failure: Option<String>,
}

/// One row of the panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleRow {
    /// How severe its entry is.
    pub level: ConsoleLevel,
    /// What its entry stands for.
    pub kind: ConsoleKind,
    /// The text, within the width asked for.
    pub text: String,
}

impl ConsolePanel {
    /// The rows to show in `height` rows of `width` cells, oldest first.
    #[must_use]
    pub fn rows(&self, width: usize, height: usize) -> Vec<ConsoleRow> {
        let mut rows = self.last_rows(width, height.saturating_add(self.below));
        // (There may be fewer rows than when it was scrolled: older entries went, or the
        // terminal is wider. The view stays full.)
        rows.truncate(rows.len().saturating_sub(self.below).max(height));
        let above = rows.len().saturating_sub(height);
        rows.drain(..above);
        rows
    }

    /// Brings `below` within the rows there are now.
    fn bound(&mut self, width: usize, height: usize) {
        if self.below > 0 {
            let all = self.last_rows(width, height.saturating_add(self.below));
            self.below = self.below.min(all.len().saturating_sub(height));
        }
    }

    /// The last `count` rows, or all if there are fewer. (Entries before them are not laid out.)
    fn last_rows(&self, width: usize, count: usize) -> Vec<ConsoleRow> {
        let mut rows = VecDeque::new();
        for entry in self.shown().rev() {
            if rows.len() >= count {
                break;
            }
            for text in entry_rows(entry, width).into_iter().rev() {
                rows.push_front(ConsoleRow {
                    level: entry.level,
                    kind: entry.kind,
                    text,
                });
            }
        }
        let extra = rows.len().saturating_sub(count);
        rows.drain(..extra);
        rows.into()
    }

    fn shown(&self) -> impl DoubleEndedIterator<Item = &ConsoleEntry> {
        self.entries.iter().filter(|entry| self.shows(entry))
    }

    fn shows(&self, entry: &ConsoleEntry) -> bool {
        !self.errors_only
            || (entry.kind == ConsoleKind::Message && entry.level == ConsoleLevel::Error)
    }

    /// Takes what the daemon answered. Returns whether anything changed.
    fn take(&mut self, part: ConsolePart, width: usize) -> bool {
        let changed = !part.entries.is_empty() || self.failure.is_some();
        self.failure = None;
        // Whoever reads further up keeps the place, whatever comes and goes below it.
        let mut is_scrolled = self.below > 0;
        let mut replaced = 0;
        if let Some(first) = part.entries.first() {
            match self.entries.back() {
                // Logged again since: the new one takes its place.
                Some(last) if last.seq == first.seq => {
                    if self.shows(last) {
                        replaced = entry_rows(last, width).len();
                    }
                    self.entries.pop_back();
                }
                // The daemon was restarted and counts anew.
                Some(last) if last.seq > first.seq => {
                    self.entries.clear();
                    self.below = 0;
                    is_scrolled = false;
                }
                _ => {}
            }
        }
        for entry in part.entries {
            if is_scrolled && self.shows(&entry) {
                self.below += entry_rows(&entry, width).len();
            }
            self.entries.push_back(entry);
        }
        self.below = self.below.saturating_sub(replaced);
        let extra = self.entries.len().saturating_sub(MAX_ENTRIES);
        self.entries.drain(..extra);
        self.cursor = part.next;
        changed
    }

    /// Shows `rows` further up (negative: down).
    fn scroll(&mut self, rows: isize, width: usize, height: usize) {
        self.bound(width, height);
        let below = self.below.saturating_add_signed(rows);
        let all = self.last_rows(width, below.saturating_add(height)).len();
        self.below = below.min(all.saturating_sub(height));
    }

    /// The newest entries shown, as text, oldest first.
    fn copied(&self) -> String {
        let mut entries = Vec::new();
        let mut bytes = 0;
        for entry in self.shown().rev() {
            let text = entry.lines().join("\n") + "\n";
            bytes += text.len();
            if bytes > MAX_COPIED {
                break;
            }
            entries.push(text);
        }
        entries.reverse();
        entries.concat()
    }
}

/// The lines of an entry, cut into rows of `width` cells.
fn entry_rows(entry: &ConsoleEntry, width: usize) -> Vec<String> {
    let width = width.max(WRAPPED.len() + 2);
    let mut rows = Vec::new();
    for line in entry.lines() {
        let line = line.replace('\t', "  ");
        let wrapped = wrap_text_with_continuation_character(&line, width, width - WRAPPED.len());
        for (index, row) in wrapped.into_iter().enumerate() {
            rows.push(if index == 0 {
                row
            } else {
                format!("{WRAPPED}{row}")
            });
        }
    }
    rows
}

impl BrowserProgram {
    /// Where the console panel is, while it is open: the lower third of the page.
    #[must_use]
    pub fn console_area(&self) -> Option<Rect> {
        self.console.as_ref()?;
        let body = self.layout().body;
        let height = (body.height / 3).max(MIN_ROWS).min(body.height);
        Some(Rect::new(
            body.x,
            body.bottom() - height,
            body.width,
            height,
        ))
    }

    /// Cells for the rows of the console: width and height.
    fn console_size(&self) -> (usize, usize) {
        let area = self.console_area().unwrap_or_default();
        let inner = console_rows_area(area);
        (usize::from(inner.width), usize::from(inner.height))
    }

    /// Opens or closes the console.
    pub(super) fn toggle_console(&mut self) -> Update<BrowserMessage> {
        self.console = match self.console {
            Some(_) => None,
            None => Some(ConsolePanel::default()),
        };
        Update::redraw()
    }

    /// Asks for the console of the active tab if the panel shows another one, or none yet.
    pub(super) fn follow_console_tab(
        &mut self,
        update: Update<BrowserMessage>,
    ) -> Update<BrowserMessage> {
        let Some(panel) = &mut self.console else {
            return update;
        };
        let active = self.tabs.iter().find(|tab| tab.active).map(|tab| &tab.id);
        if panel.tab.as_ref() == active {
            return update;
        }
        *panel = ConsolePanel {
            tab: active.cloned(),
            errors_only: panel.errors_only,
            ..ConsolePanel::default()
        };
        self.ask_console(update, false, Duration::ZERO)
    }

    fn ask_console(
        &self,
        update: Update<BrowserMessage>,
        clear: bool,
        delay: Duration,
    ) -> Update<BrowserMessage> {
        let panel = self.console.as_ref();
        let (Some(effect), Some((tab, after))) = (
            self.effect.as_ref(),
            panel.and_then(|panel| Some((panel.tab.clone()?, panel.cursor))),
        ) else {
            return update;
        };
        let action = BrowserAction::Console {
            tab,
            after,
            clear,
            delay,
        };
        update.with_command(effect(action, self.request_generation, self.client_view()))
    }

    pub(super) fn console_read(
        &mut self,
        tab: &TabId,
        result: Result<ConsolePart, String>,
    ) -> Update<BrowserMessage> {
        let (width, height) = self.console_size();
        let Some(panel) = self.console.as_mut() else {
            return Update::none();
        };
        if panel.tab.as_ref() != Some(tab) {
            return Update::none();
        }
        let more = result.as_ref().is_ok_and(|part| part.more);
        let changed = match result {
            Ok(part) => {
                // (The terminal may have been resized since.)
                panel.bound(width, height);
                panel.take(part, width)
            }
            Err(message) => {
                let changed = panel.failure.as_ref() != Some(&message);
                panel.failure = Some(message);
                changed
            }
        };
        let update = if changed {
            Update::redraw()
        } else {
            Update::none()
        };
        let delay = if more { Duration::ZERO } else { ASK_AGAIN };
        self.ask_console(update, false, delay)
    }

    /// Keys of the open console. `None` leaves the key to the browser.
    pub(super) fn handle_console_key(
        &mut self,
        stroke: KeyStroke,
    ) -> Option<Update<BrowserMessage>> {
        let (width, height) = self.console_size();
        let action = self.keymap.resolve(stroke);
        let panel = self.console.as_mut()?;
        let page = isize::try_from(height.saturating_sub(1).max(1)).unwrap_or(isize::MAX);
        let is_plain = stroke == KeyStroke::simple(stroke.key);
        let rows = match (stroke.key, action) {
            (KeyCode::Escape, _) => {
                self.console = None;
                return Some(Update::redraw());
            }
            (KeyCode::Char('e'), _) if is_plain => {
                panel.errors_only = !panel.errors_only;
                panel.below = 0;
                return Some(Update::redraw());
            }
            (KeyCode::Char('c'), _) if is_plain => {
                panel.entries.clear();
                panel.below = 0;
                return Some(self.ask_console(Update::redraw(), true, Duration::ZERO));
            }
            (KeyCode::Char('y'), _) if is_plain => return Some(self.copy_console()),
            (_, Some(KeyAction::ScrollDown)) => -1,
            (_, Some(KeyAction::ScrollUp)) => 1,
            (_, Some(KeyAction::PageDown)) => -page,
            (_, Some(KeyAction::PageUp)) => page,
            (_, Some(KeyAction::Bottom)) => isize::MIN,
            (_, Some(KeyAction::Top)) => isize::MAX,
            _ => return None,
        };
        panel.scroll(rows, width, height);
        Some(Update::redraw())
    }

    fn copy_console(&mut self) -> Update<BrowserMessage> {
        let text = self.console.as_ref().map(ConsolePanel::copied);
        let Some(text) = text.filter(|text| !text.is_empty()) else {
            return Update::none();
        };
        self.notify("Console copied".to_string(), ToastSeverity::Info);
        let update = Update::redraw();
        match &self.effect {
            Some(effect) => update.with_command(effect(
                BrowserAction::Copy(text),
                self.request_generation,
                self.client_view(),
            )),
            None => update,
        }
    }

    /// The pointer over the open console: the wheel scrolls it, and nothing reaches the page
    /// below.
    pub(super) fn handle_console_mouse(
        &mut self,
        mouse: MouseEvent,
    ) -> Option<Update<BrowserMessage>> {
        let area = self.console_area()?;
        if !area.contains(mouse.position) {
            return None;
        }
        let (width, height) = self.console_size();
        let panel = self.console.as_mut()?;
        let rows = match mouse.kind {
            MouseEventKind::ScrollUp => WHEEL_ROWS,
            MouseEventKind::ScrollDown => -WHEEL_ROWS,
            _ => return Some(Update::none()),
        };
        panel.scroll(rows, width, height);
        Some(Update::redraw())
    }
}

/// The part of the console's `area` that shows rows: below its title, with a cell at both sides.
#[must_use]
pub const fn console_rows_area(area: Rect) -> Rect {
    Rect::new(
        area.x.saturating_add(1),
        area.y.saturating_add(1),
        area.width.saturating_sub(2),
        area.height.saturating_sub(1),
    )
}

#[cfg(test)]
mod tests {
    use trowser_browser::{ConsoleLevel, ConsoleLog};

    use super::ConsolePanel;

    fn texts(panel: &ConsolePanel, width: usize, height: usize) -> Vec<String> {
        let rows = panel.rows(width, height).into_iter();
        rows.map(|row| row.text).collect()
    }

    #[test]
    fn wrapped_and_broken_lines_do_not_start_at_the_edge() {
        let mut log = ConsoleLog::new();
        log.log(
            ConsoleLevel::Info,
            "abcdefghijklmnop\nE no\n日本日本日本",
            None,
        );
        let mut panel = ConsolePanel::default();
        assert!(panel.take(log.read(None, 10, 1000), 12));
        assert_eq!(
            texts(&panel, 12, 10),
            [
                "I abcdefghij",
                "    klmnop",
                "  | E no",
                "  | 日本日本",
                "    日本"
            ]
        );
        // The narrowest panels end as well.
        for width in 0..8 {
            assert_eq!(texts(&panel, width, 100)[0].chars().next(), Some('I'));
        }
    }

    #[test]
    fn it_follows_the_log_unless_scrolled_up() {
        let mut log = ConsoleLog::new();
        let mut panel = ConsolePanel::default();
        for n in 0..10 {
            log.log(ConsoleLevel::Info, &n.to_string(), None);
        }
        panel.take(log.read(None, 100, 1000), 20);
        assert_eq!(texts(&panel, 20, 3), ["I 7", "I 8", "I 9"]);
        log.log(ConsoleLevel::Error, "9", None);
        log.log(ConsoleLevel::Error, "9", None);
        panel.take(log.read(panel.cursor, 100, 1000), 20);
        assert_eq!(texts(&panel, 20, 2), ["I 9", "E (2x) 9"]);
        // Logged once more: it stays one entry.
        log.log(ConsoleLevel::Error, "9", None);
        panel.take(log.read(panel.cursor, 100, 1000), 20);
        assert_eq!(texts(&panel, 20, 2), ["I 9", "E (3x) 9"]);

        panel.scroll(4, 20, 3);
        assert_eq!(texts(&panel, 20, 3), ["I 4", "I 5", "I 6"]);
        log.log(ConsoleLevel::Info, "new", None);
        panel.take(log.read(panel.cursor, 100, 1000), 20);
        assert_eq!(texts(&panel, 20, 3), ["I 4", "I 5", "I 6"]);
        panel.scroll(isize::MAX, 20, 3);
        assert_eq!(texts(&panel, 20, 3), ["I 0", "I 1", "I 2"]);
        panel.scroll(isize::MIN, 20, 3);
        assert_eq!(texts(&panel, 20, 1), ["I new"]);
        panel.errors_only = true;
        assert_eq!(texts(&panel, 20, 3), ["E (3x) 9"]);
        assert_eq!(panel.copied(), "E (3x) 9\n");

        // A daemon that was restarted counts anew.
        let mut log = ConsoleLog::new();
        log.log(ConsoleLevel::Error, "after", None);
        panel.take(log.read(panel.cursor, 100, 1000), 20);
        assert_eq!(texts(&panel, 20, 3), ["E after"]);
    }

    /// A panel of `log`, scrolled up by `rows`, that shows `height` rows of 20 cells.
    fn scrolled(log: &ConsoleLog, rows: isize, height: usize) -> ConsolePanel {
        let mut panel = ConsolePanel::default();
        panel.take(log.read(None, 500, 100_000), 20);
        panel.scroll(rows, 20, height);
        panel
    }

    #[test]
    fn a_line_that_repeats_does_not_move_the_view() {
        for errors_only in [false, true] {
            let mut log = ConsoleLog::new();
            for n in 0..10 {
                log.log(ConsoleLevel::Error, &n.to_string(), None);
            }
            // Two rows from the start, three with a count of two digits.
            let again = "0123456789 0123456789 0123";
            log.log(ConsoleLevel::Error, again, None);
            // Up in the entries before it, and within its own rows.
            for up in [1, 5] {
                let mut panel = scrolled(&log, up, 3);
                panel.errors_only = errors_only;
                let shown = texts(&panel, 20, 3);
                for _ in 0..12 {
                    log.log(ConsoleLevel::Error, again, None);
                    panel.take(log.read(panel.cursor, 500, 100_000), 20);
                    if up == 5 {
                        assert_eq!(texts(&panel, 20, 3), shown);
                    }
                    assert!(
                        panel.below <= up.unsigned_abs() + 1,
                        "{} rows below",
                        panel.below
                    );
                }
            }
        }
    }

    #[test]
    fn an_entry_that_is_not_shown_does_not_count() {
        let mut log = ConsoleLog::new();
        for n in 0..10 {
            log.log(ConsoleLevel::Error, &n.to_string(), None);
        }
        log.log(ConsoleLevel::Info, "tick", None);
        let mut panel = scrolled(&log, 0, 3);
        panel.errors_only = true;
        panel.scroll(4, 20, 3);
        let shown = texts(&panel, 20, 3);
        for _ in 0..5 {
            log.log(ConsoleLevel::Info, "tick", None);
            panel.take(log.read(panel.cursor, 500, 100_000), 20);
            assert_eq!(texts(&panel, 20, 3), shown);
        }
    }

    #[test]
    fn a_view_at_the_top_stays_full() {
        let mut log = ConsoleLog::new();
        for n in 0..500 {
            log.log(ConsoleLevel::Info, &n.to_string(), None);
        }
        let mut panel = scrolled(&log, isize::MAX, 5);
        assert_eq!(texts(&panel, 20, 5)[0], "I 0");
        for n in 500..1200 {
            log.log(ConsoleLevel::Info, &n.to_string(), None);
            panel.take(log.read(panel.cursor, 500, 100_000), 20);
            assert_eq!(texts(&panel, 20, 5).len(), 5, "after {n}");
        }
        assert_eq!(texts(&panel, 20, 5)[0], "I 700");
        // The first key down moves it.
        panel.scroll(-1, 20, 5);
        assert_eq!(texts(&panel, 20, 5)[0], "I 701");
    }

    #[test]
    fn a_new_log_or_a_wider_terminal_leaves_no_empty_view() {
        let mut log = ConsoleLog::new();
        for _ in 0..5 {
            log.log(ConsoleLevel::Info, &"long ".repeat(20), None);
            log.log(ConsoleLevel::Info, "short", None);
        }
        let mut panel = scrolled(&log, isize::MAX, 5);
        assert_eq!(texts(&panel, 200, 5).len(), 5);
        assert_eq!(texts(&panel, 200, 50).len(), 10);

        let mut restarted = ConsoleLog::new();
        restarted.log(ConsoleLevel::Info, "after", None);
        panel.take(restarted.read(panel.cursor, 500, 100_000), 20);
        assert_eq!(texts(&panel, 20, 5), ["I after"]);
        for n in 0..9 {
            restarted.log(ConsoleLevel::Info, &n.to_string(), None);
        }
        panel.take(restarted.read(panel.cursor, 500, 100_000), 20);
        assert_eq!(texts(&panel, 20, 1), ["I 8"]);
    }
}
