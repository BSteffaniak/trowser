//! A page that passes its memory bound outside the script heap (`page_memory_mb`).

use std::time::Duration;

use trowser_ipc::{Request, Response, SettleState, ViewportHint};
use trowser_session_models::TabId;

use crate::fallback::notice;
use crate::harness::{Daemon, wait_until};
use crate::settle::{ask, output, socket};

/// `native_fallback` off: these tabs stay native whatever happens to them.
fn config(page_memory_mb: u64) -> String {
    format!(
        "[browser]\nbackend = \"native\"\nnative_fallback = false\n\
         [resources]\npage_memory_mb = {page_memory_mb}\n"
    )
}

/// Holds 40 MiB of text from a timer, having shown "growing"; then shows "all of it".
const LONG: &str = "<title>Long</title><p>kept</p><p id=out>early</p><p id=text hidden></p>\
     <p><a href='good.html'>a link</a></p><script>\
     const show = (text) => { document.getElementById('out').textContent = text; };\
     setTimeout(() => { show('growing'); const mib = 'x'.repeat(1 << 20);\
     for (let i = 0; i < 40; i++) document.getElementById('text').append(mib);\
     show('all of it'); }, 1);</script>";

/// What `tab` shows now.
fn shown(daemon: &Daemon, tab: &str) -> String {
    let request = Request::Snapshot {
        tab_id: TabId::new(tab),
        viewport: None,
    };
    let answer = ask(&socket(&daemon.root), &request);
    let Some(Response::Snapshot { page }) = answer else {
        panic!("{answer:?}");
    };
    format!("{:?}", page.blocks)
}

#[test]
fn a_page_past_its_memory_bound_keeps_what_it_showed() {
    let daemon = Daemon::start("pagemem", &config(16));
    let good = daemon.page(
        "good.html",
        "<title>Good</title><p id=out>early</p><script>\
         setTimeout(() => { document.getElementById('out').textContent = 'fine'; }, 1);</script>",
    );
    let long = daemon.page("long.html", LONG);
    output(&daemon, &["open", "--non-interactive", &good]);

    let stopped = |text: &str| {
        text.contains("kept") && text.contains("growing") && !text.contains("all of it")
    };
    let (text, note) = output(&daemon, &["open", "--non-interactive", &long]);
    assert!(stopped(&text), "{text}");
    assert!(note.contains("scripts were stopped"), "{note}");
    // Its scripts are stopped: nothing is due.
    let request = Request::Settle {
        tab_id: Some(TabId::new("tab-1")),
        max_wait_ms: 9000,
    };
    let answer = ask(&socket(&daemon.root), &request);
    let Some(Response::Settled { state, waited_ms }) = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(state, SettleState::Settled);
    assert!(Duration::from_millis(waited_ms.into()) < Duration::from_millis(200));

    // The others still work, and so does its own tab: it is switched to, read, loaded again
    // (its scripts run again), left by its link, and closed.
    assert!(shown(&daemon, "tab-0").contains("fine"));
    let (text, _) = output(&daemon, &["open", "--non-interactive", &good]);
    assert!(text.contains("fine"), "{text}");
    output(&daemon, &["tabs", "switch", "tab-1"]);
    assert!(stopped(&shown(&daemon, "tab-1")));
    let answer = ask(&socket(&daemon.root), &Request::Reload { viewport: None });
    assert!(!matches!(answer, None | Some(Response::Error { .. })));
    ask(&socket(&daemon.root), &request);
    let text = shown(&daemon, "tab-1");
    assert!(stopped(&text), "{text}");
    output(&daemon, &["follow", "1"]);
    ask(&socket(&daemon.root), &request);
    assert!(shown(&daemon, "tab-1").contains("fine"));
    assert_eq!(notice(&daemon), "");
    output(&daemon, &["tabs", "close", "tab-1"]);
    let list = output(&daemon, &["tabs", "list"]).0;
    assert!(list.contains("tab-0") && !list.contains("tab-1"), "{list}");
    output(&daemon, &["status"]);
}

#[test]
fn zero_is_no_memory_bound() {
    let daemon = Daemon::start("pagemem0", &config(0));
    let long = daemon.page("long.html", LONG);
    let (text, _) = output(&daemon, &["open", "--non-interactive", &long]);
    assert!(text.contains("all of it"), "{text}");
}

#[test]
fn a_client_showing_the_layout_is_told_once() {
    let daemon = Daemon::start("pagememv", &config(16));
    // (Later than `open` waits for, and nothing it shows changes.)
    let page = daemon.page(
        "later.html",
        "<title>Later</title><p>kept</p><script>setTimeout(() => {\
         const kept = [], mib = 'x'.repeat(1 << 20);\
         for (let i = 0; i < 40; i++) {\
         kept.push(document.createElement('p')); kept[i].title = mib + i; } }, 1500);</script>",
    );
    let (text, note) = output(&daemon, &["open", "--non-interactive", &page]);
    assert!(text.contains("kept"), "{text}");
    assert_eq!(note, "");
    let request = Request::VisualSnapshot {
        viewport: ViewportHint::from_terminal_cells(60, 20),
        base: None,
        find: None,
        images: None,
    };
    let told = || match ask(&socket(&daemon.root), &request) {
        Some(Response::Visual(update)) => update.notice,
        answer => panic!("{answer:?}"),
    };
    let mut notice = None;
    wait_until("the client is told", || {
        notice = told();
        notice.is_some()
    });
    assert!(notice.is_some_and(|notice| notice.contains("scripts were stopped")));
    assert_eq!(told(), None);
}
