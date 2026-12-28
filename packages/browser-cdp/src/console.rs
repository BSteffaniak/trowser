//! What the pages of a tab log, from Chromium's events.

use std::fmt::Write as _;

use serde_json::Value;
use switchy_thread::sync::PoisonError;
use trowser_browser::{ConsoleLevel, TabConsole};

/// Most of one message that is put together, in bytes. (The console keeps less.)
const MAX_TEXT_BYTES: usize = 16 * 1024;
/// How deep the values of a logged object are shown. (Chromium sends one level.)
const MAX_DEPTH: usize = 3;

/// Whether an event of Chromium's says something for the console.
pub fn is_wanted(method: &str) -> bool {
    matches!(
        method,
        "Runtime.consoleAPICalled" | "Runtime.exceptionThrown" | "Page.frameNavigated"
    )
}

/// Puts what an event says into `console`.
pub fn note(console: &TabConsole, method: &str, params: &Value) {
    let mut log = console.lock().unwrap_or_else(PoisonError::into_inner);
    match method {
        "Runtime.consoleAPICalled" => {
            if let Some(level) = level(params["type"].as_str().unwrap_or_default()) {
                let args = params["args"].as_array().map_or(&[][..], Vec::as_slice);
                let source = place(&params["stackTrace"]["callFrames"][0]);
                log.log(level, &message(args), source.as_deref());
            }
        }
        "Runtime.exceptionThrown" => {
            let details = &params["exceptionDetails"];
            let source = place(details).or_else(|| place(&details["stackTrace"]["callFrames"][0]));
            log.log(ConsoleLevel::Error, &exception(details), source.as_deref());
        }
        // (Frames in the page have a parent.)
        "Page.frameNavigated" if params["frame"]["parentId"].is_null() => {
            let url = params["frame"]["url"].as_str().unwrap_or_default();
            // Every tab starts there, on its way to its first page.
            if !url.is_empty() && url != "about:blank" {
                log.navigated(url);
            }
        }
        _ => {}
    }
}

/// The level of a method of `console`; `None` for one that prints nothing.
fn level(method: &str) -> Option<ConsoleLevel> {
    match method {
        "debug" => Some(ConsoleLevel::Debug),
        "warning" => Some(ConsoleLevel::Warn),
        "error" | "assert" => Some(ConsoleLevel::Error),
        "clear" | "endGroup" | "profile" | "profileEnd" => None,
        _ => Some(ConsoleLevel::Info),
    }
}

/// `url:line:column` of a stack frame or an exception. Chromium counts both from 0.
fn place(at: &Value) -> Option<String> {
    let url = at["url"].as_str().filter(|url| !url.is_empty())?;
    let line = at["lineNumber"].as_u64()?.saturating_add(1);
    let column = at["columnNumber"].as_u64()?.saturating_add(1);
    Some(format!("{url}:{line}:{column}"))
}

fn exception(details: &Value) -> String {
    let text = details["text"].as_str().unwrap_or("Uncaught");
    let thrown = &details["exception"];
    if thrown.is_null() {
        return text.to_string();
    }
    let mut out = format!("{text} ");
    value(&mut out, thrown);
    out
}

/// The arguments of a call as text, as the console of a browser shows them: the first one may
/// say how the next ones are put into it (`%s`, `%d`, `%c` and so on).
fn message(args: &[Value]) -> String {
    let mut out = String::new();
    let mut rest = args.iter();
    if args.len() > 1
        && let Some(format) = args[0]["value"].as_str()
    {
        rest.next();
        fill(&mut out, format, &mut rest);
    }
    for arg in rest {
        if out.len() > MAX_TEXT_BYTES {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        value(&mut out, arg);
    }
    out
}

/// `format` with the values it asks for, which it takes from `args`.
fn fill(out: &mut String, format: &str, args: &mut std::slice::Iter<'_, Value>) {
    let mut chars = format.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        match chars.peek() {
            Some('%') => out.push('%'),
            Some('s' | 'd' | 'i' | 'f' | 'o' | 'O') if args.len() > 0 => {
                args.next().into_iter().for_each(|arg| value(out, arg));
            }
            // A style.
            Some('c') if args.len() > 0 => {
                args.next();
            }
            _ => {
                out.push('%');
                continue;
            }
        }
        chars.next();
    }
}

