//! `localStorage` of a profile in files, one for each origin.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use bmux_html::{StorageArea, StorageHook, origin_area};
use serde::{Deserialize, Serialize};
use switchy_thread::sync::{Mutex, MutexGuard, PoisonError};

/// How long after a change the file is written: pages make many at once.
const PAUSE: Duration = Duration::from_secs(1);

/// The file of an area.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    /// The format version.
    version: u32,
    /// Whose entries these are.
    area: String,
    entries: BTreeMap<String, String>,
}

/// Areas that changed since their files were written.
#[derive(Default)]
struct Due {
    areas: BTreeMap<String, Arc<StorageArea>>,
    /// Whether a thread waits to write them.
    is_waiting: bool,
}

/// Keeps the areas in files that only the user can read.
pub struct LocalStorageFiles {
    directory: PathBuf,
    due: Mutex<Due>,
    /// For the thread that writes.
    this: Weak<Self>,
}

impl LocalStorageFiles {
    /// Keeps them in `directory`, which is there once there is something in it.
    #[must_use]
    pub fn new(directory: PathBuf) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            directory,
            due: Mutex::default(),
            this: Weak::clone(this),
        })
    }

    fn due(&self) -> MutexGuard<'_, Due> {
        self.due.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes what changed.
    pub fn save(&self) {
        // (Held while writing: what is written last is the newest.)
        let mut due = self.due();
        for (name, area) in std::mem::take(&mut due.areas) {
            self.store(&name, &area.entries());
        }
        due.is_waiting = false;
    }

    fn file(&self, area: &str) -> PathBuf {
        self.directory.join(format!("{}.json", file_name(area)))
    }
}

/// A file name for an area that says whose it is, and has nothing in it that a file system would
/// not take.
fn file_name(area: &str) -> String {
    use std::fmt::Write as _;
    const MAX: usize = 200;
    let mut name = String::new();
    for byte in area.bytes() {
        if matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-') {
            name.push(char::from(byte));
        } else {
            let _ = write!(name, "_{byte:02x}");
        }
    }
    if name.len() > MAX {
        // FNV-1a. (Should two ever be the same, the file says whose it is.)
        let hash = area.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
        name.truncate(MAX - 17);
        let _ = write!(name, "~{hash:016x}");
    }
    name
}

impl StorageHook for LocalStorageFiles {
    fn load(&self, area: &str) -> BTreeMap<String, String> {
        if let Some(due) = self.due().areas.get(area) {
            return due.entries();
        }
        std::fs::read(self.file(area))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Saved>(&bytes).ok())
            .filter(|saved| saved.area == area)
            .map_or_default(|saved| saved.entries)
    }

    fn store(&self, area: &str, entries: &BTreeMap<String, String>) {
        let file = self.file(area);
        if entries.is_empty() {
            let _ = std::fs::remove_file(file);
            return;
        }
        let saved = Saved {
            version: 1,
            area: area.to_string(),
            entries: entries.clone(),
        };
        // (Where it cannot be written, pages still have it until the daemon ends.)
        if let Ok(json) = serde_json::to_vec(&saved) {
            let _ = trowser_private_files::write(&file, &json);
        }
    }

    fn area(&self, url: &str, origin: &str, top: Option<&str>) -> String {
        origin_area(url, origin, top)
    }

    fn changed(&self, area: &Arc<StorageArea>) {
        let mut due = self.due();
        if !due.areas.contains_key(area.name()) {
            due.areas.insert(area.name().to_string(), Arc::clone(area));
        }
        if std::mem::replace(&mut due.is_waiting, true) {
            return;
        }
        drop(due);
        let this = Weak::clone(&self.this);
        switchy_thread::thread::spawn(move || {
            switchy_thread::thread::sleep(PAUSE);
            if let Some(this) = this.upgrade() {
                this.save();
            }
        });
    }
}

/// Writes what changed when the browser ends.
pub struct SaveAtEnd(pub Arc<LocalStorageFiles>);

impl Drop for SaveAtEnd {
    fn drop(&mut self) {
        self.0.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_html::{StorageUser, StorageWatcher, WebStorage};

    #[test]
    fn entries_are_there_for_the_next_daemon() {
        let root = std::env::temp_dir().join(format!("trowser-storage-{}", std::process::id()));
        let watcher = Arc::new(StorageWatcher::new(None));
        let by = StorageUser {
            watcher: &watcher,
            url: "https://a.test/",
        };
        let open = || {
            let files = LocalStorageFiles::new(root.clone());
            (
                WebStorage::kept_by(Arc::clone(&files) as _),
                SaveAtEnd(files),
            )
        };
        let area = |storage: &WebStorage, top| {
            storage.area_for("https://a.test/x?y#z", "https://a.test", top)
        };
        let (storage, end) = open();
        assert!(area(&storage, None).is_empty());
        assert!(area(&storage, None).set("k", "1", 100, by));
        assert!(area(&storage, None).set("k", "ü", 100, by));
        assert!(area(&storage, Some("https://b.test")).set("k", "framed", 100, by));
        drop(end);

        let (storage, end) = open();
        assert_eq!(area(&storage, None).get("k").as_deref(), Some("ü"));
        let framed = area(&storage, Some("https://b.test"));
        assert_eq!(framed.get("k").as_deref(), Some("framed"));
        area(&storage, None).clear(by);
        drop(end);
        let files = std::fs::read_dir(&root).expect("the directory");
        let names = files.map(|file| file.expect("a file").file_name());
        assert_eq!(
            names.collect::<Vec<_>>(),
            ["https_3a_2f_2fa.test_5ehttps_3a_2f_2fb.test.json"]
        );
        std::fs::remove_dir_all(&root).expect("clean up");
    }

    #[test]
    fn file_names_are_short_and_safe() {
        assert_eq!(file_name("../A"), ".._2f_41");
        let long = |end: &str| file_name(&format!("https://{}{end}", "a".repeat(300)));
        assert_eq!(long("").len(), 200);
        assert_ne!(long("b"), long("c"));
    }
}
