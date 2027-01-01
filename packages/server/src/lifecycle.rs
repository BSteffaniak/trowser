//! Serving and stopping: the accept loop, signals, and what a stop does before the process
//! may end.
//!
//! `server stop`, `SIGTERM` and `SIGINT` take the same path:
//!
//! 1. No new connections, and no new Chromium.
//! 2. The session is saved.
//! 3. Requests in flight get [`DRAIN_TIMEOUT`] to finish. A page can keep its thread busy for
//!    much longer than that; its requests are dropped.
//! 4. Chromium is closed (killed when it does not close) and reaped.
//! 5. The runtime files go.
//!
//! The threads of busy pages are left to the end of the process: the caller must drop the
//! async runtime with a bound (`Runtime::shutdown_timeout`), because dropping it plainly waits
//! for them. A second signal skips what is left.

use std::sync::Mutex as StdMutex;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use tokio::net::UnixListener;
#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinHandle;
#[cfg(unix)]
use tokio::task::JoinSet;

use super::{Arc, CdpBrowser, CdpError, Duration, ServerResult, TrowserServer};
#[cfg(unix)]
use super::{
    Path, remove_if_present, remove_pid_file_if_current, write_pid_file,
    write_ready_file_if_requested,
};

/// How long requests in flight may still run once the daemon stops.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// How long a stop waits for a Chromium that is still starting, to close it.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest a stop takes: what a client should wait before it uses force. An idle daemon
/// stops at once; the rest is for a Chromium that starts or closes slowly.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(25);

/// The exit code of a process that `SIGTERM` ended.
const TERMINATED: i32 = 128 + 15;

/// A Chromium launch that outlives the request that asked for it.
type Launch = JoinHandle<Result<CdpBrowser, CdpError>>;

/// The daemon's way from serving to its end.
#[derive(Debug, Clone)]
pub struct Lifecycle {
    /// Whether a stop was asked for.
    stopping: Arc<watch::Sender<bool>>,
    /// The Chromium being launched, if any.
    launching: Arc<tokio::sync::Mutex<Option<Launch>>>,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            stopping: Arc::new(watch::Sender::new(false)),
            launching: Arc::default(),
        }
    }
}

impl Lifecycle {
    /// Asks the daemon to stop.
    pub fn stop(&self) {
        self.stopping.send_replace(true);
    }

    /// Waits until the daemon stops.
    pub async fn stopped(&self) {
        // (The sender lives as long as `self`.)
        let _ = self.stopping.subscribe().wait_for(|stop| *stop).await;
    }

    /// Runs `work` in a task of its own until it is done or the daemon stops.
    pub fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) -> JoinHandle<()> {
        let lifecycle = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = lifecycle.stopped() => {}
                () = work => {}
            }
        })
    }

    /// Launches Chromium with `launch`, or waits for the launch a request began and gave up
    /// on. A caller that is dropped leaves the launch behind for the next one or the stop, so
    /// no process goes unnoticed.
    pub async fn launch<F>(&self, launch: impl FnOnce() -> F + Send) -> Result<CdpBrowser, CdpError>
    where
        F: Future<Output = Result<CdpBrowser, CdpError>> + Send + 'static,
    {
        let mut launching = self.launching.lock().await;
        if *self.stopping.borrow() {
            return Err(CdpError::PageAction("the daemon is stopping".to_string()));
        }
        let launched = launching
            .get_or_insert_with(|| tokio::spawn(launch()))
            .await
            .unwrap_or_else(|error| {
                Err(CdpError::PageAction(format!("the launch failed: {error}")))
            });
        *launching = None;
        drop(launching);
        launched
    }

    /// The Chromium that was still being launched when the daemon stopped.
    async fn launched(&self) -> Option<CdpBrowser> {
        let mut launch = self.launching.lock().await.take()?;
        if let Ok(launched) = tokio::time::timeout(LAUNCH_TIMEOUT, &mut launch).await {
            return launched.ok()?.ok();
        }
        launch.abort();
        None
    }
}

/// The session file: saves in order, each whole or not at all.
#[derive(Debug, Clone, Default)]
pub struct SessionFile {
    /// Numbers the saves in the order their snapshots were taken.
    next: Arc<AtomicU64>,
    written: Arc<StdMutex<Written>>,
}

#[derive(Debug, Default)]
struct Written {
    /// The last save written.
    save: u64,
    /// Whether the file holds this daemon's session: not when it could not be read, nor after
    /// it was cleared.
    ours: bool,
}

impl SessionFile {
    /// A number for a save, taken before its snapshot.
    pub fn begin(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Writes `json` as save `save`, unless a later one is written already. (On a blocking
    /// thread, all at once: a request that is dropped halfway leaves no half-written file.)
    pub async fn write(
        &self,
        save: u64,
        path: std::path::PathBuf,
        json: Vec<u8>,
    ) -> std::io::Result<()> {
        let written = Arc::clone(&self.written);
        tokio::task::spawn_blocking(move || {
            let mut written = written.lock().unwrap_or_else(PoisonError::into_inner);
            if save < written.save {
                return Ok(());
            }
            trowser_private_files::write(&path, &json)?;
            *written = Written { save, ours: true };
            drop(written);
            Ok(())
        })
        .await
        .map_err(std::io::Error::other)?
    }

    /// Records whether the file holds this daemon's session.
    pub fn set_ours(&self, ours: bool) {
        self.written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ours = ours;
    }

    fn is_ours(&self) -> bool {
        self.written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ours
    }
}

/// The signals that stop the daemon.
#[cfg(unix)]
struct StopSignals {
    terminate: Signal,
    interrupt: Signal,
}

#[cfg(unix)]
impl StopSignals {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.interrupt.recv() => {}
        }
    }
}

