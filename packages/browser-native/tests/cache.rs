//! What a page downloaded is there for other pages of its site.
#![cfg(feature = "native-engine")]

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::sync::mpsc::{Receiver, channel};

use bmux_html::HtmlEngine;
use trowser_browser_native::{HistoryMode, NativeBackendConfig, NativeBrowser};
use trowser_session_models::TabId;

/// A site whose pages have a stylesheet that may be kept, and what it is asked for.
fn site() -> (String, Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let (asked, asks) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut first = String::new();
            let _ = reader.read_line(&mut first);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                line.clear();
            }
            let path = first.split(' ').nth(1).unwrap_or_default().to_string();
            let (head, body) = if path == "/a.css" {
                (
                    "text/css\r\ncache-control: max-age=600",
                    "i { display: none }",
                )
            } else {
                (
                    "text/html\r\ncache-control: max-age=600",
                    "<link rel=stylesheet href=/a.css><p>shown<i>hidden</i></p>",
                )
            };
            // (Before the answer, so that whoever has it finds what was asked for.)
            let _ = asked.send(path);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: {head}\r\n\r\n{body}"
            );
        }
    });
    (base, asks)
}

/// What is asked for when two tabs open a page each.
fn asked_by_two_tabs(http_cache_bytes: u64) -> Vec<String> {
    let (base, asks) = site();
    let config = NativeBackendConfig {
        http_cache_bytes,
        ..NativeBackendConfig::default()
    };
    let native = NativeBrowser::with_engine(HtmlEngine::native(), &config).expect("native");
    let runtime = switchy_async::runtime::Builder::new()
        .build()
        .expect("runtime");
    for name in ["one", "two"] {
        let tab = TabId::new(name);
        let (document, early) = runtime
            .block_on(native.fetch_for(&tab, &format!("{base}/{name}")))
            .expect("the page");
        native
            .commit_begun(&tab, &document, early, HistoryMode::Push, None)
            .expect("commit");
        let page = native.extract(&tab, None).expect("extract");
        let text: String = (page.blocks.iter().map(trowser_render::Block::plain_text)).collect();
        assert!(text.contains("shown") && !text.contains("hidden"), "{text}");
    }
    asks.try_iter().collect()
}

#[test]
fn tabs_share_what_they_downloaded() {
    let shared = NativeBackendConfig::DEFAULT_HTTP_CACHE_BYTES;
    // (Pages themselves are always asked for.)
    assert_eq!(asked_by_two_tabs(shared), ["/one", "/a.css", "/two"]);
    assert_eq!(asked_by_two_tabs(0), ["/one", "/a.css", "/two", "/a.css"]);
}
