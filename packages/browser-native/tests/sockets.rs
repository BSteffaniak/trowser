//! `WebSocket`s of pages over the native network stack and a local server.
#![cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use bmux_html::HtmlEngine;
use switchy_http_wire::ws::{CloseFrame, Decoder, Message, Role, Upgrade, encode};
use switchy_http_wire::{Limits, Parsed, Request, parse_request};
use trowser_browser_native::{
    FetchLimits, NativeBackendConfig, NativeBrowser, NetworkWait, NetworkWake,
};
use trowser_session_models::TabId;

const PATIENCE: Duration = Duration::from_secs(10);

fn read_head(stream: &mut TcpStream) -> Option<Request> {
    let mut head = Vec::new();
    loop {
        let mut byte = [0];
        stream.read_exact(&mut byte).ok()?;
        head.push(byte[0]);
        if let Parsed::Complete(request, _) = parse_request(&head, &Limits::DEFAULT).ok()? {
            return Some(request);
        }
    }
}

/// Serves `page` at `/`; other requests go to the test, their heads read.
fn serve(page: String) -> (String, Receiver<(Request, TcpStream)>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}/", listener.local_addr().expect("address"));
    let (requests, received) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let Some(request) = read_head(&mut stream) else {
                continue;
            };
            if request.target == "/" {
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: text/html\r\n\
                     set-cookie: a=1\r\ncontent-length: {}\r\n\r\n{page}",
                    page.len()
                );
            } else if requests.send((request, stream)).is_err() {
                return;
            }
        }
    });
    (base, received)
}

/// The server's end of a socket.
struct Server {
    stream: TcpStream,
    decoder: Decoder,
    buffer: Vec<u8>,
}

impl Server {
    fn send(&mut self, message: &Message) {
        let mut out = Vec::new();
        encode(message, None, &mut out);
        self.stream.write_all(&out).expect("write");
    }

    fn say(&mut self, text: &str) {
        self.send(&Message::Text(text.to_string()));
    }

    /// The next message, or nothing at the end.
    fn next(&mut self) -> Option<Message> {
        loop {
            let (message, taken) = self.decoder.decode(&self.buffer).expect("a frame");
            self.buffer.drain(..taken);
            if message.is_some() {
                return message;
            }
            let mut chunk = [0; 4096];
            match self.stream.read(&mut chunk).expect("read") {
                0 => return None,
                read => self.buffer.extend_from_slice(&chunk[..read]),
            }
        }
    }
}

struct Page {
    native: NativeBrowser,
    tab: TabId,
    base: String,
    requests: Receiver<(Request, TcpStream)>,
    woken: Arc<AtomicUsize>,
}