/// A logged value (`Runtime.RemoteObject`).
fn value(out: &mut String, object: &Value) {
    if let Some(text) = object["value"].as_str() {
        out.push_str(text);
    } else if object["preview"].is_object() && object["subtype"].as_str() != Some("error") {
        preview(out, &object["preview"], 0);
    } else if let Some(value) = object.get("value") {
        let _ = write!(out, "{value}");
    } else if let Some(text) = ["unserializableValue", "description", "type"]
        .iter()
        .find_map(|name| object[*name].as_str())
    {
        out.push_str(text);
    }
}

/// What Chromium tells of the parts of an object (`Runtime.ObjectPreview`).
fn preview(out: &mut String, object: &Value, depth: usize) {
    let is_list = object["subtype"].as_str() == Some("array");
    let name = object["description"].as_str().unwrap_or("Object");
    let properties = parts(object, "properties");
    let entries = parts(object, "entries");
    let is_plain = name == "Object";
    if depth > MAX_DEPTH || (properties.is_empty() && entries.is_empty() && !is_list && !is_plain) {
        out.push_str(name);
        return;
    }
    if !is_list && !is_plain {
        out.push_str(name);
        out.push(' ');
    }
    out.push(if is_list { '[' } else { '{' });
    let start = out.len();
    for property in properties {
        comma(out, start);
        let key = property["name"].as_str().unwrap_or_default();
        if !is_list || key.parse::<usize>().is_err() {
            let _ = write!(out, "{key}: ");
        }
        if property["valuePreview"].is_object() {
            preview(out, &property["valuePreview"], depth + 1);
        } else if property["type"].as_str() == Some("string") {
            let _ = write!(out, "{}", property["value"]);
        } else {
            out.push_str(property["value"].as_str().unwrap_or("…"));
        }
    }
    for entry in entries {
        comma(out, start);
        if entry["key"].is_object() {
            preview(out, &entry["key"], depth + 1);
            out.push_str(" => ");
        }
        preview(out, &entry["value"], depth + 1);
    }
    if object["overflow"].as_bool() == Some(true) {
        comma(out, start);
        out.push('…');
    }
    out.push(if is_list { ']' } else { '}' });
}

fn parts<'a>(object: &'a Value, name: &str) -> &'a [Value] {
    object[name].as_array().map_or(&[], Vec::as_slice)
}

