//! Form submission on native tabs against a local HTTP server: GET and POST
//! (url-encoded and multipart), redirects after a POST, and the history
//! entry the response document gets.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use bmux_html::HtmlEngine;
use bmux_html::models::{Activation, InputEvent};
use trowser_browser_native::{
    FormEnctype, FormMethod, HistoryMode, NativeBackendConfig, NativeBrowser, SubresourcePolicy,
};
use trowser_session_models::TabId;

/// One request the server received.
#[derive(Debug, Clone)]
struct Received {
    method: String,
    path: String,
    content_type: Option<String>,
    body: String,
}

/// A tiny HTTP/1.1 server: `/form-*.html` serve forms, `/submit` answers a
/// POST with a 303 to `/done`, `/keep` answers with a 307 to `/submit`, and
/// `/done` echoes the last body it saw.
struct Server {
    base: String,
    received: Arc<Mutex<Vec<Received>>>,
}

fn form_page(enctype: &str) -> String {
    format!(
        "<!doctype html><title>Form</title>\
         <form method=post action=/submit enctype=\"{enctype}\">\
         <input name=who value=\"Ada Lovelace\">\
         <input type=file name=upload>\
         <textarea name=note>line one\nline two</textarea>\
         <button name=go value=yes>Send</button></form>"
    )
}

fn respond(stream: &mut TcpStream, status: &str, headers: &[(&str, String)], body: &str) {
    let mut response = format!(
        "HTTP/1.1 {status}\r\nconnection: close\r\ncontent-length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    response.push_str(body);
    let _ = stream.write_all(response.as_bytes());
}

fn handle(mut stream: TcpStream, received: &Mutex<Vec<Received>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut length = 0;
    let mut content_type = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
            break;
        }
        let (name, value) = header.split_once(':').unwrap_or((&header, ""));
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse().unwrap_or(0),
            "content-type" => content_type = Some(value.trim().to_string()),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    let body = String::from_utf8_lossy(&body).into_owned();
    received.lock().unwrap().push(Received {
        method: method.clone(),
        path: path.clone(),
        content_type,
        body,
    });
    let html = [("content-type", "text/html; charset=utf-8".to_string())];
    match path.split('?').next().unwrap_or_default() {
        "/form-urlencoded.html" => respond(&mut stream, "200 OK", &html, &form_page("")),
        "/form-multipart.html" => respond(
            &mut stream,
            "200 OK",
            &html,
            &form_page("multipart/form-data"),
        ),
        "/submit" => respond(
            &mut stream,
            "303 See Other",
            &[("location", "/done".to_string())],
            "",
        ),
        "/keep" => respond(
            &mut stream,
            "307 Temporary Redirect",
            &[("location", "/submit".to_string())],
            "",
        ),
        "/done" => {
            let posted = received
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|request| request.method == "POST")
                .map(|request| request.body.clone())
                .unwrap_or_default();
            respond(
                &mut stream,
                "200 OK",
                &html,
                &format!("<title>Done</title><p>Thanks</p><pre>{posted}</pre>"),
            );
        }
        _ => respond(&mut stream, "404 Not Found", &html, "<p>missing</p>"),
    }
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let log = Arc::clone(&log);
                std::thread::spawn(move || handle(stream, &log));
            }
        });
        Self { base, received }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn posts(&self) -> Vec<Received> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.method == "POST")
            .cloned()
            .collect()
    }
}

fn browser() -> NativeBrowser {
    let config = NativeBackendConfig {
        scripts: false,
        subresources: SubresourcePolicy {
            local: false,
            network: false,
            block_images: true,
            block_fonts: true,
        },
        ..NativeBackendConfig::default()
    };
    NativeBrowser::with_engine(HtmlEngine::native(), &config).expect("native")
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    switchy_async::runtime::Builder::new()
        .build()
        .expect("runtime")
        .block_on(future)
}

