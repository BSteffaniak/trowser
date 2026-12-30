//! `auto` tabs whose page is empty at its load: it gets a moment to render before the tab
//! moves to Chromium.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use trowser_ipc::{Request, Response, ViewportHint};

use crate::harness::{Daemon, SOON, wait_until};
use crate::settle::{ask, output, socket};

/// The Chromium of these tests is no program: it cannot show a page either. (A file, as an
/// installed browser takes the place of a missing one.)
const AUTO: &str = concat!(
    "[browser]\nbackend = \"auto\"\nbinary = \"",
    env!("CARGO_MANIFEST_DIR"),
    "/Cargo.toml\"\n"
);

/// A client-rendered site: the script renders as React's scheduler does, from a message.
const APP: &str = "<title>App</title><div id=root></div><script src=/app.js></script>";
const APP_SCRIPT: &str = "const { port1, port2 } = new MessageChannel(); let part = 0;\
    port1.onmessage = () => { if (++part < 3) { port2.postMessage(0); return; }\
    document.title = 'Rendered';\
    document.getElementById('root').innerHTML = '<p>rendered by script</p>'; };\
    port2.postMessage(0);";

const EMPTY: &str = "<title>Empty</title><div></div>";

/// Changes forever and never shows anything.
const ENDLESS: &str = "<title>Endless</title><div id=out></div><script>let n = 0;\
    setInterval(() => { document.getElementById('out').className = 'n' + ++n; }, 20);</script>";

/// As [`ENDLESS`], each time after half a second of work.
const SLOW: &str = "<title>Slow</title><div id=out></div><script>let n = 0;\
    setInterval(() => { const end = Date.now() + 500; while (Date.now() < end);\
    document.getElementById('out').className = 'n' + ++n; }, 20);</script>";

/// Has content at its load, and work that is due at once.
const FULL: &str = "<title>At load</title><p>content</p>\
    <script>setTimeout(() => { document.title = 'Waited'; }, 0);</script>";

/// A web server on this machine.
pub struct Site {
    root: String,
    asked: Arc<Mutex<BTreeMap<String, usize>>>,
}

impl Site {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(BTreeMap::new()));
        let counts = Arc::clone(&asked);
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let mut client = client.unwrap();
                let mut lines = BufReader::new(client.try_clone().unwrap()).lines();
                let Some(Ok(first)) = lines.next() else {
                    continue;
                };
                while lines
                    .next()
                    .is_some_and(|line| line.is_ok_and(|line| !line.is_empty()))
                {}
                let path = first.split(' ').nth(1).unwrap_or_default().to_string();
                let (kind, body) = match path.as_str() {
                    "/app" => ("text/html", APP),
                    "/app.js" => ("text/javascript", APP_SCRIPT),
                    "/empty" => ("text/html", EMPTY),
                    "/endless" => ("text/html", ENDLESS),
                    "/slow" => ("text/html", SLOW),
                    _ => ("text/html", FULL),
                };
                *counts.lock().unwrap().entry(path).or_insert(0) += 1;
                let _ = write!(
                    client,
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { root, asked }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}/{path}", self.root)
    }

    pub fn asked(&self, path: &str) -> usize {
        self.asked.lock().unwrap().get(path).copied().unwrap_or(0)
    }
}

pub fn open(url: String) -> Request {
    Request::Open {
        url,
        viewport: None,
        backend: None,
    }
}

pub fn navigate(url: String) -> Request {
    Request::NavigateActive {
        url,
        viewport: None,
    }
}

/// Asks the daemon for a page and returns how long that took.
pub fn shown(daemon: &Daemon, request: &Request) -> Duration {
    let started = Instant::now();
    let answer = ask(&socket(&daemon.root), request);
    assert!(
        matches!(answer, Some(Response::Opened { .. })),
        "{answer:?}"
    );
    started.elapsed()
}

/// The last line of `tabs list` and whether its tab is on Chromium.
pub fn last_tab(daemon: &Daemon) -> (String, bool) {
    let list = output(daemon, &["tabs", "list"]).0;
    let json = output(daemon, &["--json", "tabs", "list"]).0;
    let backend = json
        .lines()
        .rfind(|line| line.contains("\"backend\":"))
        .unwrap()
        .to_string();
    (
        list.lines().last().unwrap().to_string(),
        backend.contains("cdp"),
    )
}

#[test]
fn a_page_rendered_by_its_scripts_stays_native() {
    let site = Site::start();
    let daemon = Daemon::start("fbapp", AUTO);
    shown(&daemon, &open(site.url("app")));
    let (tab, chromium) = last_tab(&daemon);
    assert!(tab.contains("Rendered") && !chromium, "{tab}");
    // So does a tab that shows a page already.
    shown(&daemon, &open(site.url("full")));
    shown(&daemon, &navigate(site.url("app")));
    let (tab, chromium) = last_tab(&daemon);
    assert!(tab.contains("Rendered") && !chromium, "{tab}");
    // Each load asked for each file once.
    assert_eq!((site.asked("/app"), site.asked("/app.js")), (2, 2));
}

