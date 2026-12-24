//! A Chromium that holds its requests back, as with a locked keyring.

use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio_tungstenite::tungstenite::{self, Message};
use trowser_ipc::{BackendPreference, Request, Response, ViewportHint};
use trowser_render::{Block, BlockId, BlockKind};

use crate::fallback::{Site, last_tab, navigate, notice, open, shown};
use crate::harness::Daemon;
use crate::settle::{ask, output, socket};

/// A `DevTools` server in place of Chromium's, for the script that stands in for the program.
struct Chromium {
    port: u16,
    /// Whether requests are held back.
    locked: Arc<AtomicBool>,
    navigations: Arc<AtomicUsize>,
}

impl Chromium {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let locked = Arc::new(AtomicBool::new(true));
        let navigations = Arc::new(AtomicUsize::new(0));
        let (state, count) = (Arc::clone(&locked), Arc::clone(&navigations));
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let (state, count) = (Arc::clone(&state), Arc::clone(&count));
                std::thread::spawn(move || serve(client.unwrap(), port, &state, &count));
            }
        });
        Self {
            port,
            locked,
            navigations,
        }
    }

    /// Writes the program: it says where the server is and notes its launch.
    fn install(&self, directory: &Path) {
        let program = directory.join("chromium");
        let script = format!(
            "#!/bin/sh\necho launched >> '{}'\nfor arg; do case $arg in --user-data-dir=*) \
             printf '{}\\n/devtools/browser/%s' $$ > \"${{arg#*=}}/DevToolsActivePort\";; esac; done\n\
             exec sleep 60\n",
            directory.join("launches").display(),
            self.port
        );
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn launches(daemon: &Daemon) -> usize {
    std::fs::read_to_string(daemon.root.join("launches"))
        .unwrap_or_default()
        .lines()
        .count()
}

fn serve(mut client: TcpStream, port: u16, locked: &AtomicBool, navigations: &AtomicUsize) {
    use std::io::{Read as _, Write as _};
    let mut start = [0; 2048];
    let len = client.peek(&mut start).unwrap_or(0);
    let head = String::from_utf8_lossy(&start[..len]).to_ascii_lowercase();
    if !head.contains("upgrade: websocket") {
        let _ = client.read(&mut start);
        let body = format!(
            "{{\"id\":\"page\",\"webSocketDebuggerUrl\":\"ws://127.0.0.1:{port}/devtools\"}}"
        );
        let _ = write!(
            client,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        );
        return;
    }
    let mut socket = tungstenite::accept(client).unwrap();
    while let Ok(message) = socket.read() {
        let Message::Text(text) = message else {
            continue;
        };
        let question: serde_json::Value = serde_json::from_str(&text).unwrap();
        let method = question["method"].as_str().unwrap();
        let navigation = method == "Page.navigate";
        if navigation {
            navigations.fetch_add(1, Ordering::SeqCst);
        }
        if locked.load(Ordering::SeqCst) && (navigation || method == "Network.getCookies") {
            continue;
        }
        let page = serde_json::json!({
            "url": "http://site.test/",
            "title": "By Chromium",
            "blocks": [Block::new(BlockId(0), BlockKind::paragraph("shown by Chromium"))],
        });
        let answer = serde_json::json!({
            "id": question["id"],
            "result": { "result": { "value": page.to_string() } },
        });
        let _ = socket.send(Message::Text(answer.to_string().into()));
        if navigation {
            let event = serde_json::json!({ "method": "Page.loadEventFired" });
            let _ = socket.send(Message::Text(event.to_string().into()));
        }
    }
}

fn start(name: &str, chromium: &Chromium) -> Daemon {
    // (Where the daemon's directory will be.)
    let root = std::env::temp_dir().join(format!("trw-{name}-{}", std::process::id()));
    let config = format!(
        "[browser]\nbackend = \"auto\"\nbinary = \"{}/chromium\"\n",
        root.display()
    );
    let daemon = Daemon::start(name, &config);
    // A profile from before: it needs the keyring.
    let profile = daemon.root.join("data/profiles/default");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("Local State"), "{}").unwrap();
    chromium.install(&daemon.root);
    daemon
}

#[test]
fn a_stuck_chromium_is_remembered_until_the_user_tries_again() {
    let site = Site::start();
    let chromium = Chromium::start();
    let daemon = start("stuck", &chromium);

    let took = shown(&daemon, &open(site.url("empty")));
    assert!(took < Duration::from_secs(12), "{took:?}");
    let first = notice(&daemon);
    for advice in ["keyring may be locked", "Unlock it", "a temporary profile"] {
        assert!(first.contains(advice), "{first}");
    }
    assert!(!last_tab(&daemon).1);
    assert_eq!(
        (
            launches(&daemon),
            chromium.navigations.load(Ordering::SeqCst)
        ),
        (1, 1)
    );

    // Other pages do not wait for it again, whether it could work by now or not.
    chromium.locked.store(false, Ordering::SeqCst);
    shown(&daemon, &navigate(site.url("empty")));
    assert!(notice(&daemon).contains("keyring may be locked"));
    assert_eq!(
        (
            launches(&daemon),
            chromium.navigations.load(Ordering::SeqCst)
        ),
        (1, 1)
    );

    // Asked to, a new one is tried; the daemon goes on.
    output(&daemon, &["reload"]);
    assert_eq!(notice(&daemon), "");
    let (tab, on_chromium) = last_tab(&daemon);
    assert!(tab.contains("By Chromium") && on_chromium, "{tab}");
    assert_eq!(
        (
            launches(&daemon),
            chromium.navigations.load(Ordering::SeqCst)
        ),
        (2, 2)
    );
    // It works, so pages move there by themselves again.
    shown(&daemon, &open(site.url("empty")));
    assert!(last_tab(&daemon).1);
    assert_eq!(launches(&daemon), 2);
}

#[test]
fn a_failed_page_is_not_loaded_again_to_be_shown() {
    let chromium = Chromium::start();
    let daemon = start("once", &chromium);
    let started = Instant::now();
    let opened = ask(
        &socket(&daemon.root),
        &Request::Open {
            url: "http://site.test/".to_string(),
            viewport: None,
            backend: Some(BackendPreference::Cdp),
        },
    );
    let Some(Response::Opened { tab_id }) = opened else {
        panic!("{opened:?}");
    };
    // As the terminal client does, and does again at each resize.
    for columns in [100, 90, 80] {
        let answer = ask(
            &socket(&daemon.root),
            &Request::Snapshot {
                tab_id: tab_id.clone(),
                viewport: Some(ViewportHint::from_terminal_cells(columns, 30)),
            },
        );
        let Some(Response::Snapshot { page }) = answer else {
            panic!("{answer:?}");
        };
        assert!(page.failed);
    }
    assert_eq!(
        chromium.navigations.load(Ordering::SeqCst),
        1,
        "one navigation"
    );
    assert!(started.elapsed() < Duration::from_secs(12));
}
