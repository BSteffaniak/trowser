//! Scripts of pages from the internet and the programs of this computer, over the native
//! network stack and a local server.
#![cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bmux_html::HtmlEngine;
use trowser_browser_native::{
    AddressKind, ContentKind, FetchedDocument, HistoryMode, NativeBackendConfig, NativeBrowser,
    PrivateNetworkRule,
};
use trowser_render::{PageNotice, SemanticPage};
use trowser_session_models::TabId;

/// A program that answers all who ask, and how often it was connected to.
fn program() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}/", listener.local_addr().expect("address"));
    let connections = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&connections);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            count.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                line.clear();
            }
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nconnection: close\r\naccess-control-allow-origin: *\r\n\
                  content-length: 6\r\n\r\nsecret",
            );
        }
    });
    (base, connections)
}

struct Page {
    native: NativeBrowser,
    tab: TabId,
}

impl Page {
    /// The page at `url`, which came from `address`, with `script`.
    fn new(
        url: &str,
        address: Option<AddressKind>,
        rule: Option<PrivateNetworkRule>,
        script: &str,
    ) -> Self {
        let config = NativeBackendConfig {
            private_networks: rule.map(Arc::new),
            ..NativeBackendConfig::default()
        };
        let native = NativeBrowser::with_engine(HtmlEngine::native(), &config).expect("native");
        let document = FetchedDocument {
            url: url.to_string(),
            status: 200,
            kind: ContentKind::Html,
            source: format!(
                "<p id=out>start</p><script>\
                 const log = (text) => {{ document.getElementById('out').textContent += '|' + text; }};\
                 {script}</script>"
            ),
            headers: Vec::new(),
            address,
        };
        let tab = TabId::new("tab-0");
        native
            .commit(&tab, &document, HistoryMode::Push, None)
            .expect("commit");
        Self { native, tab }
    }

    fn extract(&self) -> SemanticPage {
        self.native.extract(&self.tab, None).expect("extract")
    }

    /// Ticks the page until it shows `text`, and gives the notices of that time.
    fn wait_for(&self, text: &str) -> Vec<PageNotice> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut notices = Vec::new();
        loop {
            let tick = self.native.tick(&self.tab).expect("tick");
            assert!(
                tick.changed || tick.notice.is_none(),
                "nobody would hear of it"
            );
            notices.extend(tick.notice);
            let page = self.extract();
            let shown: String = (page.blocks.iter())
                .map(trowser_render::Block::plain_text)
                .collect();
            if shown.contains(text) {
                return notices;
            }
            assert!(Instant::now() < deadline, "no {text:?} in {shown:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Asks `url` once something was drawn, so that a tick has the news.
fn ask(url: &str) -> String {
    format!(
        "setTimeout(() => fetch('{url}').then((r) => r.text()).then(log, (e) => log(e.message)), 1);"
    )
}

fn rule(sites: &[&str]) -> Option<PrivateNetworkRule> {
    Some(PrivateNetworkRule {
        sites: sites.iter().map(ToString::to_string).collect(),
        ..PrivateNetworkRule::default()
    })
}

const SITE: &str = "http://app.example.com/page";

#[test]
fn a_page_of_the_internet_does_not_reach_this_computer() {
    let (program, connections) = program();
    let page = Page::new(SITE, Some(AddressKind::Public), rule(&[]), &ask(&program));
    let notices = page.wait_for("start|Failed to fetch");
    let expected = PageNotice {
        title: "Blocked a request to this computer".to_string(),
        detail: "app.example.com tried to reach a program on this computer. To allow it, add \
                 \"app.example.com\" to private_network_sites."
            .to_string(),
        retry: false,
    };
    assert_eq!(notices, std::slice::from_ref(&expected));
    // Those who get the page's text find it there.
    assert_eq!(page.extract().notice, Some(expected));
    assert_eq!(connections.load(Ordering::SeqCst), 0);
}

#[test]
fn settings_let_pages_through() {
    // Without a rule (`block_private_networks = false`), as an exception, and from this computer.
    for (url, address, rule) in [
        (SITE, Some(AddressKind::Public), None),
        (SITE, Some(AddressKind::Public), rule(&["example.com"])),
        (SITE, Some(AddressKind::Loopback), rule(&[])),
        ("http://localhost:1/", None, rule(&[])),
    ] {
        let (program, connections) = program();
        let page = Page::new(url, address, rule, &ask(&program));
        assert_eq!(page.wait_for("start|secret"), []);
        assert_eq!(page.extract().notice, None);
        assert_eq!(connections.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn many_refusals_are_one_notice() {
    let page = Page::new(
        SITE,
        Some(AddressKind::Private),
        rule(&[]),
        "let left = 200;
        for (let i = 0; i < 200; i += 1) {
            fetch('http://127.0.0.1:' + (20000 + i) + '/' + 'x'.repeat(1000)).catch(() => {
                left -= 1;
                if (left === 0) log('done');
            });
        }",
    );
    let notices = page.wait_for("start|done");
    assert!(notices.len() <= 1, "{notices:?}");
    let notice = page.extract().notice.expect("a notice");
    assert!(notice.title.len() + notice.detail.len() < 200, "{notice:?}");
}

#[test]
fn a_notice_stays_short_and_needs_no_host() {
    let long = format!("{}.example.com", "a".repeat(60));
    let longer = format!("{0}.{0}.example.com", "a".repeat(60));
    for (url, script, named) in [
        (
            format!("http://{long}/"),
            ask("http://127.0.0.1:18080/"),
            true,
        ),
        (
            format!("http://{longer}/"),
            ask("http://127.0.0.1:18080/"),
            false,
        ),
    ] {
        let page = Page::new(&url, Some(AddressKind::Public), rule(&[]), &script);
        page.wait_for("Failed to fetch");
        let notice = page.extract().notice.expect("a notice");
        assert_eq!(notice.detail.starts_with("This page tried"), !named);
        assert!(notice.title.len() + notice.detail.len() < 300);
        assert!(notice.detail.contains("private_network_sites"));
    }
}

#[test]
fn sockets_do_not_reach_this_computer_either() {
    let (base, connections) = program();
    let url = base.replace("http://", "ws://");
    let script = format!(
        "setTimeout(() => {{ const socket = new WebSocket('{url}');\
         socket.onclose = (e) => log('closed ' + e.code); }}, 1);"
    );
    let page = Page::new("http://site.test/", None, rule(&[]), &script);
    let notices = page.wait_for("start|closed 1006");
    assert_eq!(connections.load(Ordering::SeqCst), 0);
    assert_eq!(notices.len(), 1, "{notices:?}");
    let page = Page::new("http://site.test/", None, rule(&["site.test"]), &script);
    page.wait_for("start|closed 1006");
    assert_eq!(connections.load(Ordering::SeqCst), 1);
}
