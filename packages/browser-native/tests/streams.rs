//! Responses that scripts read while they come, over the native network stack and a local
//! server that decides when each byte goes out.
#![cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use bmux_html::HtmlEngine;
use trowser_browser_native::{
    FetchLimits, NativeBackendConfig, NativeBrowser, NetworkWait, NetworkWake,
};
use trowser_session_models::TabId;

const PATIENCE: Duration = Duration::from_secs(10);

/// Serves `page` at `/`; other requests go to the test, their heads read. A path has the
/// `Last-Event-ID` after it, if there is one.
fn serve(page: &str) -> (String, Receiver<(String, TcpStream)>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}/", listener.local_addr().expect("address"));
    let page = page.to_string();
    let (requests, received) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut first = String::new();
            let _ = reader.read_line(&mut first);
            let mut line = String::new();
            let mut path = first.split(' ').nth(1).unwrap_or_default().to_string();
            while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                if line.to_ascii_lowercase().starts_with("last-event-id:") {
                    path = format!("{path} {}", line[14..].trim());
                }
                line.clear();
            }
            if path == "/" {
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: text/html\r\n\
                     content-length: {}\r\n\r\n{page}",
                    page.len()
                );
            } else if requests.send((path, stream)).is_err() {
                return;
            }
        }
    });
    (base, received)
}

struct Page {
    native: NativeBrowser,
    tab: TabId,
    requests: Receiver<(String, TcpStream)>,
    woken: Arc<AtomicUsize>,
}

impl Page {
    /// A page that runs `script` after `log(text)` was defined, which writes into it.
    fn new(script: &str) -> Self {
        Self::with(script, FetchLimits::default())
    }

    fn with(script: &str, limits: FetchLimits) -> Self {
        let (base, requests) = serve(&format!(
            "<p id=out>start</p><script>\
             const log = (text) => {{ document.getElementById('out').textContent += '|' + text; }};\
             const read = async (response) => {{\
               const decoder = new TextDecoder();\
               for await (const piece of response.body) log(decoder.decode(piece));\
               log('end');\
             }};\
             {script}</script>"
        ));
        let woken = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&woken);
        let config = NativeBackendConfig {
            limits,
            wake: Some(NetworkWake::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
            })),
            ..NativeBackendConfig::default()
        };
        let native = NativeBrowser::with_engine(HtmlEngine::native(), &config).expect("native");
        let tab = TabId::new("tab-0");
        native.load_blocking(&tab, &base).expect("load");
        native.tick(&tab).expect("tick");
        Self {
            native,
            tab,
            requests,
            woken,
        }
    }

    fn request(&self) -> TcpStream {
        self.requests.recv_timeout(PATIENCE).expect("a request").1
    }

    fn text(&self) -> String {
        let page = self.native.extract(&self.tab, None).expect("extract");
        (page.blocks.iter().map(trowser_render::Block::plain_text)).collect()
    }

    /// Ticks the page until it shows `text`.
    fn wait_for(&self, text: &str) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            self.native.tick(&self.tab).expect("tick");
            let shown = self.text();
            if shown.contains(text) {
                return;
            }
            assert!(Instant::now() < deadline, "no {text:?} in {shown:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn network(&self) -> NetworkWait {
        self.native.network_wait(&self.tab).expect("a document")
    }
}

const HEAD: &str = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n";

fn chunk(stream: &mut TcpStream, text: &str) {
    write!(stream, "{:x}\r\n{text}\r\n", text.len()).expect("write");
}

/// Whether the other side closed `stream`.
fn is_closed(stream: &mut TcpStream) -> bool {
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    // (Closing with bytes that were not read resets the connection.)
    stream.read(&mut [0; 16]).map_or_else(
        |error| error.kind() != std::io::ErrorKind::WouldBlock,
        |n| n == 0,
    )
}

