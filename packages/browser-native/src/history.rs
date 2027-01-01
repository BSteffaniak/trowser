//! The session history of tabs: what Back and Forward go through.

use std::collections::BTreeMap;
use std::ops::Range;

use bmux_html::{HistoryPlace, PageHistory, SavedState};

/// How a committed document changes the tab's history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryMode {
    /// A new navigation: drop forward entries and append.
    Push,
    /// A reload: replace the current entry.
    Replace,
    /// Back or forward to an existing entry.
    Traverse(usize),
}

/// Names a document among those of a tab, also once it is gone.
pub type DocumentId = u64;

/// A place in the history.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
    /// The URL to load when the document is not there any more.
    pub url: String,
    /// The document that made it. Those it made itself, with the History API, are next to each
    /// other.
    pub document: DocumentId,
    /// The row of the document that was at the top of the view.
    pub scroll_row: u32,
    /// What the document kept with it when it was left.
    pub saved: SavedState,
}

impl Entry {
    /// Where the view starts again when the tab comes back to it.
    pub const fn restored_row(&self) -> u32 {
        if self.saved.restores_scroll {
            self.scroll_row
        } else {
            0
        }
    }
}

/// What is known of the entries that a document made.
#[derive(Debug, Clone, Copy, Default)]
struct Seen {
    changes: u64,
    pushes: u64,
    /// Which of them it is at.
    index: usize,
}

/// The history of a tab.
#[derive(Debug, Clone, Default)]
pub struct History {
    entries: Vec<Entry>,
    index: usize,
    seen: BTreeMap<DocumentId, Seen>,
}

impl History {
    /// The entry that the tab is at.
    pub fn current(&self) -> Option<&Entry> {
        self.entries.get(self.index)
    }

    /// The view of the tab starts at `row` of its document.
    pub fn scrolled_to(&mut self, row: u32) {
        if let Some(entry) = self.entries.get_mut(self.index) {
            entry.scroll_row = row;
        }
    }

    /// The entry `delta` steps from the current one, and its index.
    pub fn at(&self, delta: isize) -> Option<(usize, &Entry)> {
        let index = self.index.checked_add_signed(delta)?;
        self.entries.get(index).map(|entry| (index, entry))
    }

    /// Whether an entry leads to `document`.
    pub fn leads_to(&self, document: DocumentId) -> bool {
        self.entries.iter().any(|entry| entry.document == document)
    }

    /// Where a document that loads from `url` will be.
    pub fn place(&self, url: &str, mode: HistoryMode) -> HistoryPlace {
        let index = match mode {
            HistoryMode::Push => None,
            HistoryMode::Replace => Some(self.index),
            HistoryMode::Traverse(index) => Some(index),
        };
        let Some((index, entry)) =
            index.and_then(|index| self.entries.get(index).map(|entry| (index, entry)))
        else {
            return HistoryPlace {
                before: self.entries.len().min(self.index + 1),
                ..HistoryPlace::default()
            };
        };
        HistoryPlace {
            before: index,
            after: self.entries.len() - index - 1,
            // (Another page knows nothing of it.)
            saved: if entry.url == url {
                entry.saved.clone()
            } else {
                SavedState::default()
            },
        }
    }

    /// Where `document` is when the tab comes back to its entry `target`.
    pub fn place_of(&self, document: DocumentId, target: usize) -> HistoryPlace {
        let run = self.run(document, target);
        HistoryPlace {
            before: run.start,
            after: self.entries.len() - run.end,
            ..HistoryPlace::default()
        }
    }

    /// The current document keeps `saved` with its entries.
    pub fn save(&mut self, saved: Vec<SavedState>) {
        let Some(document) = self.current().map(|entry| entry.document) else {
            return;
        };
        let run = self.run(document, self.index);
        for (entry, saved) in self.entries[run].iter_mut().zip(saved) {
            entry.saved = saved;
        }
    }

    /// The tab shows `document`, which was loaded from `url`.
    pub fn record(&mut self, url: &str, document: DocumentId, mode: HistoryMode) {
        let entry = Entry {
            url: url.to_string(),
            document,
            scroll_row: 0,
            saved: self.place(url, mode).saved,
        };
        match mode {
            HistoryMode::Replace if self.index < self.entries.len() => {
                self.entries[self.index] = entry;
            }
            HistoryMode::Push | HistoryMode::Replace => {
                self.entries.truncate(self.index + 1);
                self.entries.push(entry);
                self.index = self.entries.len() - 1;
            }
            HistoryMode::Traverse(index) if index < self.entries.len() => {
                self.entries[index] = entry;
                self.index = index;
            }
            HistoryMode::Traverse(_) => {}
        }
        self.forget_gone();
    }

    /// The tab shows `document` again, which was kept. Returns how many entries of its own it
    /// has to go to be at entry `target`.
    pub fn come_back(&mut self, document: DocumentId, target: usize) -> isize {
        let at = self.run(document, target).start + self.seen(document).index;
        self.index = at.min(self.entries.len().saturating_sub(1));
        target.cast_signed() - self.index.cast_signed()
    }

    /// How often the entries of the current document had changed when they were last looked at.
    pub fn seen_changes(&self) -> u64 {
        (self.current()).map_or(0, |entry| self.seen(entry.document).changes)
    }