/// Load `path`, click the form's submit button, and return the activation.
fn submit_form(native: &NativeBrowser, tab: &TabId, url: &str) -> Activation {
    native.open_blocking(tab, url, None).expect("open form");
    let snapshot = native.visual_layout(tab, 80, 24).expect("layout");
    let button = snapshot
        .focusables
        .iter()
        .find(|target| target.role == bmux_html::models::FocusRole::Button)
        .expect("submit button")
        .node;
    let outcome = native
        .dispatch(tab, InputEvent::Activate { node: button })
        .expect("dispatch");
    outcome
        .activations
        .into_iter()
        .find(|activation| matches!(activation, Activation::Submit { .. }))
        .expect("submit activation")
}

fn navigate_by_form(native: &NativeBrowser, tab: &TabId, activation: Activation) -> String {
    let Activation::Submit {
        form,
        action,
        method,
        fields,
    } = activation
    else {
        unreachable!("a submit activation")
    };
    let submission = native
        .form_submission(tab, form, action.as_deref(), &method, fields)
        .expect("submission")
        .expect("navigates");
    let document = block_on(native.submit(&submission)).expect("submit");
    let page = native
        .commit(tab, &document, HistoryMode::Push, None)
        .expect("commit");
    page.title
}

#[test]
fn urlencoded_posts_follow_the_303_and_add_a_history_entry() {
    let server = Server::start();
    let native = browser();
    let tab = TabId::new("tab-0");
    let form_url = server.url("/form-urlencoded.html");
    let activation = submit_form(&native, &tab, &form_url);
    assert!(
        matches!(&activation, Activation::Submit { method, .. } if method == "post"),
        "{activation:?}"
    );
    assert_eq!(navigate_by_form(&native, &tab, activation), "Done");

    let posts = server.posts();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(posts[0].path, "/submit");
    assert_eq!(
        posts[0].content_type.as_deref(),
        Some("application/x-www-form-urlencoded")
    );
    // The file input is left out; the textarea's line break is CRLF.
    assert_eq!(
        posts[0].body,
        "who=Ada+Lovelace&note=line+one%0D%0Aline+two&go=yes"
    );
    // The redirect continued as a GET to /done, which is now current, with
    // the form page one step back.
    assert_eq!(native.current_url(&tab), Some(server.url("/done")));
    assert_eq!(
        native.history_entry(&tab, -1).map(|(_, url)| url),
        Some(form_url)
    );
}

#[test]
fn multipart_posts_send_each_field_as_a_part() {
    let server = Server::start();
    let native = browser();
    let tab = TabId::new("tab-0");
    let activation = submit_form(&native, &tab, &server.url("/form-multipart.html"));
    assert_eq!(navigate_by_form(&native, &tab, activation), "Done");
    let post = server.posts().pop().expect("post");
    let content_type = post.content_type.expect("content type");
    let boundary = content_type
        .strip_prefix("multipart/form-data; boundary=")
        .expect("multipart");
    assert!(
        post.body.starts_with(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"who\"\r\n\r\nAda Lovelace\r\n"
        )),
        "{}",
        post.body
    );
    assert!(!post.body.contains("upload"), "file inputs are excluded");
    assert!(post.body.ends_with(&format!("--{boundary}--\r\n")));
}

#[test]
fn a_307_repeats_the_post() {
    let server = Server::start();
    let native = browser();
    let submission = trowser_browser_native::FormSubmission {
        action: server.url("/keep"),
        method: FormMethod::Post,
        enctype: FormEnctype::UrlEncoded,
        fields: vec![("a".to_string(), "1".to_string())],
    };
    let document = block_on(native.submit(&submission)).expect("submit");
    assert_eq!(document.url, server.url("/done"));
    let posts = server.posts();
    assert_eq!(
        posts
            .iter()
            .map(|post| (post.path.as_str(), post.body.as_str()))
            .collect::<Vec<_>>(),
        [("/keep", "a=1"), ("/submit", "a=1")]
    );
}