#[test]
fn a_page_shows_a_response_while_it_comes() {
    let page = Page::new("fetch('chat').then((r) => { log(r.status); return read(r); });");
    let mut chat = page.request();
    assert_eq!(page.network(), NetworkWait::Response);
    let woken = page.woken.load(Ordering::SeqCst);
    chat.write_all(HEAD.as_bytes()).unwrap();
    page.wait_for("start|200");
    assert!(page.woken.load(Ordering::SeqCst) > woken);
    // It may have no end, so nobody has to wait for that.
    assert_eq!(page.network(), NetworkWait::Piece);
    chunk(&mut chat, "one");
    page.wait_for("200|one");
    chunk(&mut chat, "two");
    page.wait_for("one|two");
    chat.write_all(b"0\r\n\r\n").unwrap();
    page.wait_for("two|end");
    assert_eq!(page.network(), NetworkWait::Nothing);
}

#[test]
fn a_response_wakes_the_host_without_a_tick() {
    let page = Page::new("fetch('later').then((r) => r.text()).then(log);");
    let mut later = page.request();
    assert_eq!(page.native.next_wake(&page.tab).unwrap(), None);
    let woken = page.woken.load(Ordering::SeqCst);
    later
        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nbody")
        .unwrap();
    let deadline = Instant::now() + PATIENCE;
    while page.woken.load(Ordering::SeqCst) == woken {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        page.native.next_wake(&page.tab).unwrap(),
        Some(Duration::ZERO)
    );
    page.wait_for("start|body");
}

#[test]
fn only_the_head_has_to_come_in_time() {
    let limits = FetchLimits {
        script_request_timeout: Duration::from_millis(400),
        ..FetchLimits::default()
    };
    let page = Page::with(
        "fetch('slow').then(read); fetch('silent').catch((e) => log(e.name));",
        limits,
    );
    let (mut slow, mut silent) = (None, None);
    for _ in 0..2 {
        let (path, stream) = page.requests.recv_timeout(PATIENCE).unwrap();
        *(if path == "/slow" {
            &mut slow
        } else {
            &mut silent
        }) = Some(stream);
    }
    let (mut slow, mut silent) = (slow.unwrap(), silent.unwrap());
    slow.write_all(HEAD.as_bytes()).unwrap();
    page.wait_for("TypeError");
    assert!(is_closed(&mut silent));
    std::thread::sleep(Duration::from_millis(500));
    chunk(&mut slow, "still here");
    page.wait_for("still here");
}

/// Servers that answer once they have news take longer than a page load may, but not longer
/// than the page itself allows.
#[test]
fn a_server_may_hold_a_request_back() {
    let limits = FetchLimits {
        timeout: Duration::from_millis(400),
        ..FetchLimits::default()
    };
    let page = Page::with(
        "fetch('news').then((r) => r.text()).then(log);
         fetch('own', { signal: AbortSignal.timeout(100) }).catch((e) => log(e.name));
         const xhr = new XMLHttpRequest();
         xhr.open('GET', 'xhr');
         xhr.timeout = 100;
         xhr.ontimeout = () => log('timeout');
         xhr.send();",
        limits,
    );
    let requests: Vec<_> = (0..3)
        .map(|_| page.requests.recv_timeout(PATIENCE).unwrap())
        .collect();
    page.wait_for("TimeoutError");
    page.wait_for("|timeout");
    std::thread::sleep(Duration::from_millis(600));
    for (path, mut stream) in requests {
        if path == "/news" {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nnews")
                .unwrap();
            page.wait_for("|news");
        } else {
            assert!(is_closed(&mut stream), "{path}");
        }
    }
}

#[test]
fn a_response_that_breaks_off_fails() {
    let page = Page::new("fetch('cut').then(read).catch((e) => log(e.name));");
    let mut cut = page.request();
    cut.write_all(HEAD.as_bytes()).unwrap();
    chunk(&mut cut, "half");
    page.wait_for("start|half");
    drop(cut);
    page.wait_for("half|TypeError");
    assert_eq!(page.network(), NetworkWait::Nothing);
}

