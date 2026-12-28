//! Visual page mode on the native engine: the cell layout of a hosted
//! document, and input dispatched to it.

use bmux_html::HtmlEngine;
use bmux_html::models::{Activation, CellPoint, InputEvent, Modifiers, TextRunKind};
use trowser_browser_native::{
    ContentKind, FetchedDocument, HistoryMode, NativeBackendConfig, NativeBrowser,
    SubresourcePolicy,
};
use trowser_session_models::TabId;

const PAGE: &str = r#"<!doctype html>
<html><head><title>Visual</title></head>
<body>
<h1>Visual mode</h1>
<p>Read <a href="/next.html">the next page</a> or search.</p>
<form action="/search"><input name="q" value=""></form>
<p style="position:absolute; left:-9999px">Skip</p>
<p>Escape: \u{1b}[2J stays out.</p>
</body></html>"#;

fn hosted() -> (NativeBrowser, TabId) {
    let config = NativeBackendConfig {
        scripts: false,
        subresources: SubresourcePolicy {
            local: false,
            network: false,
            block_images: false,
            block_fonts: false,
        },
        ..NativeBackendConfig::default()
    };
    let native = NativeBrowser::with_engine(HtmlEngine::native(), &config).expect("native");
    let tab = TabId::new("tab-0");
    let document = FetchedDocument {
        headers: Vec::new(),
        address: None,
        url: "https://fixtures.test/visual.html".to_string(),
        status: 200,
        kind: ContentKind::Html,
        // Enough rows below the form for several bands.
        source: PAGE.replace("\\u{1b}", "\u{1b}").replace(
            "</body>",
            &format!("{}</body>", "<p>Filler paragraph.</p>\n".repeat(80)),
        ),
    };
    native
        .commit(&tab, &document, HistoryMode::Push, None)
        .expect("commit");
    (native, tab)
}

fn text(snapshot: &bmux_html::models::LayoutSnapshot) -> String {
    snapshot
        .runs
        .iter()
        .filter(|run| run.kind == TextRunKind::Content)
        .map(|run| run.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn the_visual_layout_is_sanitized_page_text_on_cells() {
    let (native, tab) = hosted();
    let snapshot = native.visual_layout(&tab, 60, 20).expect("layout");
    assert_eq!(snapshot.title.as_deref(), Some("Visual"));
    let text = text(&snapshot);
    assert!(text.contains("Visual mode"), "{text}");
    assert!(!text.chars().any(char::is_control), "{text:?}");
    assert!(!snapshot.links.is_empty());
    assert!(!snapshot.bands.is_empty());
}

#[test]
fn clicking_a_link_reports_where_to_navigate() {
    let (native, tab) = hosted();
    let snapshot = native.visual_layout(&tab, 60, 20).expect("layout");
    let link = &snapshot.links[0];
    let rect = link.rects[0];
    let outcome = native
        .dispatch(
            &tab,
            InputEvent::Click {
                point: CellPoint::new(rect.col, rect.row),
            },
        )
        .expect("dispatch");
    assert!(
        outcome.activations.iter().any(|activation| matches!(
            activation,
            Activation::Link { href, .. } if href == "https://fixtures.test/next.html"
        )),
        "{outcome:?}"
    );
}

#[test]
fn typing_into_a_focused_field_changes_only_its_band() {
    let (native, tab) = hosted();
    let before = native.visual_layout(&tab, 60, 20).expect("layout");
    let input = before
        .focusables
        .iter()
        .find(|target| target.role == bmux_html::models::FocusRole::Input)
        .expect("input focus target")
        .node;
    native
        .dispatch(&tab, InputEvent::Focus { node: Some(input) })
        .expect("focus");
    for key in ["h", "i"] {
        native
            .dispatch(
                &tab,
                InputEvent::Key {
                    key: key.to_string(),
                    modifiers: Modifiers::default(),
                },
            )
            .expect("key");
    }
    let after = native.visual_layout(&tab, 60, 20).expect("layout");
    let changed = after.changed_bands(&before);
    assert!(!changed.is_empty(), "typing changed nothing");
    assert!(
        changed.len() < after.bands.len(),
        "every band changed: {changed:?}"
    );
    let outcome = native
        .dispatch(
            &tab,
            InputEvent::Key {
                key: "Enter".to_string(),
                modifiers: Modifiers::default(),
            },
        )
        .expect("enter");
    assert!(
        outcome.activations.iter().any(|activation| matches!(
            activation,
            Activation::Submit { fields, .. } if fields.iter().any(|(name, value)| name == "q" && value == "hi")
        )),
        "{outcome:?}"
    );
}

/// A page whose text continues inside a short scroll pane.
fn hosted_pane(items: &str) -> (NativeBrowser, TabId) {
    let config = NativeBackendConfig {
        scripts: false,
        subresources: SubresourcePolicy {
            local: false,
            network: false,
            block_images: false,
            block_fonts: false,
        },
        ..NativeBackendConfig::default()
    };
    let native = NativeBrowser::with_engine(HtmlEngine::native(), &config).expect("native");
    let tab = TabId::new("tab-0");
    let document = FetchedDocument {
        headers: Vec::new(),
        address: None,
        url: "https://fixtures.test/pane.html".to_string(),
        status: 200,
        kind: ContentKind::Html,
        source: format!(
            "<!doctype html><title>Pane</title><h1>Docs</h1>\
             <div id=\"pane\" style=\"overflow:auto; height:5em\">{items}</div><p>After the pane.</p>"
        ),
    };
    native
        .commit(&tab, &document, HistoryMode::Push, None)
        .expect("commit");
    (native, tab)
}

#[test]
fn find_reaches_into_a_scroll_pane_and_reveals_the_match() {
    let filler = "<p>Pane line.</p>".repeat(30);
    let (native, tab) = hosted_pane(&format!("{filler}<p>The buried needle.</p>"));
    let snapshot = native.visual_layout(&tab, 60, 20).expect("layout");
    assert!(
        !text(&snapshot).contains("needle"),
        "the pane clips the match at first"
    );
    let found = native.find(&tab, "needle").expect("find");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(!found[0].shown(), "the pane must scroll to show it");
    let (context, source) = (found[0].found.context, found[0].found.source.clone());

    let rect = native
        .reveal_match(&tab, "needle", context, &source)
        .expect("reveal")
        .expect("the match's cells");
    let snapshot = native.visual_layout(&tab, 60, 20).expect("layout");
    assert!(text(&snapshot).contains("needle"), "{}", text(&snapshot));
    let pane = snapshot
        .scroll_containers
        .iter()
        .find(|pane| pane.offset.row > 0)
        .expect("the pane scrolled");
    assert!(
        pane.rect.row <= rect.row && rect.row < pane.rect.row + pane.rect.height,
        "{rect:?} inside {:?}",
        pane.rect
    );
    let found = native.find(&tab, "needle").expect("find");
    assert!(found[0].shown(), "{found:?}");
    assert_eq!(found[0].found.rects.first().map(|r| r.row), Some(rect.row));
}
