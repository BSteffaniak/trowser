//! A daemon of the test's own.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// How long a stop may take on a loaded machine when nothing has to be waited for but the
/// daemon's own bounds.
pub const SOON: Duration = Duration::from_secs(10);

/// A daemon of its own in a temporary directory, killed when dropped.
pub struct Daemon {
    pub root: PathBuf,
    pub process: Child,
}

impl Daemon {
    pub fn start(name: &str, config: &str) -> Self {
        // (Short: a socket's path has little room.)
        let root = std::env::temp_dir().join(format!("trw-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("config.toml"), config).unwrap();
        let process = trowser(&root)
            .args(["server", "start", "--foreground"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Self { root, process };
        wait_until("the daemon answers", || {
            daemon
                .run(&["status"])
                .is_some_and(|out| out.status.success())
        });
        daemon
    }

    pub fn command(&self) -> Command {
        trowser(&self.root)
    }

    /// Runs a command that does not start a daemon of its own.
    pub fn run(&self, args: &[&str]) -> Option<std::process::Output> {
        self.command().args(args).output().ok()
    }

    pub fn page(&self, name: &str, html: &str) -> String {
        let path = self.root.join(name);
        std::fs::write(&path, html).unwrap();
        path.to_str().unwrap().to_string()
    }

    /// Opens `page` in a client that keeps waiting for it, and gives the page time to get busy.
    pub fn open_busy(&self, page: &str) -> Child {
        let mut client = self
            .command()
            .args(["open", "--non-interactive", page])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_secs(2));
        assert!(client.try_wait().unwrap().is_none(), "the page is busy");
        client
    }

    pub fn signal(&self) {
        let pid = self.process.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .unwrap()
                .success()
        );
    }

    pub fn ended(&mut self, within: Duration) -> ExitStatus {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "the daemon still runs after {within:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn left_nothing(&self) {
        let left = files_below(&self.root.join("run"));
        assert!(
            !left
                .iter()
                .any(|name| name.ends_with(".sock") || name.ends_with(".pid")),
            "{left:?}"
        );
    }

    /// The URLs in the saved session.
    pub fn saved(&self) -> String {
        let state = self.root.join("state");
        let file = files_below(&state)
            .into_iter()
            .find(|name| name.ends_with("session.json"))
            .expect("a session file");
        std::fs::read_to_string(file).unwrap()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub fn trowser(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_trowser"));
    command
        .env("TROWSER_CONFIG", root.join("config.toml"))
        .env("TROWSER_CONFIG_DIR", root)
        .env("TROWSER_RUNTIME_DIR", root.join("run"))
        .env("TROWSER_DATA_DIR", root.join("data"))
        .env("TROWSER_STATE_DIR", root.join("state"))
        .env("TROWSER_LOG_DIR", root.join("log"))
        .env_remove("TROWSER_RUNTIME_NAME")
        .stdin(Stdio::null());
    command
}

pub fn files_below(directory: &Path) -> Vec<String> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(files_below(&path));
        } else {
            files.push(path.to_str().unwrap().to_string());
        }
    }
    files
}

pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}