/// A comma before every part but the first, which begins at `start`.
fn comma(out: &mut String, start: usize) {
    if out.len() > start {
        out.push_str(", ");
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use futures_util::SinkExt;
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;
    use trowser_browser::{ConsoleEntry, ConsoleStore};
    use trowser_session_models::TabId;

    use super::{message, note};
    use crate::CdpConnection;

    fn text(value: &str) -> Value {
        json!({ "type": "string", "value": value })
    }

    fn lines(consoles: &ConsoleStore, tab: &TabId) -> Vec<String> {
        let part = consoles.read(tab, None, 100, 100_000);
        part.entries.iter().flat_map(ConsoleEntry::lines).collect()
    }

    #[test]
    fn events_become_entries() {
        let (consoles, tab) = (ConsoleStore::default(), TabId::new("tab-1"));
        let console = consoles.tab(&tab);
        for frame in [
            json!({ "url": "about:blank" }),
            json!({ "url": "https://a.test/" }),
            json!({ "url": "https://ad.test/", "parentId": "1" }),
        ] {
            note(&console, "Page.frameNavigated", &json!({ "frame": frame }));
        }
        for method in ["log", "warning", "clear", "error", "endGroup", "debug"] {
            let call = json!({
                "type": method,
                "args": [text("\u{1b}[2J"), text(method)],
                "stackTrace": { "callFrames": [
                    { "url": "https://a.test/a.js", "lineNumber": 0, "columnNumber": 4 }
                ] },
            });
            note(&console, "Runtime.consoleAPICalled", &call);
        }
        let thrown = json!({ "exceptionDetails": {
            "text": "Uncaught (in promise)", "url": "https://a.test/", "lineNumber": 8,
            "columnNumber": 0,
            "exception": {
                "type": "object", "subtype": "error",
                "description": "TypeError: no\n    at f (https://a.test/:9:1)",
                "preview": { "description": "TypeError: no", "properties": [] },
            },
        } });
        note(&console, "Runtime.exceptionThrown", &thrown);
        assert_eq!(
            lines(&consoles, &tab),
            [
                "> https://a.test/",
                "I \\x1b[2J log",
                "  at https://a.test/a.js:1:5",
                "W \\x1b[2J warning",
                "  at https://a.test/a.js:1:5",
                "E \\x1b[2J error",
                "  at https://a.test/a.js:1:5",
                "D \\x1b[2J debug",
                "  at https://a.test/a.js:1:5",
                "E Uncaught (in promise) TypeError: no",
                "  |     at f (https://a.test/:9:1)",
                "  at https://a.test/:9:1",
            ]
        );
    }

    #[test]
    fn events_without_what_they_should_have_do_no_harm() {
        let (consoles, tab) = (ConsoleStore::default(), TabId::new("tab-1"));
        for params in [Value::Null, json!([]), json!({ "args": 1, "frame": 2 })] {
            for method in [
                "Runtime.consoleAPICalled",
                "Runtime.exceptionThrown",
                "Page.frameNavigated",
                "x",
            ] {
                note(&consoles.tab(&tab), method, &params);
            }
        }
        assert_eq!(lines(&consoles, &tab).last().unwrap(), "E Uncaught");
    }

    /// A page that logs while nobody asks anything of it.
    #[tokio::test]
    async fn an_idle_page_is_caught_up_with() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let browser = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            for n in 0..200 {
                let event = json!({ "method": "Runtime.consoleAPICalled", "params": {
                    "type": "log", "args": [text(&n.to_string())],
                } });
                let event = Message::Text(event.to_string().into());
                socket.send(event).await.unwrap();
            }
            socket
        });
        let (consoles, tab) = (ConsoleStore::default(), TabId::new("tab-1"));
        let mut page = CdpConnection::connect(&url).await.unwrap();
        page.console = Some(consoles.tab(&tab));
        let _socket = browser.await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while consoles.read(&tab, None, 1000, 100_000).entries.len() < 200 {
            assert!(Instant::now() < deadline);
            page.catch_up().await.unwrap();
        }
        // It does not wait when there is nothing.
        let started = Instant::now();
        page.catch_up().await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        let part = consoles.read(&tab, None, 1, 1000);
        assert_eq!(part.entries[0].text, "199");
    }

    #[test]
    fn arguments_are_put_together() {
        let number = |n: i32| json!({ "type": "number", "value": n, "description": n.to_string() });
        let undefined = json!({ "type": "undefined" });
        let nan = json!({ "type": "number", "unserializableValue": "NaN" });
        let null = json!({ "type": "object", "subtype": "null", "value": null });
        assert_eq!(message(&[]), "");
        assert_eq!(message(&[text("100%s")]), "100%s");
        assert_eq!(message(&[text("a"), number(1), undefined]), "a 1 undefined");
        assert_eq!(message(&[nan, null]), "NaN null");
        let styled = [
            text("%cbig%c %s: 100%% %d%"),
            text("x"),
            text("y"),
            text("n"),
            number(3),
            text("more"),
        ];
        assert_eq!(message(&styled), "big n: 100% 3% more");
        assert_eq!(message(&[text("%s %s %x"), text("one")]), "one %s %x");
    }

    #[test]
    fn objects_show_what_is_told_of_them() {
        let object = json!({ "type": "object", "description": "Object", "preview": {
            "type": "object", "description": "Object", "overflow": true, "properties": [
                { "name": "a", "type": "number", "value": "1" },
                { "name": "b", "type": "string", "value": "x\"y" },
                { "name": "c", "type": "object", "subtype": "array", "value": "Array(2)" },
            ],
        } });
        let list = json!({ "type": "object", "subtype": "array", "preview": {
            "type": "object", "subtype": "array", "description": "Array(1)", "properties": [
                { "name": "0", "type": "number", "value": "7" },
            ],
        } });
        let map = json!({ "type": "object", "preview": {
            "type": "object", "subtype": "map", "description": "Map(1)", "properties": [],
            "entries": [{
                "key": { "type": "string", "description": "k", "properties": [] },
                "value": { "type": "number", "description": "2", "properties": [] },
            }],
        } });
        assert_eq!(
            message(&[object, list, map]),
            r#"{a: 1, b: "x\"y", c: Array(2), …} [7] Map(1) {k => 2}"#
        );
    }
}
