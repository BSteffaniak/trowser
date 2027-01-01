//! Documents that are not shown any more, kept for when the user goes back to them.
//!
//! Going back to a document that is still there shows it at once and as it was left. Each takes
//! what a page takes (its scripts' heap, its document, its layout; some 20 to 150 MB), so there
//! are few of them, and not for long. They do nothing meanwhile: nobody ticks them.

use std::sync::Arc;
use std::time::{Duration, Instant};

use switchy_thread::sync::{Mutex, MutexGuard, PoisonError};
use switchy_thread::thread::{Builder, JoinHandle};
use trowser_session_models::TabId;

use crate::history::DocumentId;
use crate::host::HostedTab;

struct Kept {
    tab: TabId,
    id: DocumentId,
    document: Arc<HostedTab>,
    since: Instant,
    /// Tells the document that it is left. Gives whether it can be come back to.
    leaving: JoinHandle<bool>,
}

/// The documents that are kept, the one that was left last at the end.
pub struct KeptDocuments {
    most: usize,
    kept: Arc<Mutex<Vec<Kept>>>,
}

impl KeptDocuments {
    /// Keeps `most` documents, of all tabs together.
    pub fn new(most: usize) -> Self {
        Self {
            most,
            kept: Arc::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Kept>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `tab` does not show `document` any more. It is kept as `id`, if that is given and the
    /// document can be. Its scripts hear of it beside what the tab goes on with.
    pub fn leave(&self, tab: &TabId, document: Arc<HostedTab>, id: Option<DocumentId>) {
        let id = id.filter(|_| self.most > 0 && document.may_be_kept());
        let thread = Builder::new().name("trowser-leave".to_string());
        let Some(id) = id else {
            // (Without the thread, it goes without a word.)
            let _ = thread.spawn(move || document.leave(false));
            return;
        };
        let (left, all, from) = (Arc::clone(&document), Arc::clone(&self.kept), tab.clone());
        // (Taken before the thread looks for the document in it.)
        let mut kept = self.lock();
        let leaving = thread.spawn(move || {
            let can_be_kept = left.leave(true);
            if !can_be_kept {
                let mut kept = all.lock().unwrap_or_else(PoisonError::into_inner);
                let at = kept
                    .iter()
                    .position(|kept| kept.id == id && kept.tab == from);
                let gone = at.map(|at| kept.remove(at));
                drop(kept);
                drop(gone);
            }
            can_be_kept
        });
        let Ok(leaving) = leaving else {
            return;
        };
        kept.push(Kept {
            tab: tab.clone(),
            id,
            document,
            since: Instant::now(),
            leaving,
        });
        let too_many = kept.len().saturating_sub(self.most);
        let gone = kept.drain(..too_many).collect::<Vec<_>>();
        drop(kept);
        drop(gone);
    }

    /// The document that `tab` left as `id`, if it is still there. It is not kept any more.
    pub fn take(&self, tab: &TabId, id: DocumentId) -> Option<Arc<HostedTab>> {
        let mut all = self.lock();
        let at = all
            .iter()
            .position(|kept| kept.id == id && kept.tab == *tab)?;
        let kept = all.remove(at);
        drop(all);
        let can_come_back = kept.leaving.join().unwrap_or(false);
        can_come_back.then_some(kept.document)
    }

    /// Lets go of the documents of `tab` except for those that `is_wanted`.
    pub fn retain(&self, tab: &TabId, is_wanted: impl Fn(DocumentId) -> bool) {
        self.remove(|kept| kept.tab == *tab && !is_wanted(kept.id));
    }

    /// Lets go of the documents that were left longer than `age` ago.
    pub fn forget_older(&self, age: Duration) {
        self.remove(|kept| kept.since.elapsed() >= age);
    }

    fn remove(&self, is_gone: impl Fn(&Kept) -> bool) {
        let mut kept = self.lock();
        let gone = kept
            .extract_if(.., |kept| is_gone(kept))
            .collect::<Vec<_>>();
        drop(kept);
        // (Ending a page takes a moment.)
        drop(gone);
    }

    /// How many there are.
    pub fn len(&self) -> usize {
        self.lock().len()
    }
}
