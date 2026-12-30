//! Pages that are shown, and load what they ask for, while the rest of them still comes.
#![cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use bmux_html::HtmlEngine;
use trowser_browser_native::{
    EarlyPage, HistoryMode, NativeBackendConfig, NativeBrowser, NetworkWait,
};
use trowser_render::Block;
use trowser_session_models::TabId;

const PATIENCE: Duration = Duration::from_secs(10);

/// Sends a page to `stream`, its end (cut in the middle of a character) after `go_on`.
fn send_page(mut stream: TcpStream, go_on: &Receiver<()>) {
    let page = "<link rel=stylesheet href=a.css><p>caf\u{e9}</p>\
                <script src=a.js defer></script>caf\u{e9}";
    let (begin, cut) = page.as_bytes().split_at(page.len() - 1);
    let _ = stream.write_all(begin);
    if go_on.recv_timeout(PATIENCE).is_ok() {
        let _ = stream.write_all(cut);
        let _ = stream.write_all(b" end");
    }
}

fn serve(listener: &TcpListener, asked: &Sender<String>, go_on: Receiver<()>) {
    let mut go_on = Some(go_on);
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut first = String::new();
        let _ = reader.read_line(&mut first);
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
            line.clear();
        }
        let path = first.split(' ').nth(1).unwrap_or_default();
        let (kind, body) = match path {
            "/a.css" => ("text/css", "p { margin-left: 3ch }"),
            "/a.js" => (
                "text/javascript",
                "document.querySelector('p').textContent += ' and scripted'",
            ),
            _ => ("text/html", ""),
        };
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: {kind}\r\n\r\n{body}"
        );
        if path == "/" {
            let go_on = go_on.take().expect("one page");
            std::thread::spawn(move || send_page(stream, &go_on));
        } else {
            let _ = asked.send(path.to_string());
        }
    }
}

fn text_of(native: &NativeBrowser, tab: &TabId) -> String {
    let page = native.extract(tab, None).expect("extract");
    page.blocks.iter().map(Block::plain_text).collect()
}

/// The page's end is held back until its stylesheet and script were asked for, and what
/// came before it was shown.
#[test]
fn a_page_is_shown_while_the_rest_of_it_comes() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}/", listener.local_addr().expect("address"));
    let (asked, asks) = channel();
    let (go_on, may_go_on) = channel();
    std::thread::spawn(move || serve(&listener, &asked, may_go_on));

    let native = NativeBrowser::with_engine(HtmlEngine::native(), &NativeBackendConfig::default())
        .expect("native");
    let tab = TabId::new("tab-0");
    let runtime = switchy_async::runtime::Builder::new()
        .build()
        .expect("runtime");
    let (document, early) = runtime
        .block_on(native.fetch_for(&tab, &base))
        .expect("the page");
    let mut paths = [(); 2].map(|()| asks.recv_timeout(PATIENCE).unwrap_or_default());
    paths.sort();
    assert_eq!(paths, ["/a.css", "/a.js"]);
    assert!(matches!(early, Some(EarlyPage::Open(_))), "{early:?}");
    native
        .commit_begun(&tab, &document, early, HistoryMode::Push, None)
        .expect("commit");
    // (A deferred script waits for the end of the page.)
    let text = text_of(&native, &tab);
    assert!(text.starts_with("caf\u{e9}"), "{text}");
    assert!(!text.contains("scripted"), "{text}");
    assert_eq!(native.network_wait(&tab), Ok(NetworkWait::Document));
    go_on.send(()).expect("the server");
    let deadline = Instant::now() + PATIENCE;
    loop {
        native.tick(&tab).expect("tick");
        let text = text_of(&native, &tab);
        if text.contains("and scripted") {
            assert!(text.contains("caf\u{e9} and scripted"), "{text}");
            assert!(text.contains("caf\u{e9} end"), "{text}");
            break;
        }
        assert!(Instant::now() < deadline, "{text}");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(native.network_wait(&tab), Ok(NetworkWait::Nothing));
    // Neither was asked for again.
    assert!(asks.try_recv().is_err());
}