    /// The current document has the entries `page` now.
    pub fn follow(&mut self, page: PageHistory) {
        let Some(document) = self.current().map(|entry| entry.document) else {
            return;
        };
        let mut run = self.run(document, self.index);
        let mut known = run.len();
        if page.pushes > self.seen(document).pushes {
            // What came after the document is not ahead any more, nor what came after where it was.
            run.end = self.entries.len();
            known = known.min(self.seen(document).index + 1);
        }
        self.index = run.start + page.index;
        // (Entries it had already are still where they were left.)
        let mut left = self.entries[run.clone()].iter().take(known).cloned();
        let entries = (page.urls.into_iter())
            .map(|url| Entry {
                url,
                document,
                ..left.next().unwrap_or_default()
            })
            .collect::<Vec<_>>();
        self.entries.splice(run, entries);
        let seen = Seen {
            changes: page.changes,
            pushes: page.pushes,
            index: page.index,
        };
        self.seen.insert(document, seen);
        self.forget_gone();
    }

    fn seen(&self, document: DocumentId) -> Seen {
        self.seen.get(&document).copied().unwrap_or_default()
    }

    /// The entries of `document` around the one at `index`.
    fn run(&self, document: DocumentId, index: usize) -> Range<usize> {
        let is_other = |entry: &Entry| entry.document != document;
        let before = self.entries[..index].iter().rposition(is_other);
        let after = self.entries[index..].iter().position(is_other);
        before.map_or(0, |before| before + 1)
            ..after.map_or(self.entries.len(), |after| index + after)
    }

    fn forget_gone(&mut self) {
        let entries = &self.entries;
        (self.seen).retain(|document, _| entries.iter().any(|entry| entry.document == *document));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(history: &History) -> (Vec<&str>, usize) {
        let urls = history.entries.iter().map(|entry| entry.url.as_str());
        (urls.collect(), history.index)
    }

    fn page(urls: &[&str], index: usize, pushes: u64, changes: u64) -> PageHistory {
        PageHistory {
            urls: urls.iter().map(ToString::to_string).collect(),
            index,
            pushes,
            changes,
        }
    }

    #[test]
    fn navigations_add_replace_and_go_to_entries() {
        let mut history = History::default();
        history.record("a", 1, HistoryMode::Push);
        history.record("b", 2, HistoryMode::Push);
        history.record("c", 3, HistoryMode::Push);
        history.record("b2", 4, HistoryMode::Traverse(1));
        assert_eq!(urls(&history), (vec!["a", "b2", "c"], 1));
        assert!(history.leads_to(4) && !history.leads_to(2));
        history.record("b3", 5, HistoryMode::Replace);
        assert_eq!(urls(&history), (vec!["a", "b3", "c"], 1));
        history.record("d", 6, HistoryMode::Push);
        assert_eq!(urls(&history), (vec!["a", "b3", "d"], 2));
        assert!(history.at(1).is_none() && history.at(-3).is_none());
        assert_eq!(history.at(-2).map(|(index, _)| index), Some(0));
    }

    #[test]
    fn what_a_document_kept_is_there_when_its_entry_loads_again() {
        let saved = |state: &str| SavedState {
            state: Some(state.to_string()),
            restores_scroll: false,
        };
        let mut history = History::default();
        assert_eq!(history.place("a", HistoryMode::Push).before, 0);
        history.record("a", 1, HistoryMode::Push);
        history.follow(page(&["a", "a1"], 1, 1, 1));
        history.scrolled_to(9);
        history.save(vec![saved("1"), saved("2")]);
        let next = history.place("b", HistoryMode::Push);
        assert_eq!((next.before, next.after), (2, 0));
        history.record("b", 2, HistoryMode::Push);
        let back = history.place("a1", HistoryMode::Traverse(1));
        assert_eq!((back.before, back.after), (1, 1));
        assert_eq!(back.saved, saved("2"));
        // It led to another page, which knows nothing of it.
        let moved = history.place("c", HistoryMode::Traverse(1));
        assert_eq!(moved.saved, SavedState::default());
        let kept = history.place_of(1, 1);
        assert_eq!((kept.before, kept.after), (0, 1));
        history.record("a1", 3, HistoryMode::Traverse(1));
        assert_eq!(
            history.current().map(|entry| entry.saved.clone()),
            Some(saved("2"))
        );
        assert_eq!(
            history.at(-1).map(|(_, entry)| entry.saved.clone()),
            Some(saved("1"))
        );
        assert_eq!(history.entries[1].restored_row(), 0);
    }

    #[test]
    fn a_document_has_its_own_entries_between_those_of_others() {
        let mut history = History::default();
        history.record("a", 1, HistoryMode::Push);
        history.record("b", 2, HistoryMode::Push);
        history.follow(page(&["b", "b1", "b2"], 2, 2, 2));
        assert_eq!(urls(&history), (vec!["a", "b", "b1", "b2"], 3));
        history.scrolled_to(9);
        history.record("c", 3, HistoryMode::Push);
        // Two back is the second of the entries of `b`, which was left at its third.
        assert_eq!(history.come_back(2, 2), -1);
        assert_eq!(urls(&history).1, 3);
        // (It goes there: what comes after it stays.)
        history.follow(page(&["b", "b1", "b2"], 1, 2, 3));
        assert_eq!(urls(&history), (vec!["a", "b", "b1", "b2", "c"], 2));
        assert_eq!(history.entries[3].scroll_row, 9);
        // It goes on somewhere else: that does not.
        history.follow(page(&["b", "b1", "b3"], 2, 3, 4));
        assert_eq!(urls(&history), (vec!["a", "b", "b1", "b3"], 3));
        assert_eq!(history.entries[3].scroll_row, 0);
        assert_eq!(history.seen_changes(), 4);
        // It is gone, and one of its entries loads again: the others are still there.
        history.record("b1", 4, HistoryMode::Traverse(2));
        history.follow(page(&["x"], 0, 0, 1));
        assert_eq!(urls(&history), (vec!["a", "b", "x", "b3"], 2));
    }
}