impl Page {
    /// A page that runs `script` after `log(text)` and `watch(socket)` were defined.
    fn new(script: &str) -> Self {
        let (base, requests) = serve(format!(
            "<p id=out>start</p><script>\
             const log = (text) => {{ document.getElementById('out').textContent += '|' + text; }};\
             const watch = (socket) => {{\
               socket.onopen = () => log('open');\
               socket.onmessage = (e) => log(e.data);\
               socket.onerror = () => log('error');\
               socket.onclose = (e) => log('closed ' + e.code + e.reason + e.wasClean);\
               return socket;\
             }};\
             {script}</script>"
        ));
        let woken = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&woken);
        let config = NativeBackendConfig {
            // (For the handshake, not for the open socket.)
            limits: FetchLimits {
                script_request_timeout: Duration::from_millis(500),
                ..FetchLimits::default()
            },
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
            base,
            requests,
            woken,
        }
    }

    fn request(&self) -> (Request, TcpStream) {
        self.requests.recv_timeout(PATIENCE).expect("a request")
    }

    /// Agrees to the next handshake.
    fn accept(&self) -> (Request, Server) {
        let (request, mut stream) = self.request();
        let upgrade = Upgrade::from_request(&request).expect("a handshake");
        let protocol = upgrade.select(&["chat"]);
        let mut answer = Vec::new();
        (upgrade.accept(protocol.as_deref())).encode(&mut answer);
        stream.write_all(&answer).expect("write");
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        let server = Server {
            stream,
            decoder: Decoder::new(Role::Server, 1 << 24, 1 << 24),
            buffer: Vec::new(),
        };
        (request, server)
    }

    /// Ticks the page until it shows `text`.
    fn wait_for(&self, text: &str) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            self.native.tick(&self.tab).expect("tick");
            let page = self.native.extract(&self.tab, None).expect("extract");
            let blocks = page.blocks.iter().map(trowser_render::Block::plain_text);
            let shown: String = blocks.collect();
            if shown.contains(text) {
                return;
            }
            assert!(Instant::now() < deadline, "no {text:?} in {shown:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn a_page_and_a_server_talk() {
    let page = Page::new(
        "const socket = watch(new WebSocket('chat?x', ['old', 'chat']));
         socket.addEventListener('open', () => { log(socket.protocol); socket.send('hello'); });
         socket.addEventListener('message', (e) => { if (e.data === 'stop') socket.close(3000, 'enough'); });",
    );
    let (request, mut server) = page.accept();
    assert_eq!(request.target, "/chat?x");
    let headers = &request.headers;
    assert_eq!(
        headers.get("origin").map(|origin| format!("{origin}/")),
        Some(page.base.clone())
    );
    assert_eq!(headers.get("cookie"), Some("a=1"));
    assert!(headers.contains("user-agent"));
    // (As with all objects outside the document, `onopen` runs after the listeners.)
    page.wait_for("start|chat|open");
    assert_eq!(server.next(), Some(Message::Text("hello".to_string())));
    server.say("one");
    page.wait_for("open|one");
    server.say("stop");
    let close = CloseFrame {
        code: 3000,
        reason: "enough".to_string(),
    };
    page.wait_for("one|stop");
    assert_eq!(server.next(), Some(Message::Close(Some(close.clone()))));
    server.send(&Message::Close(Some(close)));
    page.wait_for("stop|closed 3000enoughtrue");
    assert_eq!(
        page.native.network_wait(&page.tab).unwrap(),
        NetworkWait::Nothing
    );
}

#[test]
fn a_silent_socket_lasts_and_costs_nothing() {
    let page = Page::new("watch(new WebSocket('chat'));");
    let (_, mut server) = page.accept();
    page.wait_for("start|open");
    assert_eq!(
        page.native.network_wait(&page.tab).unwrap(),
        NetworkWait::Piece
    );
    let woken = page.woken.load(Ordering::SeqCst);
    // Longer than a handshake may take. Pings do not wake the page.
    for _ in 0..3 {
        server.send(&Message::Ping(vec![1]));
        assert_eq!(server.next(), Some(Message::Pong(vec![1])));
        std::thread::sleep(Duration::from_millis(300));
    }
    assert_eq!(page.woken.load(Ordering::SeqCst), woken);
    assert_eq!(page.native.next_wake(&page.tab).unwrap(), None);
    server.say("still here");
    page.wait_for("open|still here");
    assert!(page.woken.load(Ordering::SeqCst) > woken);
}

#[test]
fn sockets_that_do_not_open_fail() {
    let page = Page::new("watch(new WebSocket('refused'));");
    let (_, mut stream) = page.request();
    stream
        .write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n")
        .unwrap();
    page.wait_for("start|error|closed 1006false");

    let page = Page::new("watch(new WebSocket('silent'));");
    let (_, mut stream) = page.request();
    page.wait_for("start|error|closed 1006false");
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    assert_eq!(stream.read(&mut [0]).unwrap_or(0), 0);
}

#[test]
fn a_connection_that_breaks_ends_its_socket() {
    let page = Page::new("watch(new WebSocket('chat'));");
    let (_, mut server) = page.accept();
    server.say("last");
    drop(server);
    page.wait_for("open|last|error|closed 1006false");
}

#[test]
fn closing_a_tab_closes_its_sockets() {
    let page = Page::new("watch(new WebSocket('chat')); watch(new WebSocket('later'));");
    let (_, mut server) = page.accept();
    page.wait_for("start|open");
    let (_, mut later) = page.request();
    page.native.close_tab(&page.tab);
    let away = CloseFrame {
        code: 1001,
        reason: String::new(),
    };
    assert_eq!(server.next(), Some(Message::Close(Some(away))));
    assert_eq!(server.next(), None);
    later.set_read_timeout(Some(PATIENCE)).unwrap();
    assert_eq!(later.read(&mut [0]).unwrap_or(0), 0);
}
