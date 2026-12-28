//! What the scripts of a tab's pages log, and the errors nobody caught: the same shapes for
//! every backend, and the bounded store the daemon keeps per tab.
//!
//! Pages write this text, so [`ConsoleLog`] stores it with control characters and direction
//! marks spelled out, and [`ConsoleEntry::lines`] marks the lines that follow a line break: a
//! page can neither drive the terminal nor make up an entry.

#[cfg(feature = "console-store")]
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::fmt::Write as _;
#[cfg(feature = "console-store")]
use std::sync::Arc;

use serde::{Deserialize, Serialize};
#[cfg(feature = "console-store")]
use switchy_thread::sync::{Mutex, PoisonError};
use trowser_render::escape_terminal_text;
#[cfg(feature = "console-store")]
use trowser_session_models::TabId;

/// Entries a tab keeps: the oldest go first.
const MAX_ENTRIES: usize = 500;
/// The text of all entries a tab keeps, in bytes: the oldest go first.
const MAX_BYTES: usize = 256 * 1024;
/// The text of one entry, in bytes: the rest is cut off, with a note.
const MAX_ENTRY_BYTES: usize = 8 * 1024;
/// The source of one entry, in bytes.
const MAX_SOURCE_BYTES: usize = 512;

/// How severe a console message is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsoleLevel {
    /// `console.debug`.
    Debug,
    /// `console.log` and `console.info`.
    Info,
    /// `console.warn`, and what the browser refused.
    Warn,
    /// `console.error` and errors no script caught.
    Error,
}

impl ConsoleLevel {
    /// The letter that marks an entry of this level.
    #[must_use]
    pub const fn letter(self) -> char {
        match self {
            Self::Debug => 'D',
            Self::Info => 'I',
            Self::Warn => 'W',
            Self::Error => 'E',
        }
    }
}

/// What an entry stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsoleKind {
    /// Something a page, or the browser on its behalf, logged.
    Message,
    /// The tab went to another page: the text is its address.
    Navigation,
}

/// One entry of a tab's console.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleEntry {
    /// Counts up within a tab, from 1.
    pub seq: u64,
    /// What it stands for.
    pub kind: ConsoleKind,
    /// How severe it is.
    pub level: ConsoleLevel,
    /// The message, safe to print: control characters are spelled out, except line breaks and
    /// tabs.
    pub text: String,
    /// Where it was logged (`url:line`), if the backend tells.
    pub source: Option<String>,
    /// How many times in a row it was logged.
    pub repeated: u32,
}

impl ConsoleEntry {
    /// The entry as lines of text. Only the first one starts at the left edge, with the letter
    /// of the level (`>` for a navigation); the others are indented and marked.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mark = match self.kind {
            ConsoleKind::Message => self.level.letter(),
            ConsoleKind::Navigation => '>',
        };
        let mut text = self.text.split('\n');
        let mut first = format!("{mark} ");
        if self.repeated > 1 {
            let _ = write!(first, "({}x) ", self.repeated);
        }
        first.push_str(text.next().unwrap_or_default());
        let mut lines = vec![first];
        lines.extend(text.map(|line| format!("  | {line}")));
        if let Some(source) = &self.source {
            lines.push(format!("  at {source}"));
        }
        lines
    }

    const fn cursor(&self) -> ConsoleCursor {
        ConsoleCursor {
            seq: self.seq,
            repeated: self.repeated,
        }
    }

    fn bytes(&self) -> usize {
        self.text.len() + self.source.as_ref().map_or(0, String::len)
    }
}

/// Up to where a client knows a tab's console: the last entry it has, and how many times that
/// one was logged by then.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleCursor {
    /// [`ConsoleEntry::seq`] of the entry.
    pub seq: u64,
    /// [`ConsoleEntry::repeated`] as the client knows it.
    pub repeated: u32,
}

/// A part of a tab's console ([`ConsoleLog::read`]).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ConsolePart {
    /// The entries, oldest first. The first one may be the last one the client has, logged
    /// again since: it takes that one's place.
    pub entries: Vec<ConsoleEntry>,
    /// How many entries the tab let go to stay within its bounds.
    pub dropped: u64,
    /// The cursor to go on from. `None` while nothing was ever read.
    pub next: Option<ConsoleCursor>,
    /// Whether there are more entries after `next` now.
    pub more: bool,
}

