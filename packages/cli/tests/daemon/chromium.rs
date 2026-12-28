//! Tabs on a real Chromium, with a temporary profile. These tests run with `TROWSER_CHROMIUM=1`
//! and an installed Chromium, and pass without a look otherwise.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::path::Path;
use std::time::{Duration, Instant};

use trowser_ipc::{Request, Response, SettleState};
use trowser_session_models::TabId;

use crate::harness::{Daemon, SOON};
use crate::settle::{ask, output, socket};

const CHROMIUM: &str = "[browser]\nbackend = \"cdp\"\nprofile = \"temporary\"\n";

/// A daemon that is asked to stop when dropped, as a user would stop it.
struct Browser(Daemon);

impl Browser {
    fn start(name: &str) -> Self {
        Self(Daemon::start(name, CHROMIUM))
    }
}

/// The browsers `daemon` started, by their parent: they have another one once it is gone.
fn browsers(daemon: &Daemon) -> Vec<String> {
    std::process::Command::new("ps")
        .args(["-o", "pid=", "--ppid", &daemon.process.id().to_string()])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// Whether the process `pid` runs. (One that ended may still wait for its new parent.)
fn runs(pid: &str) -> bool {
    std::fs::read_to_string(Path::new("/proc").join(pid).join("stat"))
        .is_ok_and(|stat| !stat.contains(") Z "))
}

impl std::ops::Deref for Browser {
    type Target = Daemon;

    fn deref(&self) -> &Daemon {
        &self.0
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let children = browsers(&self.0);
        self.0.signal();
        let deadline = Instant::now() + SOON + SOON;
        while Instant::now() < deadline && matches!(self.0.process.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let left: Vec<_> = children.iter().filter(|pid| runs(pid)).collect();
        if !std::thread::panicking() {
            assert!(!children.is_empty(), "a browser ran");
            assert!(left.is_empty(), "browsers left: {left:?}");
        }
    }
}

fn enabled() -> bool {
    let enabled = std::env::var_os("TROWSER_CHROMIUM").is_some_and(|value| value == "1");
    if !enabled {
        eprintln!("skipped: set TROWSER_CHROMIUM=1 to run it");
    }
    enabled
}

/// Serves `pages` (name and script; `None`: a page without one), each showing "early" until its
/// script calls `show(text)`, and "late" at `/wait/<ms>` after that time. Returns its address.
fn site(pages: &'static [(&'static str, Option<&'static str>)]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.unwrap();
            std::thread::spawn(move || {
                let mut lines = BufReader::new(client.try_clone().unwrap()).lines();
                let Some(Ok(first)) = lines.next() else {
                    return;
                };
                while lines
                    .next()
                    .is_some_and(|line| line.is_ok_and(|line| !line.is_empty()))
                {}
                let path = first.split(' ').nth(1).unwrap_or_default();
                let body = if let Some(ms) = path.strip_prefix("/wait/") {
                    std::thread::sleep(Duration::from_millis(ms.parse().unwrap()));
                    "late".to_string()
                } else {
                    let page = pages.iter().find(|(name, _)| path[1..] == **name);
                    let script = page.and_then(|(_, script)| *script).map(|script| {
                        format!(
                            "<script>const show = (text) => {{ \
                             document.getElementById('out').textContent = text; }};{script}</script>"
                        )
                    });
                    format!(
                        "<!doctype html><title>x</title><p id=out>early</p>{}",
                        script.unwrap_or_default()
                    )
                };
                let _ = write!(
                    client,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    root
}

/// What `open --non-interactive` prints and notes, and how long it takes.
fn read(daemon: &Daemon, url: &str) -> (String, String, Duration) {
    let started = Instant::now();
    let (text, note) = output(daemon, &["open", "--non-interactive", url]);
    (text, note, started.elapsed())
}

fn settle(daemon: &Daemon, tab: usize, max_wait_ms: u32) -> (SettleState, u32) {
    let request = Request::Settle {
        tab_id: Some(TabId::new(format!("tab-{tab}"))),
        max_wait_ms,
    };
    match ask(&socket(&daemon.root), &request) {
        Some(Response::Settled { state, waited_ms }) => (state, waited_ms),
        answer => panic!("{answer:?}"),
    }
}

#[test]
fn what_a_page_renders_after_its_load_is_read() {
    if !enabled() {
        return;
    }
    let root = site(&[
        ("t50", Some("setTimeout(() => show('late'), 50);")),
        (
            "chain",
            Some("setTimeout(() => setTimeout(() => show('late'), 60), 60);"),
        ),
        (
            "frames",
            Some("requestAnimationFrame(() => requestAnimationFrame(() => show('late')));"),
        ),
        // 200 and 800 ms after the load, by work due sooner.
        (
            "t200",
            Some("setTimeout(() => { show('1'); setTimeout(() => show('late'), 100); }, 80);"),
        ),
        (
            "t800",
            Some(
                "let n = 0; const step = () => { show('step'); if (++n < 10) \
                 setTimeout(step, 80); else show('late'); }; setTimeout(step, 80);",
            ),
        ),
        (
            "fetch",
            Some("fetch('/wait/300').then((answer) => answer.text()).then(show);"),
        ),
        // Longer than the bound for the page's own work.
        (
            "slow",
            Some(
                "setTimeout(() => fetch('/wait/1500').then((answer) => answer.text())\
                 .then(show), 20);",
            ),
        ),
        (
            "shadow",
            Some(
                "const root = document.body.appendChild(document.createElement('div'))\
                 .attachShadow({ mode: 'open' }); let n = 0; const step = () => {\
                 root.innerHTML = '<p>step</p>'; if (++n < 6) setTimeout(step, 70);\
                 else root.innerHTML = '<p>late</p>'; }; setTimeout(step, 70);",
            ),
        ),
        (
            "moves",
            Some("setTimeout(() => { location.href = '/t50'; }, 30);"),
        ),
    ]);
    let daemon = Browser::start("crlate");
    for page in [
        "t50", "chain", "frames", "t200", "t800", "fetch", "slow", "shadow", "moves",
    ] {
        let (text, note, _) = read(&daemon, &format!("{root}/{page}"));
        assert!(text.contains("late"), "{page}: {text}");
        assert_eq!(note, "", "{page}");
    }
}

#[test]
fn a_page_is_waited_for_within_the_bounds() {
    if !enabled() {
        return;
    }
    let root = site(&[
        ("static", None),
        ("quiet", Some("show('done');")),
        ("far", Some("setTimeout(() => show('late'), 60000);")),
        (
            "endless",
            Some("let n = 0; setInterval(() => show('tick ' + ++n), 20);"),
        ),
        ("poll", Some("setInterval(() => {}, 20);")),
        (
            "hangs",
            Some("setTimeout(() => fetch('/wait/60000').then(() => show('late')), 20);"),
        ),
        (
            "busy",
            // (After the page was read at its load.)
            Some("setTimeout(() => { show('busy'); for (;;); }, 90);"),
        ),
    ]);
    let daemon = Browser::start("crbound");
    // (The first page waits for the browser to start.)
    read(&daemon, &format!("{root}/static"));
    let cases = [
        // Asked again, a page that did nothing since is settled at once, whatever it is.
        ("static", SettleState::Settled, "early", 1),
        ("quiet", SettleState::Settled, "done", 1),
        ("far", SettleState::Settled, "early", 1),
        ("poll", SettleState::Settled, "early", 1),
        ("endless", SettleState::Running, "tick", 3),
        ("hangs", SettleState::Running, "early", 12),
        ("busy", SettleState::Running, "early", 12),
    ];
    for (index, (page, state, shown, at_most)) in cases.into_iter().enumerate() {
        let (text, note, took) = read(&daemon, &format!("{root}/{page}"));
        eprintln!("{page}: {took:?}");
        assert!(text.contains(shown), "{page}: {text}");
        let runs = state == SettleState::Running;
        assert_eq!(note.contains("keeps changing"), runs, "{page}: {note}");
        // (With time for a loaded machine.)
        assert!(took < Duration::from_secs(at_most + 1), "{page}: {took:?}");
        if page == "static" || page == "far" {
            let (state, waited_ms) = settle(&daemon, index + 1, 9000);
            assert_eq!(state, SettleState::Settled, "{page}");
            assert!(waited_ms < 60, "{page}: {waited_ms} ms");
        }
    }
}

#[test]
fn others_are_served_while_a_page_settles() {
    if !enabled() {
        return;
    }
    let root = site(&[
        (
            "endless",
            Some("let n = 0; setInterval(() => show('tick ' + ++n), 20);"),
        ),
        ("static", None),
    ]);
    let daemon = Browser::start("crothers");
    read(&daemon, &format!("{root}/endless"));
    std::thread::scope(|scope| {
        let settling = scope.spawn(|| (settle(&daemon, 0, 3000), Instant::now()));
        std::thread::sleep(Duration::from_millis(300));
        let (text, _, _) = read(&daemon, &format!("{root}/static"));
        assert!(text.contains("early"), "{text}");
        let served = Instant::now();
        let ((state, waited_ms), settled) = settling.join().unwrap();
        assert!(served < settled, "the other page waited");
        // In the background since then, it runs on all the same.
        assert_eq!(state, SettleState::Running);
        assert!(waited_ms > 2500, "{waited_ms}");
    });
    // Closing a tab ends the wait for it.
    let closed = std::thread::scope(|scope| {
        let request = Request::Settle {
            tab_id: Some(TabId::new("tab-0")),
            max_wait_ms: 9000,
        };
        let socket = socket(&daemon.root);
        let settling = scope.spawn(move || ask(&socket, &request));
        output(&daemon, &["tabs", "switch", "tab-0"]);
        std::thread::sleep(Duration::from_millis(200));
        output(&daemon, &["tabs", "close", "tab-0"]);
        settling.join().unwrap()
    });
    assert!(
        matches!(&closed, Some(Response::Error { message }) if message.contains("closed")),
        "{closed:?}"
    );
}

#[test]
fn commands_that_load_a_page_wait_for_it_as_open_does() {
    if !enabled() {
        return;
    }
    let root = site(&[
        (
            "one",
            Some(
                "setTimeout(() => { document.getElementById('out').innerHTML = \
                 '<a href=/two>late one</a>'; }, 50);",
            ),
        ),
        ("two", Some("setTimeout(() => show('late two'), 50);")),
    ]);
    let daemon = Browser::start("crloads");
    let one = read(&daemon, &format!("{root}/one")).0;
    assert!(one.contains("late one"), "{one}");
    for (command, shown) in [
        (&["follow", "1"][..], "late two"),
        (&["back"], "late one"),
        (&["forward"], "late two"),
        (&["reload"], "late two"),
    ] {
        let (text, note) = output(&daemon, command);
        assert!(text.contains(shown), "{command:?}: {text}");
        assert_eq!(note, "", "{command:?}");
    }
}

#[test]
fn clicks_and_input_wait_for_what_they_set_off() {
    if !enabled() {
        return;
    }
    // Each page has one control; what it sets off comes 50 ms or more later.
    let root = site(&[
        (
            "click",
            Some(
                "const button = document.body.appendChild(document.createElement('button'));\
                 button.textContent = 'Go'; button.onclick = () => { show('soon');\
                 setTimeout(() => show('late click'), 60); };",
            ),
        ),
        (
            "asks",
            Some(
                "const button = document.body.appendChild(document.createElement('button'));\
                 button.textContent = 'Go'; button.onclick = () =>\
                 fetch('/wait/400').then((answer) => answer.text())\
                 .then((text) => show(text + ' answer'));",
            ),
        ),
        (
            "input",
            Some(
                "const field = document.body.appendChild(document.createElement('input'));\
                 field.oninput = () => setTimeout(() => show('late ' + field.value), 60);",
            ),
        ),
        // Scripts that go to another page, at once and later, which renders late itself.
        (
            "goes",
            Some(
                "const button = document.body.appendChild(document.createElement('button'));\
                 button.textContent = 'Go'; button.onclick = () => { location.href = '/two'; };",
            ),
        ),
        (
            "goes-later",
            Some(
                "const button = document.body.appendChild(document.createElement('button'));\
                 button.textContent = 'Go'; button.onclick = () =>\
                 setTimeout(() => { location.href = '/two'; }, 60);",
            ),
        ),
        ("two", Some("setTimeout(() => show('late two'), 50);")),
    ]);
    let daemon = Browser::start("crclick");
    for (page, command, shown) in [
        ("click", &["click", "1"][..], "late click"),
        ("asks", &["click", "1"], "late answer"),
        ("input", &["input", "1", "typed"], "late typed"),
        ("goes", &["click", "1"], "late two"),
        ("goes-later", &["click", "1"], "late two"),
    ] {
        let (text, _, _) = read(&daemon, &format!("{root}/{page}"));
        assert!(text.contains("early"), "{page}: {text}");
        let (text, note) = output(&daemon, command);
        assert!(text.contains(shown), "{page}: {text}");
        assert_eq!(note, "", "{page}");
    }
}

#[test]
fn a_page_that_waits_for_a_request_is_read_meanwhile() {
    if !enabled() {
        return;
    }
    let root = site(&[(
        "hangs",
        Some("fetch('/wait/60000'); setTimeout(() => show('late'), 80);"),
    )]);
    let daemon = Browser::start("crmean");
    let socket = socket(&daemon.root);
    let url = format!("{root}/hangs");
    let opened = ask(
        &socket,
        &Request::Open {
            url,
            viewport: None,
            backend: None,
        },
    );
    let Some(Response::Opened { tab_id }) = opened else {
        panic!("{opened:?}");
    };
    let request = Request::Settle {
        tab_id: Some(tab_id.clone()),
        max_wait_ms: 1000,
    };
    std::thread::scope(|scope| {
        let settling = scope.spawn(|| ask(&socket, &request));
        std::thread::sleep(Duration::from_secs(3));
        let snapshot = ask(
            &socket,
            &Request::Snapshot {
                tab_id: tab_id.clone(),
                viewport: None,
            },
        );
        assert!(!settling.is_finished());
        assert!(format!("{snapshot:?}").contains("late"), "{snapshot:?}");
        settling.join().unwrap();
    });
}

/// The console of a Chromium tab has what its pages log, also while it idles.
#[test]
fn the_console_shows_what_a_page_logs() {
    if !enabled() {
        return;
    }
    let root = site(&[(
        "logs",
        Some(
            "console.log('%cone', 'color: red', {a: 1}); console.warn('two\\nI three'); \
             setTimeout(() => console.debug('later'), 2500); missing();",
        ),
    )]);
    let daemon = Browser::start("crconsole");
    read(&daemon, &format!("{root}/logs"));
    std::thread::sleep(Duration::from_secs(4));
    let (text, _) = output(&daemon, &["console"]);
    let parts = [
        &format!("> {root}/logs"),
        "I one {a: 1}",
        "W two\n  | I three",
        "E Uncaught ReferenceError: missing is not defined",
        "D later",
    ];
    let mut rest = text.as_str();
    for part in parts {
        let at = rest.find(part).unwrap_or_else(|| panic!("{part}: {text}"));
        rest = &rest[at + part.len()..];
    }
    output(&daemon, &["console", "--clear"]);
    assert_eq!(output(&daemon, &["console"]).0, "");
}

#[cfg(target_os = "linux")]
#[test]
fn a_browser_ends_with_a_daemon_that_is_killed() {
    if !enabled() {
        return;
    }
    let root = site(&[
        ("static", None),
        (
            "busy",
            Some("setTimeout(() => { show('busy'); for (;;); }, 90);"),
        ),
    ]);
    let mut daemon = Daemon::start("crkill", CHROMIUM);
    read(&daemon, &format!("{root}/static"));
    // (The threads of the async runtime come and go; the browser does not go with them.)
    std::thread::sleep(Duration::from_secs(12));
    read(&daemon, &format!("{root}/busy"));
    let left = browsers(&daemon);
    assert_eq!(left.len(), 1, "{left:?}");
    daemon.process.kill().unwrap();
    daemon.process.wait().unwrap();
    let deadline = Instant::now() + SOON;
    while left.iter().any(|pid| runs(pid)) {
        if Instant::now() > deadline {
            let _ = std::process::Command::new("kill")
                .arg("-KILL")
                .args(&left)
                .status();
            panic!("the browser outlived its daemon: {left:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
