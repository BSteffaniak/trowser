//! Tabs whose page is still loading: listed, and closed without waiting for it.

use std::time::{Duration, Instant};

use crate::harness::{Daemon, SOON};

const CONFIG: &str = "[browser]\nbackend = \"native\"\n[resources]\nscript_turn_ms = 600000\n";

fn output(daemon: &Daemon, args: &[&str]) -> String {
    let output = daemon.run(args).unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// Closes with `close` while a page loads; it takes no time, and the client that opened the
/// page hears of it.
fn closes(daemon: &Daemon, busy: &str, close: &[&str]) {
    let client = daemon.open_busy(busy);
    let started = Instant::now();
    output(daemon, close);
    let opened = client.wait_with_output().unwrap();
    assert!(started.elapsed() < SOON);
    assert_eq!(opened.status.code(), Some(1));
    assert!(!output(daemon, &["tabs", "list"]).contains("busy.html"));
}

#[test]
fn a_loading_tab_is_listed_and_closes() {
    let mut daemon = Daemon::start("loading", CONFIG);
    let good = daemon.page("good.html", "<title>Good</title><p>fine</p>");
    let busy = daemon.page("busy.html", "<title>Busy</title><script>for (;;);</script>");
    output(&daemon, &["open", "--non-interactive", &good]);

    let mut client = daemon.open_busy(&busy);
    let list = output(&daemon, &["tabs", "list"]);
    assert!(list.contains("* tab-0 Good"), "{list}");
    assert!(list.contains("  tab-1 Loading: file:"), "{list}");
    let json = output(&daemon, &["--json", "tabs", "list"]);
    assert!(json.contains("busy.html"), "{json}");
    let switched = daemon.run(&["tabs", "switch", "tab-1"]).unwrap();
    let error = String::from_utf8(switched.stderr).unwrap();
    assert!(error.contains("still loading"), "{error}");
    let _ = client.kill();
    let _ = client.wait();
    output(&daemon, &["tabs", "close", "tab-1"]);

    closes(&daemon, &busy, &["tabs", "close", "tab-2"]);
    closes(&daemon, &busy, &["tabs", "close", "--all"]);
    assert_eq!(output(&daemon, &["tabs", "list"]).trim(), "no tabs");
    output(&daemon, &["open", "--non-interactive", &good]);

    // A tab that was loading when the daemon stopped is in the next one's session.
    let mut client = daemon.open_busy(&busy);
    daemon.signal();
    assert_eq!(daemon.ended(Duration::from_secs(10)).code(), Some(0));
    let _ = client.kill();
    let _ = client.wait();
    let saved = daemon.saved();
    assert!(
        saved.contains("busy.html") && !saved.contains("Loading"),
        "{saved}"
    );
}
