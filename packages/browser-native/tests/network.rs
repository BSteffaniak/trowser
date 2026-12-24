//! The native network stack against a local HTTP server: script `fetch()`
//! POSTs and `sendBeacon`, cookies shared by navigations and page fetches,
//! CSP from response headers, and the image-blocking policy.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bmux_html::HtmlEngine;
use trowser_browser_native::{NativeBackendConfig, NativeBrowser, SubresourcePolicy};
use trowser_session_models::TabId;

/// One request the server received.
#[derive(Debug, Clone)]
struct Received {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Received {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
}

/// What a route answers.
struct Reply {
    status: &'static str,
    headers: Vec<(&'static str, String)>,
    body: String,
}

impl Reply {
    fn html(body: &str) -> Self {
        Self {
            status: "200 OK",
            headers: vec![("content-type", "text/html; charset=utf-8".to_string())],
            body: body.to_string(),
        }
    }

    fn with(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_string()));
        self
    }
}

type Routes = dyn Fn(&Received) -> Reply + Send + Sync;

/// A tiny HTTP/1.1 server answering every request through `routes` and
/// recording it.
struct Server {
    base: String,
    received: Arc<Mutex<Vec<Received>>>,
}

impl Server {
    fn start(routes: impl Fn(&Received) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let received = Arc::new(Mutex::new(Vec::new()));
        let routes: Arc<Routes> = Arc::new(routes);
        let log = Arc::clone(&received);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let log = Arc::clone(&log);
                let routes = Arc::clone(&routes);
                std::thread::spawn(move || handle(stream, &log, &*routes));
            }
        });
        Self { base, received }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn requests(&self, path: &str) -> Vec<Received> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.path == path)
            .cloned()
            .collect()
    }

    /// Wait (briefly) until `path` has been requested.
    fn wait_for(&self, path: &str) -> Vec<Received> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let requests = self.requests(path);
            if !requests.is_empty() || Instant::now() > deadline {
                return requests;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn handle(mut stream: TcpStream, received: &Mutex<Vec<Received>>, routes: &Routes) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut headers = Vec::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
            break;
        }
        let (name, value) = header.split_once(':').unwrap_or((&header, ""));
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    let request = Received {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    };
    received.lock().unwrap().push(request.clone());
    let reply = routes(&request);
    let mut response = format!(
        "HTTP/1.1 {}\r\nconnection: close\r\ncontent-length: {}\r\n",
        reply.status,
        reply.body.len()
    );
    for (name, value) in &reply.headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    response.push_str(&reply.body);
    let _ = stream.write_all(response.as_bytes());
}

fn browser(subresources: SubresourcePolicy) -> NativeBrowser {
    let config = NativeBackendConfig {
        scripts: true,
        subresources,
        ..NativeBackendConfig::default()
    };
    NativeBrowser::with_engine(HtmlEngine::native(), &config).expect("native")
}