#[cfg(not(unix))]
impl TrowserServer {
    /// Runs the daemon in the foreground.
    ///
    /// # Errors
    ///
    /// Returns an error: only Unix sockets are implemented so far.
    pub async fn run_foreground(&self) -> ServerResult<()> {
        Err(super::ServerError::Io(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "foreground daemon transport is only implemented for Unix sockets so far",
        )))
    }
}

/// Listens at `socket`, in place of what was there, for its owner only: whoever connects reads
/// the user's pages.
///
/// A socket gets its mode after it exists. This one gets it in a directory nobody else can
/// enter, and is moved to its place from there.
#[cfg(unix)]
fn bind_private(socket: &Path) -> std::io::Result<UnixListener> {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = socket.parent().unwrap_or_else(|| Path::new("."));
    trowser_private_files::create_dir_all(directory)?;
    let private = trowser_private_files::create_dir_in(directory)?;
    let new = private.join("s");
    // (A path that is too long for the system goes by a short one to the same place.)
    let bound = bmux_socket_path::address(&new).and_then(UnixListener::bind);
    let listener = bound.and_then(|listener| {
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&new, socket)?;
        Ok(listener)
    });
    let _ = std::fs::remove_dir_all(&private);
    listener
}

#[cfg(unix)]
impl TrowserServer {
    /// Runs the daemon in the foreground until it is asked to stop (by a client, `SIGTERM` or
    /// `SIGINT`), and cleans up. A second signal ends the process at once.
    ///
    /// Drop the async runtime with `Runtime::shutdown_timeout` afterwards: the thread of a
    /// busy page can hold up a plain drop for as long as the page likes.
    ///
    /// # Errors
    ///
    /// Returns an error if the local IPC listener cannot be created or accepts fail.
    pub async fn run_foreground(&self) -> ServerResult<()> {
        let socket_path = self.paths.server_socket_path();
        self.paths
            .claim_runtime_dir()
            .map_err(std::io::Error::other)?;
        let listener = bind_private(&socket_path)?;
        let pid_path = self.paths.daemon_pid_path();
        write_pid_file(&pid_path)?;
        let mut signals = StopSignals::new()?;
        let _ = self.restore_session_from_disk().await;
        write_ready_file_if_requested(&socket_path)?;

        let mut connections = JoinSet::new();
        let (served, signalled) = self.serve(listener, &mut signals, &mut connections).await;
        self.lifecycle.stop();
        // A stop a client asked for leaves room for one signal that asks for the same.
        let again = async {
            if !signalled {
                signals.recv().await;
            }
            signals.recv().await;
        };
        tokio::select! {
            stopped = self.finish(connections, &socket_path, &pid_path) => served.and(stopped),
            () = again => {
                // Dropping it kills it.
                if let Ok(mut browser) = self.browser.try_lock() {
                    *browser = None;
                }
                eprintln!("trowser daemon ended by a second signal");
                std::process::exit(TERMINATED);
            }
        }
    }

    /// Serves connections until the daemon is to stop; returns whether a signal asked for it.
    async fn serve(
        &self,
        listener: UnixListener,
        signals: &mut StopSignals,
        connections: &mut JoinSet<()>,
    ) -> (ServerResult<()>, bool) {
        loop {
            tokio::select! {
                () = signals.recv() => return (Ok(()), true),
                () = self.lifecycle.stopped() => return (Ok(()), false),
                Some(_) = connections.join_next() => {}
                accepted = listener.accept() => {
                    let stream = match accepted {
                        Ok((stream, _)) => stream,
                        Err(error) => return (Err(error.into()), false),
                    };
                    let server = self.clone();
                    connections.spawn(async move {
                        if let Err(error) = server.handle_stream(stream).await {
                            eprintln!("trowser daemon connection error: {error}");
                        }
                    });
                }
            }
        }
    }

    /// What a stop does once nothing new comes in.
    async fn finish(
        &self,
        mut connections: JoinSet<()>,
        socket_path: &Path,
        pid_path: &Path,
    ) -> ServerResult<()> {
        // Before anything that takes time, and again after the last requests.
        self.save_session_at_stop().await;
        let drained = tokio::time::timeout(DRAIN_TIMEOUT, async {
            while connections.join_next().await.is_some() {}
        })
        .await;
        if drained.is_err() {
            eprintln!(
                "trowser daemon stops without {} unfinished requests",
                connections.len()
            );
            connections.shutdown().await;
        }
        self.save_session_at_stop().await;
        if let Some(mut browser) = self.lifecycle.launched().await {
            let _ = browser.shutdown().await;
        }
        self.shutdown_browser().await;
        remove_if_present(socket_path).await?;
        remove_pid_file_if_current(pid_path).await
    }

    async fn save_session_at_stop(&self) {
        if self.session_file.is_ours()
            && let Err(error) = self.save_session_to_disk().await
        {
            eprintln!("trowser daemon could not save the session: {error}");
        }
    }
}
