//! The servers known to speak HTTP/3, kept for the next start.
//!
//! A server says so over HTTP/2, and is asked over HTTP/3 from then on. Who remembers it
//! connects to it in one round trip less, from the first request on.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use switchy_http::native::{Client, Http3Server};

/// How long after a change the file is written: a page brings many at once.
const PAUSE: Duration = Duration::from_secs(2);

/// The file. Times are seconds since 1970.
#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    /// The format version.
    version: u32,
    servers: Vec<SavedServer>,
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            version: 1,
            servers: Vec::new(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedServer {
    authority: String,
    port: u16,
    /// Until when it is believed.
    until: u64,
    #[serde(default)]
    failures: u32,
    /// Until when HTTP/3 is not tried, for it failed.
    #[serde(default)]
    rests_until: u64,
}

fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Keeps what `client` knows in a file, which is a hint: without it servers tell again.
pub struct Http3Servers {
    client: Client,
    file: PathBuf,
    /// What [`Client::http3_changes`] was when the file was written.
    saved: AtomicU64,
    /// Whether it is about to be written.
    is_due: AtomicBool,
}

impl Http3Servers {
    /// Has `client` know the servers in `file`, and keeps what it learns there.
    pub fn open(client: Client, file: PathBuf) -> Self {
        let saved = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Saved>(&bytes).ok());
        if let Some(saved) = saved {
            let now = seconds(SystemTime::now());
            let left = |until: u64| Duration::from_secs(until.saturating_sub(now));
            let servers = saved.servers.into_iter().map(|server| Http3Server {
                authority: server.authority,
                port: server.port,
                lasts: left(server.until),
                failures: server.failures,
                rests: left(server.rests_until),
            });
            client.restore_http3_servers(servers.collect());
        }
        Self {
            saved: AtomicU64::new(client.http3_changes()),
            is_due: AtomicBool::new(false),
            client,
            file,
        }
    }

    /// The client may have learned something. Called on the network thread.
    pub fn note(self: &Arc<Self>) {
        if self.is_saved() || self.is_due.swap(true, Ordering::AcqRel) {
            return;
        }
        let servers = Arc::clone(self);
        drop(switchy_async::task::spawn(async move {
            switchy_async::time::sleep(PAUSE).await;
            servers.is_due.store(false, Ordering::Release);
            servers.save();
        }));
    }

    fn is_saved(&self) -> bool {
        self.client.http3_changes() == self.saved.load(Ordering::Acquire)
    }

    fn save(&self) {
        let changes = self.client.http3_changes();
        let now = seconds(SystemTime::now());
        let servers = self.client.http3_servers().into_iter();
        let saved = Saved {
            servers: servers
                .map(|server| SavedServer {
                    authority: server.authority,
                    port: server.port,
                    until: now + server.lasts.as_secs(),
                    failures: server.failures,
                    rests_until: if server.rests.is_zero() {
                        0
                    } else {
                        now + server.rests.as_secs()
                    },
                })
                .collect(),
            ..Saved::default()
        };
        // (Where it cannot be written, it is not tried again before something else changes.)
        self.saved.store(changes, Ordering::Release);
        if let Ok(json) = serde_json::to_vec(&saved) {
            let _ = trowser_private_files::write(&self.file, &json);
        }
    }
}

impl Drop for Http3Servers {
    fn drop(&mut self) {
        if !self.is_saved() {
            self.save();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> Client {
        Client::builder().build().expect("TLS")
    }

    #[test]
    fn servers_are_there_for_the_next_client() {
        let root = std::env::temp_dir().join(format!("trowser-http3-{}", std::process::id()));
        let file = root.join("http3.json");
        let server = |authority: &str, lasts, rests| Http3Server {
            authority: authority.to_string(),
            port: 443,
            lasts: Duration::from_secs(lasts),
            failures: u32::from(rests > 0),
            rests: Duration::from_secs(rests),
        };
        let servers = Http3Servers::open(client(), file.clone());
        assert!(servers.is_saved());
        (servers.client).restore_http3_servers(vec![
            server("a.test", 1000, 0),
            server("b.test:8443", 5000, 600),
        ]);
        assert!(!servers.is_saved());
        drop(servers);

        let next = Http3Servers::open(client(), file.clone());
        assert!(next.is_saved());
        let known = next.client.http3_servers();
        let names = known.iter().map(|server| server.authority.as_str());
        assert_eq!(names.collect::<Vec<_>>(), ["a.test", "b.test:8443"]);
        assert!(known[0].rests.is_zero() && known[0].lasts.as_secs().abs_diff(1000) <= 5);
        assert!(known[1].failures == 1 && known[1].rests.as_secs().abs_diff(600) <= 5);

        // A file that says nothing of use is no reason to fail.
        std::fs::write(&file, "{").expect("write");
        let next = Http3Servers::open(client(), file);
        assert_eq!(next.client.http3_servers(), Vec::new());
        std::fs::remove_dir_all(&root).expect("clean up");
    }
}