/// The page's text after its scripts (and the work they queued) ran.
fn settled_text(native: &NativeBrowser, tab: &TabId) -> String {
    let mut text = String::new();
    for _ in 0..20 {
        let _ = native.tick(tab);
        text = native
            .extract(tab, None)
            .expect("extract")
            .blocks
            .iter()
            .map(trowser_render::Block::plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        if text.contains("done") {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    text
}

#[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
#[test]
fn script_fetch_posts_json_and_reads_the_response() {
    let server = Server::start(|request| match request.path.as_str() {
        "/page.html" => Reply::html(
            "<title>Fetch</title><p id=out>waiting</p><script>\
             fetch('/api', { method: 'POST', headers: { 'content-type': 'application/json' },\
               body: JSON.stringify({ name: 'ada' }) })\
               .then((response) => response.json())\
               .then((data) => { document.getElementById('out').textContent = 'done ' + data.greeting; })\
               .catch((error) => { document.getElementById('out').textContent = 'failed ' + error; });\
             </script>",
        ),
        "/api" => Reply {
            status: "200 OK",
            headers: vec![("content-type", "application/json".to_string())],
            body: format!(
                "{{\"greeting\":\"hello {}\"}}",
                if request.body.contains("ada") {
                    "ada"
                } else {
                    "nobody"
                }
            ),
        },
        _ => Reply::html("missing").with("x-missing", "1"),
    });
    let native = browser(SubresourcePolicy::default());
    let tab = TabId::new("tab-0");
    native
        .load_blocking(&tab, &server.url("/page.html"))
        .expect("load");
    let text = settled_text(&native, &tab);
    assert!(text.contains("done hello ada"), "{text}");
    let posts = server.requests("/api");
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(posts[0].method, "POST");
    assert_eq!(posts[0].body, "{\"name\":\"ada\"}");
    assert_eq!(posts[0].header("content-type"), Some("application/json"));
}

#[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
#[test]
fn send_beacon_reaches_the_server() {
    let server = Server::start(|request| match request.path.as_str() {
        "/page.html" => Reply::html(
            "<p id=out>waiting</p><script>\
             document.getElementById('out').textContent =\
               navigator.sendBeacon('/beacon', 'ping') ? 'done queued' : 'done refused';\
             </script>",
        ),
        _ => Reply {
            status: "204 No Content",
            headers: Vec::new(),
            body: String::new(),
        },
    });
    let native = browser(SubresourcePolicy::default());
    let tab = TabId::new("tab-0");
    native
        .load_blocking(&tab, &server.url("/page.html"))
        .expect("load");
    let text = settled_text(&native, &tab);
    assert!(text.contains("done queued"), "{text}");
    let beacons = server.wait_for("/beacon");
    assert_eq!(beacons.len(), 1, "{beacons:?}");
    assert_eq!(beacons[0].method, "POST");
    assert_eq!(beacons[0].body, "ping");
}

#[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
#[test]
fn document_cookies_reach_script_fetches_and_the_next_navigation() {
    let server = Server::start(|request| match request.path.as_str() {
        "/login.html" => Reply::html(
            "<p id=out>waiting</p><script>\
             fetch('/whoami').then((response) => response.text())\
               .then((text) => { document.getElementById('out').textContent = 'done ' + text; });\
             </script>",
        )
        .with("set-cookie", "sid=abc123; Path=/; HttpOnly")
        .with("set-cookie", "theme=dark; Path=/; Max-Age=3600"),
        "/whoami" => Reply {
            status: "200 OK",
            headers: vec![("content-type", "text/plain".to_string())],
            body: request.header("cookie").unwrap_or("anonymous").to_string(),
        },
        _ => Reply::html("<title>Next</title><p>next page</p>"),
    });
    let native = browser(SubresourcePolicy::default());
    let tab = TabId::new("tab-0");
    native
        .load_blocking(&tab, &server.url("/login.html"))
        .expect("load");
    let text = settled_text(&native, &tab);
    assert!(text.contains("sid=abc123"), "{text}");
    assert!(text.contains("theme=dark"), "{text}");
    let whoami = server.requests("/whoami");
    assert_eq!(whoami.len(), 1, "{whoami:?}");

    native
        .open_blocking(&tab, &server.url("/next.html"), None)
        .expect("navigate");
    let next = server.requests("/next.html");
    let cookie = next[0].header("cookie").unwrap_or_default();
    assert!(cookie.contains("sid=abc123"), "{cookie}");
    assert!(cookie.contains("theme=dark"), "{cookie}");
    let mut names = native
        .cookies()
        .pairs()
        .into_iter()
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, ["sid", "theme"]);
}

#[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
#[test]
fn csp_response_headers_block_inline_scripts() {
    let page = "<p id=out>static</p><script>\
                document.getElementById('out').textContent = 'done script ran';\
                </script>";
    let server = Server::start(move |request| match request.path.as_str() {
        "/strict.html" => Reply::html(page).with("content-security-policy", "script-src 'self'"),
        _ => Reply::html(page),
    });
    let native = browser(SubresourcePolicy::default());
    let tab = TabId::new("tab-0");

    native
        .load_blocking(&tab, &server.url("/open.html"))
        .expect("load");
    assert!(settled_text(&native, &tab).contains("script ran"));

    native
        .load_blocking(&tab, &server.url("/strict.html"))
        .expect("load");
    let text = settled_text(&native, &tab);
    assert!(text.contains("static"), "{text}");
    assert!(!text.contains("script ran"), "{text}");
}

#[test]
fn blocked_images_are_never_requested() {
    let server = Server::start(|request| match request.path.as_str() {
        "/pic.svg" => Reply {
            status: "200 OK",
            headers: vec![("content-type", "image/svg+xml".to_string())],
            body: "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='20'>\
                   <rect width='20' height='20' fill='red'/></svg>"
                .to_string(),
        },
        "/site.css" => Reply {
            status: "200 OK",
            headers: vec![("content-type", "text/css".to_string())],
            body: "p { color: blue }".to_string(),
        },
        _ => Reply::html(
            "<title>Images</title><link rel=stylesheet href=/site.css>\
             <p>done</p><img src=/pic.svg alt=picture width=20 height=20>",
        )
        .with("cache-control", "no-store"),
    });
    let tab = TabId::new("tab-0");

    let blocking = browser(SubresourcePolicy {
        block_images: true,
        ..SubresourcePolicy::default()
    });
    blocking
        .load_blocking(&tab, &server.url("/page.html"))
        .expect("load");
    let _ = blocking.visual_layout(&tab, 60, 20).expect("layout");
    let _ = settled_text(&blocking, &tab);
    // The stylesheet went through the same stack; the image never left.
    assert_eq!(server.wait_for("/site.css").len(), 1);
    assert!(server.requests("/pic.svg").is_empty());
    // Navigations are bodiless GETs carrying trowser's `User-Agent`.
    let page = server.requests("/page.html");
    assert_eq!(
        (page[0].method.as_str(), page[0].body.as_str()),
        ("GET", "")
    );
    assert!(
        page[0]
            .header("user-agent")
            .is_some_and(|agent| agent.starts_with("trowser/")),
        "{page:?}"
    );

    let allowing = browser(SubresourcePolicy::default());
    allowing
        .load_blocking(&tab, &server.url("/page.html"))
        .expect("load");
    let _ = allowing.visual_layout(&tab, 60, 20).expect("layout");
    let _ = settled_text(&allowing, &tab);
    assert_eq!(server.wait_for("/pic.svg").len(), 1);
}