/// The notice of the active page, as `--json` has it.
pub fn notice(daemon: &Daemon) -> String {
    let answer = ask(
        &socket(&daemon.root),
        &Request::ActiveSnapshot {
            viewport: Some(ViewportHint::from_terminal_cells(100, 30)),
        },
    );
    let Some(Response::ActiveSnapshot { page, .. }) = answer else {
        panic!("{answer:?}");
    };
    page.notice.map_or_else(String::new, |notice| {
        assert!(notice.retry);
        format!("{}. {}", notice.title, notice.detail)
    })
}

#[test]
fn an_empty_page_is_tried_in_chromium_within_the_bound() {
    let site = Site::start();
    let daemon = Daemon::start("fbempty", AUTO);
    for path in ["empty", "endless", "slow"] {
        let took = shown(&daemon, &open(site.url(path)));
        let (tab, chromium) = last_tab(&daemon);
        // Chromium cannot show it either, so what there is stays, with a word on that.
        assert!(!tab.contains("Failed") && !chromium, "{path}: {tab}");
        let notice = notice(&daemon);
        assert!(
            notice.starts_with("This page looks empty here. Chromium could not open it: "),
            "{notice}"
        );
        // (A second, whatever its turns take; and time for a loaded machine.)
        assert!(took < Duration::from_secs(4), "{path}: {took:?}");
        assert_eq!(site.asked(&format!("/{path}")), 1);
    }
    shown(&daemon, &open(site.url("full")));
    assert_eq!(
        (last_tab(&daemon).1, notice(&daemon)),
        (false, String::new())
    );
    shown(&daemon, &navigate(site.url("endless")));
    let (tab, chromium) = last_tab(&daemon);
    assert!(tab.contains("Endless") && !chromium, "{tab}");
    assert!(notice(&daemon).contains("Chromium"));
}

#[test]
fn commands_tell_that_the_fallback_failed_and_reload_tries_again() {
    let site = Site::start();
    let daemon = Daemon::start("fbnote", AUTO);
    let (_, note) = output(&daemon, &["open", "--non-interactive", &site.url("empty")]);
    for text in ["looks empty here", "Chromium could not", "`trowser reload`"] {
        assert!(note.contains(text), "{text}: {note}");
    }
    assert_eq!(site.asked("/empty"), 1, "reading the page loads nothing");
    let (page, _) = output(&daemon, &["--json", "reload"]);
    assert!(page.contains("Chromium could not open it"), "{page}");
    assert_eq!(site.asked("/empty"), 2);
    assert!(!last_tab(&daemon).1);
}

#[test]
fn a_page_with_content_is_not_waited_for() {
    let site = Site::start();
    let daemon = Daemon::start("fbfull", AUTO);
    shown(&daemon, &open(site.url("full")));
    // Its timer is due at once: any wait would have run it.
    let (tab, chromium) = last_tab(&daemon);
    assert!(tab.contains("At load") && !chromium, "{tab}");
    shown(&daemon, &navigate(site.url("full")));
    let (tab, chromium) = last_tab(&daemon);
    assert!(tab.contains("At load") && !chromium, "{tab}");
}

/// Asks for a page that is waited for and runs `end` meanwhile; returns the refusal.
fn while_waiting(daemon: &mut Daemon, request: Request, end: impl FnOnce(&mut Daemon)) -> String {
    let socket = socket(&daemon.root);
    let waiting = std::thread::spawn(move || ask(&socket, &request));
    end(daemon);
    match waiting.join().unwrap() {
        Some(Response::Error { message }) => message,
        answer => panic!("{answer:?}"),
    }
}

#[test]
fn closing_the_tab_or_the_daemon_ends_the_wait_for_an_empty_page() {
    let site = Site::start();
    let mut daemon = Daemon::start("fbclose", AUTO);
    let refusal = while_waiting(&mut daemon, open(site.url("endless")), |daemon| {
        wait_until("the page is asked for", || site.asked("/endless") == 1);
        let list = output(daemon, &["tabs", "list"]).0;
        // (The page may be there by now; it is waited for because it is empty.)
        let is_listed = ["tab-0 Loading: http:", "tab-0 Endless http:"]
            .iter()
            .any(|line| list.contains(line));
        assert!(is_listed, "{list}");
        output(daemon, &["tabs", "close", "tab-0"]);
    });
    assert!(refusal.contains("closed while"), "{refusal}");
    assert!(
        output(&daemon, &["tabs", "list"]).0.contains("no tabs"),
        "nothing brings it back"
    );

    // A tab that shows a page already.
    shown(&daemon, &open(site.url("full")));
    let refusal = while_waiting(&mut daemon, navigate(site.url("endless")), |daemon| {
        wait_until("the page is asked for", || site.asked("/endless") == 2);
        std::thread::sleep(Duration::from_millis(200));
        output(daemon, &["tabs", "close", "tab-1"]);
    });
    assert!(refusal.contains("closed while"), "{refusal}");
    assert!(output(&daemon, &["tabs", "list"]).0.contains("no tabs"));

    let refusal = while_waiting(&mut daemon, open(site.url("endless")), |daemon| {
        wait_until("the page is asked for", || site.asked("/endless") == 3);
        std::thread::sleep(Duration::from_millis(200));
        output(daemon, &["server", "stop"]);
        assert_eq!(daemon.ended(SOON).code(), Some(0));
    });
    assert!(refusal.contains("stopping"), "{refusal}");
    assert!(daemon.saved().contains("/endless"));
}
