//! Back and Forward go to the pages that were left, as they were left.
#![cfg(all(
    feature = "native-engine",
    any(feature = "native-scripts", feature = "native-scripts-quickjs")
))]

use std::time::Duration;

use bmux_html::HtmlEngine;
use trowser_browser_native::{
    ContentKind, FetchedDocument, HistoryMode, NativeBackendConfig, NativeBrowser,
};
use trowser_session_models::TabId;

/// A page that says what happened to it.
const SOURCE: &str = "<p id=log></p><script>
    const tell = (text) => { document.getElementById('log').textContent += `[${text}]`; };
    tell(location.pathname);
    addEventListener('pageshow', (event) => { if (event.persisted) tell('back'); });
    addEventListener('popstate', () => tell(`pop ${location.pathname}`));
</script>";

fn browser(kept_pages: usize) -> NativeBrowser {
    let config = NativeBackendConfig {
        kept_pages,
        ..NativeBackendConfig::default()
    };
    NativeBrowser::with_engine(HtmlEngine::native(), &config).expect("native")
}

fn tab() -> TabId {
    TabId::new("tab")
}

fn text(page: &trowser_render::SemanticPage) -> String {
    page.blocks
        .iter()
        .map(trowser_render::Block::plain_text)
        .collect()
}

/// Shows a page with `script`, all of which is there.
fn open_with(native: &NativeBrowser, name: &str, script: &str, headers: &[(&str, &str)]) {
    let document = FetchedDocument {
        headers: (headers.iter())
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect(),
        address: None,
        url: format!("https://site.test/{name}"),
        status: 200,
        kind: ContentKind::Html,
        source: format!("{SOURCE}<script>{script}</script>"),
    };
    (native.commit(&tab(), &document, HistoryMode::Push, None)).expect("commit");
    native.tick(&tab()).expect("tick");
}

fn open(native: &NativeBrowser, name: &str) {
    open_with(native, name, "", &[]);
}

/// The text of the page `delta` entries away; `None` if it has to be loaded.
fn go(native: &NativeBrowser, delta: isize) -> Option<String> {
    let page = native.traverse(&tab(), delta, None).expect("traverse")?;
    Some(text(&page))
}

fn url(native: &NativeBrowser) -> String {
    native.current_url(&tab()).expect("a URL")
}

#[test]
fn a_page_that_was_left_is_as_it_was() {
    let native = browser(4);
    open(&native, "a");
    open(&native, "b");
    assert_eq!(go(&native, -1).as_deref(), Some("[/a][back]"));
    assert_eq!(url(&native), "https://site.test/a");
    assert_eq!(go(&native, 1).as_deref(), Some("[/b][back]"));
    assert_eq!(go(&native, 1), None);
    assert_eq!(go(&native, -1).as_deref(), Some("[/a][back][back]"));
    // It goes on somewhere else: there is no way forward any more, and nothing kept for it.
    open(&native, "c");
    assert!(native.history_entry(&tab(), 1).is_none());
    assert_eq!(native.forget_kept_pages(Duration::MAX), 1);
    native.close_tab(&tab());
    assert_eq!(native.forget_kept_pages(Duration::MAX), 0);
}

#[test]
fn entries_that_a_page_made_itself_are_gone_to_in_it() {
    let native = browser(4);
    open(&native, "a");
    open_with(
        &native,
        "b",
        "history.pushState(null, '', '/b1'); history.pushState(null, '', '/b2');",
        &[],
    );
    assert_eq!(go(&native, -1).as_deref(), Some("[/b][pop /b1]"));
    assert_eq!(url(&native), "https://site.test/b1");
    open(&native, "c");
    // Further back than where the page was left.
    assert_eq!(
        go(&native, -2).as_deref(),
        Some("[/b][pop /b1][back][pop /b]")
    );
    assert_eq!(url(&native), "https://site.test/b");
    let back = native.history_entry(&tab(), -1).expect("an entry");
    assert_eq!(back, (0, "https://site.test/a".to_string()));
    let forward = native.history_entry(&tab(), 3).expect("an entry");
    assert_eq!(forward, (4, "https://site.test/c".to_string()));
    assert_eq!(go(&native, -1).as_deref(), Some("[/a][back]"));
    assert_eq!(go(&native, 4).as_deref(), Some("[/c][back]"));
}

#[test]
fn some_pages_are_loaded_again() {
    // None are kept, or others took the place.
    let native = browser(0);
    open(&native, "a");
    open(&native, "b");
    assert_eq!(go(&native, -1), None);
    let native = browser(1);
    for name in ["a", "b", "c"] {
        open(&native, name);
    }
    assert_eq!(go(&native, -2), None);
    assert_eq!(url(&native), "https://site.test/c");
    assert_eq!(go(&native, -1).as_deref(), Some("[/b][back]"));
    // Those that were left long ago.
    let native = browser(4);
    open(&native, "a");
    open(&native, "b");
    assert_eq!(native.forget_kept_pages(Duration::ZERO), 0);
    assert_eq!(go(&native, -1), None);
    // Those whose server does not want them kept, and those that do not expect it.
    for (script, headers) in [
        ("", &[("Cache-Control", "private, no-store")][..]),
        ("addEventListener('unload', () => {})", &[]),
    ] {
        let native = browser(4);
        open_with(&native, "a", script, headers);
        open(&native, "b");
        assert_eq!(go(&native, -1), None, "{script} {headers:?}");
    }
}

#[test]
fn a_tab_that_slept_still_has_its_history() {
    let native = browser(4);
    open(&native, "a");
    open(&native, "b");
    assert!(native.sleep_tab(&tab()));
    assert_eq!(go(&native, -1), None);
    let back = native.history_entry(&tab(), -1).expect("an entry");
    assert_eq!(back, (0, "https://site.test/a".to_string()));
    assert_eq!(url(&native), "https://site.test/b");
}

#[test]
fn a_page_that_loads_again_has_its_state() {
    let native = browser(0);
    let script =
        "tell(`${history.length} ${JSON.stringify(history.state)} ${history.scrollRestoration}`);";
    open_with(&native, "a", script, &[]);
    open_with(
        &native,
        "b",
        "history.replaceState({ at: new Date(5), list: [1, 2] }, ''); history.scrollRestoration = 'manual';
         history.pushState('second', '', 'b2');",
        &[],
    );
    native.scrolled_to(&tab(), 7);
    open_with(&native, "c", script, &[]);
    let shown = |name: &str, entry: isize| {
        let (index, url) = native.history_entry(&tab(), entry).expect("an entry");
        assert_eq!(url, format!("https://site.test/{name}"));
        let document = FetchedDocument {
            headers: Vec::new(),
            address: None,
            url,
            status: 200,
            kind: ContentKind::Html,
            source: format!("{SOURCE}<script>{script}</script>"),
        };
        let mode = HistoryMode::Traverse(index);
        text(&(native.commit(&tab(), &document, mode, None)).expect("commit"))
    };
    assert_eq!(shown("c", 0), "[/c][4 null auto]");
    assert_eq!(shown("b2", -1), "[/b2][4 \"second\" manual]");
    assert_eq!(native.restored_row(&tab(), 7), 0);
    assert!(native.sleep_tab(&tab()));
    let first = "[/b][4 {\"at\":\"1970-01-01T00:00:00.005Z\",\"list\":[1,2]} manual]";
    assert_eq!(shown("b", -1), first);
    assert_eq!(shown("a", -1), "[/a][4 null auto]");
    assert_eq!(native.restored_row(&tab(), 7), 7);
}