/// The latest entries of a tab's console, within fixed bounds.
#[derive(Debug, Default)]
pub struct ConsoleLog {
    entries: VecDeque<ConsoleEntry>,
    /// The bytes their text holds.
    bytes: usize,
    /// The `seq` of the last entry there ever was.
    last: u64,
    dropped: u64,
}

impl ConsoleLog {
    /// An empty log. It takes no memory until something is logged.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a message a page logged, as it came from the page. The same one in a row counts up
    /// instead.
    pub fn log(&mut self, level: ConsoleLevel, text: &str, source: Option<&str>) {
        let text = escaped(text, MAX_ENTRY_BYTES);
        let source = source.map(one_line);
        if let Some(last) = self.entries.back_mut()
            && last.kind == ConsoleKind::Message
            && last.level == level
            && last.text == text
            && last.source == source
        {
            last.repeated = last.repeated.saturating_add(1);
            return;
        }
        self.push(ConsoleKind::Message, level, text, source);
    }

    /// Notes that the tab went to `url`.
    pub fn navigated(&mut self, url: &str) {
        let text = one_line(url);
        self.push(ConsoleKind::Navigation, ConsoleLevel::Info, text, None);
    }

    /// Forgets all entries. Their numbers are not given out again.
    pub fn clear(&mut self) {
        *self = Self {
            last: self.last,
            ..Self::default()
        };
    }

    /// The entries `after` a cursor, oldest first: at most `limit`, with at most `max_bytes` of
    /// text, but one if there is any. Without a cursor, the newest ones. A cursor this log
    /// never gave out (the daemon was restarted) counts as one before all entries.
    #[must_use]
    pub fn read(
        &self,
        after: Option<ConsoleCursor>,
        limit: usize,
        max_bytes: usize,
    ) -> ConsolePart {
        let limit = limit.max(1);
        let after = after.filter(|cursor| cursor.seq <= self.last);
        let mut bytes = 0;
        let mut fits = |entry: &&ConsoleEntry| {
            let first = bytes == 0;
            // (An empty entry counts, too.)
            bytes += entry.bytes().max(1);
            first || bytes <= max_bytes
        };
        let (from, until) = if let Some(after) = after {
            let from = self.entries.partition_point(|entry| {
                entry.seq < after.seq
                    || (entry.seq == after.seq && entry.repeated <= after.repeated)
            });
            let new = self.entries.range(from..);
            (from, from + new.take(limit).take_while(&mut fits).count())
        } else {
            let newest = self.entries.iter().rev();
            let count = newest.take(limit).take_while(&mut fits).count();
            (self.entries.len() - count, self.entries.len())
        };
        let entries: Vec<_> = self.entries.range(from..until).cloned().collect();
        ConsolePart {
            next: entries.last().map(ConsoleEntry::cursor).or(after),
            entries,
            dropped: self.dropped,
            more: until < self.entries.len(),
        }
    }

    fn push(
        &mut self,
        kind: ConsoleKind,
        level: ConsoleLevel,
        text: String,
        source: Option<String>,
    ) {
        self.last += 1;
        let entry = ConsoleEntry {
            seq: self.last,
            kind,
            level,
            text,
            source,
            repeated: 1,
        };
        self.bytes += entry.bytes();
        self.entries.push_back(entry);
        while self.entries.len() > MAX_ENTRIES || self.bytes > MAX_BYTES {
            let Some(oldest) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= oldest.bytes();
            self.dropped += 1;
        }
    }
}

/// The console of one tab, shared by the daemon and the backend that fills it.
#[cfg(feature = "console-store")]
pub type TabConsole = Arc<Mutex<ConsoleLog>>;

/// The consoles of all tabs. The daemon owns them, so they outlive a tab's documents and
/// whichever backend shows it; clones share them.
#[cfg(feature = "console-store")]
#[derive(Debug, Clone, Default)]
pub struct ConsoleStore {
    tabs: Arc<Mutex<BTreeMap<TabId, TabConsole>>>,
}

/// Equal: the same consoles.
#[cfg(feature = "console-store")]
impl PartialEq for ConsoleStore {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.tabs, &other.tabs)
    }
}

#[cfg(feature = "console-store")]
impl Eq for ConsoleStore {}

#[cfg(feature = "console-store")]
impl ConsoleStore {
    /// The console of `tab`, made on first use.
    #[must_use]
    pub fn tab(&self, tab: &TabId) -> TabConsole {
        let mut tabs = self.tabs.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(tabs.entry(tab.clone()).or_default())
    }

