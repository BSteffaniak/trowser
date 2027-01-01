//! `server stop` stops the daemon of its own runtime directory and no other process.

use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime};

use crate::harness::{Daemon, SOON, trowser, wait_until};

/// Names the socket for [`listens_and_never_answers`].
const SOCKET: &str = "TROWSER_TEST_SOCKET";

fn answers(daemon: &Daemon) -> bool {
    daemon
        .run(&["status"])
        .is_some_and(|out| out.status.success())
}

/// Runs `server stop` in `root` and returns what it says.
fn stop(root: &Path) -> String {
    let output = trowser(root).args(["server", "stop"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8([output.stdout, output.stderr].concat()).unwrap()
}

/// A process of the test's own that is no daemon, killed when dropped.
struct Other(Child);

impl Other {
    fn runs(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
}

impl Drop for Other {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_daemon_of_another_runtime_survives() {
    let other = Daemon::start("other", "");
    // A place where no daemon runs, with nothing at all and with what a killed one left: its
    // number has gone to the other daemon since.
    let root = other.root.join("none");
    let runtime = root.join("run/default");
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::write(root.join("config.toml"), "").unwrap();
    let pid_file = runtime.join("daemon.pid");
    for leftover in [false, true] {
        if leftover {
            std::fs::write(&pid_file, other.process.id().to_string()).unwrap();
            std::fs::File::options()
                .append(true)
                .open(&pid_file)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(3600))
                .unwrap();
            drop(UnixListener::bind(runtime.join("trowser.sock")).unwrap());
        }
        let said = stop(&root);
        assert!(said.contains("not running in"), "{said}");
        assert!(said.contains("TROWSER_RUNTIME_DIR"), "{said}");
        assert!(answers(&other), "leftover: {leftover}");
        assert!(!pid_file.exists());
    }
    // Nor one of the same directory with another name.
    let output = other
        .command()
        .args(["--runtime", "second", "server", "stop"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(answers(&other));
}

#[test]
fn a_process_that_is_no_daemon_survives() {
    let root = std::env::temp_dir().join(format!("trw-nodaemon-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("run/default")).unwrap();
    std::fs::write(root.join("config.toml"), "").unwrap();
    let mut other = Other(Command::new("sleep").arg("60").spawn().unwrap());
    std::fs::write(
        root.join("run/default/daemon.pid"),
        other.0.id().to_string(),
    )
    .unwrap();
    let said = stop(&root);
    let survived = other.runs();
    std::fs::remove_dir_all(&root).unwrap();
    assert!(said.contains("not running in") && survived, "{said}");
}

#[test]
fn its_own_daemon_stops_without_its_socket_or_its_pid_file() {
    for (name, missing) in [("nosock", "trowser.sock"), ("nopid", "daemon.pid")] {
        let mut daemon = Daemon::start(name, "");
        std::fs::remove_file(daemon.root.join("run/default").join(missing)).unwrap();
        let said = stop(&daemon.root);
        assert!(said.contains("daemon stopped"), "{missing}: {said}");
        daemon.ended(SOON);
    }
}

/// Not a test of its own: the process of [`one_that_does_not_answer_is_found_by_its_socket`].
#[test]
#[ignore = "started by another test"]
fn listens_and_never_answers() {
    let Some(socket) = std::env::var_os(SOCKET) else {
        return;
    };
    for client in UnixListener::bind(socket).unwrap().incoming() {
        drop(client);
    }
}

#[test]
fn one_that_does_not_answer_is_found_by_its_socket() {
    let root = std::env::temp_dir().join(format!("trw-mute-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("run/default")).unwrap();
    std::fs::write(root.join("config.toml"), "").unwrap();
    let socket = root.join("run/default/trowser.sock");
    let mut mute = Other(
        Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "own::listens_and_never_answers"])
            .env(SOCKET, &socket)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // (The file is there a moment before anybody listens at it.)
    wait_until("the process listens", || {
        UnixStream::connect(&socket).is_ok()
    });
    let said = stop(&root);
    let survived = mute.runs();
    std::fs::remove_dir_all(&root).unwrap();
    assert!(said.contains("daemon stopped") && !survived, "{said}");
}

/// The system takes about a hundred bytes for the path of a socket.
#[test]
fn a_runtime_directory_may_have_a_long_path() {
    let root = std::env::temp_dir().join(format!("trw-long-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let runtime = root.join("a-rather-long-name".repeat(8));
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::write(root.join("config.toml"), "").unwrap();
    for (action, says) in [
        ("start", "daemon started"),
        ("status", "trowser"),
        ("stop", "daemon stopped"),
    ] {
        let output = trowser(&root)
            .env("TROWSER_RUNTIME_DIR", &runtime)
            .args(["server", action])
            .output()
            .unwrap();
        let said = [&output.stdout[..], &output.stderr[..]].concat();
        let said = String::from_utf8_lossy(&said);
        assert!(output.status.success() && said.contains(says), "{output:?}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}