#[test]
fn what_a_page_no_longer_wants_is_closed() {
    let page = Page::new(
        "const stop = new AbortController();
         fetch('head', { signal: stop.signal }).catch((e) => log(e.name));
         setTimeout(() => stop.abort(), 50);",
    );
    let mut head = page.request();
    page.wait_for("AbortError");
    assert!(is_closed(&mut head));

    let page = Page::new("fetch('body').then((r) => r.body.cancel()).then(() => log('gone'));");
    let mut body = page.request();
    body.write_all(HEAD.as_bytes()).unwrap();
    page.wait_for("gone");
    assert!(is_closed(&mut body));

    let page = Page::new("fetch('chat').then(read);");
    let mut chat = page.request();
    chat.write_all(HEAD.as_bytes()).unwrap();
    chunk(&mut chat, "hello");
    page.wait_for("hello");
    page.native.close_tab(&page.tab);
    assert!(is_closed(&mut chat));
}

#[test]
fn an_event_source_lasts_and_connects_again() {
    let limits = FetchLimits {
        timeout: Duration::from_millis(300),
        script_request_timeout: Duration::from_millis(300),
        ..FetchLimits::default()
    };
    let page = Page::with(
        "const source = new EventSource('events');
         source.onopen = () => log('open');
         source.onerror = () => log('error ' + source.readyState);
         source.onmessage = (e) => log(e.data);
         source.addEventListener('bye', () => { source.close(); log('closed'); });",
        limits,
    );
    let head = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
    let (path, mut events) = page.requests.recv_timeout(PATIENCE).unwrap();
    assert_eq!(path, "/events");
    events.write_all(head).unwrap();
    page.wait_for("start|open");
    // Nobody waits for it, and no limit of a request ends it.
    assert_eq!(page.network(), NetworkWait::Piece);
    let woken = page.woken.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(page.woken.load(Ordering::SeqCst), woken);
    assert_eq!(page.native.next_wake(&page.tab).unwrap(), None);
    events
        .write_all(b"retry: 500\nid: 7\ndata: one\n\nda")
        .unwrap();
    page.wait_for("open|one");
    drop(events);
    page.wait_for("one|error 0");
    let deadline = Instant::now() + PATIENCE;
    let (path, mut events) = loop {
        page.native.tick(&page.tab).unwrap();
        if let Ok(next) = page.requests.recv_timeout(Duration::from_millis(5)) {
            break next;
        }
        assert!(Instant::now() < deadline);
    };
    assert_eq!(path, "/events 7");
    events.write_all(head).unwrap();
    events
        .write_all(b"data: two\n\nevent: bye\ndata:\n\n")
        .unwrap();
    page.wait_for("error 0|open|two|closed");
    assert!(is_closed(&mut events));
    assert_eq!(page.network(), NetworkWait::Nothing);
}

/// A page that does not read holds a server up instead of collecting what it sends.
#[test]
fn a_server_waits_for_a_page_that_does_not_read() {
    const PIECE: usize = 64 * 1024;
    const MOST: usize = 512 * PIECE;
    let page =
        Page::new("fetch('flood').then((r) => { self.kept = r.body.getReader(); log('open'); });");
    let mut flood = page.request();
    flood.write_all(HEAD.as_bytes()).unwrap();
    page.wait_for("open");
    flood
        .set_write_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut sent = 0;
    let piece = vec![b'x'; PIECE];
    while sent < MOST && flood.write_all(format!("{PIECE:x}\r\n").as_bytes()).is_ok() {
        if flood.write_all(&piece).is_err() || flood.write_all(b"\r\n").is_err() {
            break;
        }
        sent += PIECE;
        page.native.tick(&page.tab).unwrap();
    }
    // (The system's buffers take some of it.)
    assert!(sent < MOST, "all {sent} bytes were taken");
}

#[test]
fn bodies_of_any_size_arrive_whole() {
    let page = Page::new(
        "fetch('big').then((r) => r.arrayBuffer()).then((b) => {
           const bytes = new Uint8Array(b);
           log(bytes.length + ' ' + bytes.every((x, i) => x === i % 251));
         });",
    );
    let mut big = page.request();
    let body: Vec<u8> = (0..=250).cycle().take(3_000_000).collect();
    std::thread::spawn(move || {
        let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
        let _ = big.write_all(head.as_bytes());
        let _ = big.write_all(&body);
    });
    page.wait_for("3000000 true");
}