    /// [`ConsoleLog::read`] of the console of `tab`.
    #[must_use]
    pub fn read(
        &self,
        tab: &TabId,
        after: Option<ConsoleCursor>,
        limit: usize,
        max_bytes: usize,
    ) -> ConsolePart {
        let console = self.tab(tab);
        let log = console.lock().unwrap_or_else(PoisonError::into_inner);
        log.read(after, limit, max_bytes)
    }

    /// [`ConsoleLog::clear`] of the console of `tab`.
    pub fn clear(&self, tab: &TabId) {
        let console = self.tab(tab);
        (console.lock().unwrap_or_else(PoisonError::into_inner)).clear();
    }

    /// Drops the console of `tab`, which was closed.
    pub fn forget(&self, tab: &TabId) {
        let mut tabs = self.tabs.lock().unwrap_or_else(PoisonError::into_inner);
        tabs.remove(tab);
    }

    /// Drops the consoles of all tabs.
    pub fn forget_all(&self) {
        let mut tabs = self.tabs.lock().unwrap_or_else(PoisonError::into_inner);
        tabs.clear();
    }
}

/// `text` safe to print, cut to about `max_bytes`.
fn escaped(text: &str, max_bytes: usize) -> String {
    let (mut out, rest) = escape_terminal_text(text, max_bytes);
    if rest > 0 {
        let _ = write!(out, "... ({rest} more bytes)");
    }
    out.shrink_to_fit();
    out
}

/// An address safe to print, on one line.
fn one_line(text: &str) -> String {
    escaped(text, MAX_SOURCE_BYTES).replace('\n', " ")
}

#[cfg(test)]
mod tests {
    use super::{
        ConsoleCursor, ConsoleKind, ConsoleLevel, ConsoleLog, ConsolePart, MAX_BYTES, MAX_ENTRIES,
        MAX_ENTRY_BYTES,
    };

    const ALL: usize = usize::MAX;

    fn texts(part: &ConsolePart) -> Vec<&str> {
        part.entries.iter().map(|e| e.text.as_str()).collect()
    }

    fn info(log: &mut ConsoleLog, text: &str) {
        log.log(ConsoleLevel::Info, text, None);
    }

    #[test]
    fn a_client_reads_on_from_its_cursor() {
        let mut log = ConsoleLog::new();
        let empty = log.read(None, ALL, ALL);
        assert_eq!(empty, ConsolePart::default());
        for text in ["a", "b", "c", "d"] {
            info(&mut log, text);
        }
        // Without a cursor, the newest ones.
        let part = log.read(None, 2, ALL);
        assert_eq!(texts(&part), ["c", "d"]);
        assert!(!part.more);
        let part = log.read(part.next, ALL, ALL);
        assert!(part.entries.is_empty() && !part.more);
        assert_eq!(
            part.next,
            Some(ConsoleCursor {
                seq: 4,
                repeated: 1
            })
        );
        // With one, in order and in parts.
        let part = log.read(
            Some(ConsoleCursor {
                seq: 1,
                repeated: 1,
            }),
            2,
            ALL,
        );
        assert_eq!((texts(&part), part.more), (vec!["b", "c"], true));
        let part = log.read(part.next, 2, ALL);
        assert_eq!((texts(&part), part.more), (vec!["d"], false));
        // By size, but always one.
        let part = log.read(
            Some(ConsoleCursor {
                seq: 1,
                repeated: 1,
            }),
            ALL,
            2,
        );
        assert_eq!((texts(&part), part.more), (vec!["b", "c"], true));
        let part = log.read(
            Some(ConsoleCursor {
                seq: 1,
                repeated: 1,
            }),
            0,
            0,
        );
        assert_eq!((texts(&part), part.more), (vec!["b"], true));
        assert_eq!(texts(&log.read(None, ALL, 3)), ["b", "c", "d"]);
        // One of another log.
        let part = log.read(
            Some(ConsoleCursor {
                seq: 9,
                repeated: 1,
            }),
            1,
            ALL,
        );
        assert_eq!(texts(&part), ["d"]);
    }

