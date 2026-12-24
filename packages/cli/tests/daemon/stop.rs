//! Stopping the daemon: by `server stop` and by signals, idle, with a page that keeps its
//! thread busy, and with a Chromium to clean up.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::harness::{Daemon, SOON, wait_until};

/// Ways to stop a daemon that must end well within `within`.
trait Stop {
    fn stop(&mut self, within: Duration);
    fn terminate(&mut self, within: Duration);
}

impl Stop for Daemon {
    /// `server stop` and the daemon's end: both in time, both well.
    fn stop(&mut self, within: Duration) {
        let started = Instant::now();
        let mut stop = self
            .command()
            .args(["server", "stop"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        assert_eq!(self.ended(within).code(), Some(0));
        // (It waits for the process, which has just gone.)
        wait_until("`server stop` returns", || {
            stop.try_wait().unwrap().is_some()
        });
        assert!(stop.wait().unwrap().success());
        assert!(started.elapsed() < within + SOON);
        self.left_nothing();
    }

    fn terminate(&mut self, within: Duration) {
        self.signal();
        assert_eq!(self.ended(within).code(), Some(0));
        self.left_nothing();
    }
}

const NATIVE: &str = "[browser]\nbackend = \"native\"\n";

#[test]
fn an_idle_daemon_stops_at_once_and_well() {
    Daemon::start("idle", NATIVE).stop(SOON);
    Daemon::start("term", NATIVE).terminate(SOON);
}

/// Pages whose thread does not come back for a long time.
#[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
mod busy {
    use super::Stop as _;
    use crate::harness::{Daemon, SOON};
    use std::time::Duration;

    const CONFIG: &str = "[browser]\nbackend = \"native\"\n[resources]\nscript_turn_ms = 600000\n";

    /// A script that never ends.
    const SCRIPT: &str = "<p>busy</p><script>for (;;);</script>";

    /// A host call that takes long: styles for a deep tree, every rule climbing all of it.
    fn host_call() -> String {
        let rules = ":nth-child(9) div { color: red }\n".repeat(500);
        format!(
            "<style>{rules}</style><div id=host></div><script>\
             let at = document.getElementById('host');\
             for (let i = 0; i < 8000; i++) at = at.appendChild(document.createElement('div'));\
             getComputedStyle(at).color; document.body.offsetWidth</script>"
        )
    }

    fn stops_and_saves(name: &str, html: &str, stop: impl FnOnce(&mut Daemon)) {
        let mut daemon = Daemon::start(name, CONFIG);
        let good = daemon.page("good.html", "<title>Good</title><p>fine</p>");
        let opened = daemon.run(&["open", "--non-interactive", &good]).unwrap();
        assert!(opened.status.success());
        let busy = daemon.page("busy.html", html);
        let mut client = daemon.open_busy(&busy);
        stop(&mut daemon);
        // (Its client only knows that the connection is gone.)
        let _ = client.kill();
        let _ = client.wait();
        assert!(daemon.saved().contains("good.html"));
    }

    #[test]
    fn a_busy_script_does_not_hold_up_the_stop() {
        stops_and_saves("script", SCRIPT, |daemon| daemon.stop(SOON));
        stops_and_saves("scriptterm", SCRIPT, |daemon| daemon.terminate(SOON));
    }

    #[test]
    fn a_busy_host_call_does_not_hold_up_the_stop() {
        let page = host_call();
        stops_and_saves("host", &page, |daemon| daemon.stop(SOON));
        stops_and_saves("hostterm", &page, |daemon| daemon.terminate(SOON));
    }

    /// The state is saved before the wait that the second signal cuts short.
    #[test]
    fn a_second_signal_ends_the_process_at_once() {
        stops_and_saves("twice", SCRIPT, |daemon| {
            daemon.signal();
            std::thread::sleep(Duration::from_millis(300));
            daemon.signal();
            assert_eq!(daemon.ended(Duration::from_secs(5)).code(), Some(143));
        });
    }
}

/// A stand-in for Chromium: writes its process id, then `body`, then stays.
fn fake_chromium(directory: &Path, body: &str) -> PathBuf {
    let browser = directory.join("fake-chromium");
    // Another process writes it: a child some other test starts while this one has the file
    // open for writing would keep it open, and running it would fail (`ETXTBSY`).
    let written = Command::new("sh")
        .args(["-c", "printf '%s' \"$1\" > \"$0\""])
        .arg(&browser)
        .arg(format!(
            "#!/bin/sh\nfor arg; do case $arg in --user-data-dir=*) dir=${{arg#*=}};; esac; done\n\
             echo $$ > '{}/browser.pid'\n{body}\nexec sleep 600\n",
            directory.display()
        ))
        .status()
        .unwrap();
    assert!(written.success());
    std::fs::set_permissions(&browser, std::fs::Permissions::from_mode(0o755)).unwrap();
    browser
}

/// Stops a daemon whose Chromium runs `body`, and checks that the browser went with it.
fn chromium_goes(name: &str, body: &str, opened: bool, stop: impl FnOnce(&mut Daemon)) {
    let directory = std::env::temp_dir().join(format!("trwb-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let browser = fake_chromium(&directory, body);
    let config =
        format!("[browser]\nbackend = \"cdp\"\nprofile = \"temporary\"\nbinary = {browser:?}\n");
    let mut daemon = Daemon::start(name, &config);
    let mut client = daemon
        .command()
        .args(["open", "--non-interactive", "about:blank"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid_file = directory.join("browser.pid");
    let read_pid = || {
        std::fs::read_to_string(&pid_file)
            .ok()
            .filter(|pid| pid.ends_with('\n'))
    };
    wait_until("the browser runs", || read_pid().is_some());
    if opened {
        wait_until("the page opens", || client.try_wait().unwrap().is_some());
    }
    let pid = read_pid().unwrap().trim().to_string();
    let runs = || {
        Command::new("kill")
            .args(["-0", &pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    assert!(runs());
    stop(&mut daemon);
    let left = runs();
    if left {
        let _ = Command::new("kill").args(["-KILL", &pid]).status();
    }
    let _ = client.kill();
    let _ = client.wait();
    let _ = std::fs::remove_dir_all(&directory);
    assert!(!left, "the browser is gone and reaped when the daemon ends");
}

/// A browser that runs, cannot be asked to close, and has to be killed.
#[test]
fn a_running_chromium_goes_with_the_daemon() {
    // Answers what the launch asks for, and nothing else.
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in server.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            let _ = reader.read_line(&mut request);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                line.clear();
            }
            let body = "{\"webSocketDebuggerUrl\":\"ws://127.0.0.1:1/\"}";
            let status = if request.contains("/json/version") {
                "200 OK"
            } else {
                "404 Not Found"
            };
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let body = format!("printf '{port}\\n/x' > \"$dir/DevToolsActivePort\"");
    let limit = SOON + Duration::from_secs(10);
    chromium_goes("run", &body, true, |daemon| daemon.stop(limit));
    chromium_goes("runterm", &body, true, |daemon| daemon.terminate(limit));
}

/// A browser that is still starting when the daemon stops.
#[test]
fn a_starting_chromium_goes_with_the_daemon() {
    let limit = SOON + Duration::from_secs(15);
    chromium_goes("start", ":", false, |daemon| daemon.terminate(limit));
}
