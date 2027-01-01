//! What pages store is there for the next page, the next tab and the next start.
#![cfg(all(
    feature = "native-engine",
    any(feature = "native-scripts", feature = "native-scripts-quickjs")
))]

use std::path::Path;

use bmux_html::HtmlEngine;
use trowser_browser_native::{
    ContentKind, FetchedDocument, HistoryMode, NativeBackendConfig, NativeBrowser,
};
use trowser_session_models::TabId;

/// A page that shows what is stored, and counts itself in both storages.
const SOURCE: &str = "<p id=log></p><script>
    for (const storage of [localStorage, sessionStorage]) {
        storage.visits = Number(storage.visits || 0) + 1;
        document.getElementById('log').textContent += `[${storage.visits}]`;
    }
</script>";

fn browser(directory: Option<&Path>) -> NativeBrowser {
    let config = NativeBackendConfig {
        local_storage_dir: directory.map(Path::to_path_buf),
        ..NativeBackendConfig::default()
    };
    NativeBrowser::with_engine(HtmlEngine::native(), &config).expect("native")
}

/// What a page of `site` shows in `tab`.
fn visit(native: &NativeBrowser, tab: &str, site: &str) -> String {
    let document = FetchedDocument {
        headers: Vec::new(),
        address: None,
        url: format!("https://{site}/page"),
        status: 200,
        kind: ContentKind::Html,
        source: SOURCE.to_string(),
    };
    let tab = TabId::new(tab);
    (native.commit(&tab, &document, HistoryMode::Push, None)).expect("commit");
    native.tick(&tab).expect("tick");
    let page = native.extract(&tab, None).expect("extract");
    (page.blocks.iter().map(trowser_render::Block::plain_text)).collect()
}

#[test]
fn pages_find_what_others_of_their_site_and_tab_stored() {
    let native = browser(None);
    assert_eq!(visit(&native, "one", "a.test"), "[1][1]");
    assert_eq!(visit(&native, "one", "a.test"), "[2][2]");
    assert_eq!(visit(&native, "one", "b.test"), "[1][1]");
    assert_eq!(visit(&native, "two", "a.test"), "[3][1]");
    // A tab that slept still has its session; one that another opened has a copy.
    native.sleep_tab(&TabId::new("one"));
    assert_eq!(visit(&native, "one", "a.test"), "[4][3]");
    native.open_from(&TabId::new("one"), &TabId::new("three"));
    assert_eq!(visit(&native, "three", "a.test"), "[5][4]");
    assert_eq!(visit(&native, "one", "a.test"), "[6][4]");
    native.close_tab(&TabId::new("one"));
    assert_eq!(visit(&native, "one", "a.test"), "[7][1]");
}

#[test]
fn local_storage_is_there_after_a_restart() {
    let root = std::env::temp_dir().join(format!("trowser-restart-{}", std::process::id()));
    for visits in 1..=2 {
        let native = browser(Some(&root));
        assert_eq!(
            visit(&native, "one", "a.test"),
            format!("[{visits}][1]"),
            "visit {visits}"
        );
    }
    std::fs::remove_dir_all(&root).expect("clean up");
}