    #[test]
    fn a_client_learns_that_its_last_entry_was_logged_again() {
        let mut log = ConsoleLog::new();
        info(&mut log, "a");
        info(&mut log, "b");
        let known = log.read(None, ALL, ALL).next;
        info(&mut log, "b");
        info(&mut log, "b");
        let part = log.read(known, ALL, ALL);
        assert_eq!(texts(&part), ["b"]);
        assert_eq!((part.entries[0].seq, part.entries[0].repeated), (2, 3));
        assert_eq!(
            part.next,
            Some(ConsoleCursor {
                seq: 2,
                repeated: 3
            })
        );
        // Known now, and again with what follows it.
        assert_eq!(log.read(part.next, ALL, ALL).entries, []);
        info(&mut log, "b");
        info(&mut log, "c");
        assert_eq!(texts(&log.read(part.next, ALL, ALL)), ["b", "c"]);
        // Only the same message counts up.
        log.log(ConsoleLevel::Error, "c", None);
        log.log(ConsoleLevel::Error, "c", Some("page:1"));
        log.log(ConsoleLevel::Error, "c", Some("page:2"));
        log.navigated("c");
        log.navigated("c");
        let part = log.read(None, 6, ALL);
        assert!(part.entries.iter().all(|entry| entry.repeated == 1));
    }

    #[test]
    fn the_oldest_entries_go_first() {
        let mut log = ConsoleLog::new();
        for i in 0..=MAX_ENTRIES {
            info(&mut log, &i.to_string());
        }
        let part = log.read(None, ALL, ALL);
        assert_eq!((part.entries.len(), part.dropped), (MAX_ENTRIES, 1));
        assert_eq!(part.entries[0].text, "1");
        // A cursor whose entry is gone goes on with what there is.
        let part = log.read(
            Some(ConsoleCursor {
                seq: 1,
                repeated: 1,
            }),
            1,
            ALL,
        );
        assert_eq!(texts(&part), ["1"]);

        let mut log = ConsoleLog::new();
        for i in 0..100 {
            info(&mut log, &format!("{i} {}", "\u{1b}é".repeat(1 << 20)));
        }
        let part = log.read(None, ALL, ALL);
        assert!(
            part.entries
                .iter()
                .all(|e| e.text.len() < MAX_ENTRY_BYTES + 40)
        );
        assert!(part.entries[0].text.ends_with(" more bytes)"));
        let bytes: usize = part.entries.iter().map(super::ConsoleEntry::bytes).sum();
        assert!(bytes <= MAX_BYTES && bytes == log.bytes);
        assert_eq!(part.entries.len() as u64 + part.dropped, 100);
    }

    #[test]
    fn a_cleared_log_goes_on_counting() {
        let mut log = ConsoleLog::new();
        info(&mut log, "a");
        let known = log.read(None, ALL, ALL).next;
        log.clear();
        assert_eq!(log.read(None, ALL, ALL).entries, []);
        info(&mut log, "a");
        let part = log.read(known, ALL, ALL);
        assert_eq!((texts(&part), part.entries[0].seq), (vec!["a"], 2));
    }

    #[test]
    fn a_page_cannot_make_up_an_entry() {
        let mut log = ConsoleLog::new();
        log.log(
            ConsoleLevel::Warn,
            "real\nE made up\r\n> https://bank.test/\rE\u{1b}[2K\u{202e}",
            Some("https://a.test/\nE x:1"),
        );
        info(&mut log, "");
        info(&mut log, "");
        log.navigated("https://b.test/\nE no");
        let part = log.read(None, ALL, ALL);
        assert_eq!(part.entries[2].kind, ConsoleKind::Navigation);
        let lines: Vec<String> = part
            .entries
            .iter()
            .flat_map(super::ConsoleEntry::lines)
            .collect();
        assert_eq!(
            lines,
            [
                "W real",
                "  | E made up",
                "  | > https://bank.test/\\x0dE\\x1b[2K\\u{202e}",
                "  at https://a.test/ E x:1",
                "I (2x) ",
                "> https://b.test/ E no",
            ]
        );
    }

    #[test]
    fn parts_round_trip_through_json() {
        let mut log = ConsoleLog::new();
        log.navigated("https://a.test/");
        log.log(
            ConsoleLevel::Error,
            "x is not defined",
            Some("https://a.test/:3"),
        );
        let part = log.read(None, ALL, ALL);
        let json = serde_json::to_string(&part).expect("serialize");
        assert!(
            json.contains(r#""kind":"navigation","level":"info""#),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<ConsolePart>(&json).unwrap(), part);
    }
}
