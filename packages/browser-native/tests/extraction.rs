//! Native extraction of the fixture pages in `tests/fixtures/pages`.
//!
//! Each HTML fixture is loaded into the native engine at
//! `https://fixtures.test/<name>.html` (scripts off, no subresources) and the
//! extracted page is compared with the CDP capture `<name>.json` by its
//! outline: every block's kind, region, containers and text. Where the native
//! engine legitimately differs, `<name>.native.outline.txt` records the
//! native outline instead. Set `TROWSER_UPDATE_SNAPSHOTS=1` to rewrite those.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use bmux_html::HtmlEngine;
use trowser_browser_native::{
    ContentKind, FetchedDocument, HistoryMode, NativeBackendConfig, NativeBrowser,
    SubresourcePolicy,
};
use trowser_render::{
    BlockKind, Container, ControlKind, SemanticPage, SemanticRegion, SemanticViewport, runs_text,
};
use trowser_session_models::TabId;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/pages")
}

fn browser() -> NativeBrowser {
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
    NativeBrowser::with_engine(HtmlEngine::native(), &config).expect("native browser")
}

fn extract(name: &str) -> SemanticPage {
    let source = std::fs::read_to_string(fixtures().join(format!("{name}.html"))).expect("fixture");
    let document = FetchedDocument {
        headers: Vec::new(),
        address: None,
        url: format!("https://fixtures.test/{name}.html"),
        status: 200,
        kind: ContentKind::Html,
        source,
    };
    browser()
        .commit(
            &TabId::new("tab-0"),
            &document,
            HistoryMode::Push,
            Some(SemanticViewport::from_terminal_cells(100, 40)),
        )
        .expect("extract fixture")
}

fn cdp(name: &str) -> SemanticPage {
    let json = std::fs::read_to_string(fixtures().join(format!("{name}.json"))).expect("capture");
    serde_json::from_str(&json).expect("page model")
}

/// One line per block: region, containers, kind and text.
fn outline(page: &SemanticPage) -> String {
    let mut out = String::new();
    for block in &page.blocks {
        let containers = block
            .containers
            .iter()
            .map(|container| match container {
                Container::ListItem { marker, .. } => format!("li({marker})"),
                Container::Quote => "quote".to_string(),
                Container::Indent => "indent".to_string(),
            })
            .collect::<Vec<_>>()
            .join("/");
        let kind = match &block.kind {
            BlockKind::Heading { level, runs } => format!("h{level} {}", runs_text(runs)),
            BlockKind::Paragraph { runs } => format!("p {}", runs_text(runs)),
            BlockKind::Code { text, language } => {
                format!(
                    "code[{}] {}",
                    language.as_deref().unwrap_or(""),
                    text.replace('\n', "⏎")
                )
            }
            BlockKind::Table(table) => format!(
                "table {} rows; {}",
                table.rows.len(),
                block.plain_text().replace('\n', " | ")
            ),
            BlockKind::Rule => "hr".to_string(),
            BlockKind::Image(image) => format!("img {}", image.alt),
            BlockKind::Media(media) => format!("media {} {}", media.kind.label(), media.label),
            BlockKind::Control(control) => format!(
                "control {:?} {:?} value={:?} checked={:?}",
                control.kind, control.label, control.value, control.checked
            ),
            BlockKind::Disclosure { runs, open, .. } => {
                format!("details open={open} {}", runs_text(runs))
            }
        };
        let _ = writeln!(out, "{:?} [{containers}] {kind}", block.region);
    }
    out
}

/// The native outline must match the CDP capture's, or the recorded
/// native outline where the engines legitimately differ.
fn check(name: &str) {
    let native = outline(&extract(name));
    let expected_cdp = outline(&cdp(name));
    let path = fixtures().join(format!("{name}.native.outline.txt"));
    if std::env::var_os("TROWSER_UPDATE_SNAPSHOTS").is_some() && native != expected_cdp {
        std::fs::write(&path, &native).expect("write outline");
        return;
    }
    if native == expected_cdp {
        assert!(
            !path.exists(),
            "{} is stale: the native outline now matches CDP; delete it",
            path.display()
        );
        return;
    }
    let recorded = std::fs::read_to_string(&path).unwrap_or_default();
    assert_eq!(
        native,
        recorded,
        "native outline of {name} differs from CDP and from {}; rerun with \
         TROWSER_UPDATE_SNAPSHOTS=1 to accept\n--- cdp\n{expected_cdp}",
        path.display()
    );
}

#[test]
fn article() {
    check("article");
}

#[test]
fn news() {
    check("news");
}

#[test]
fn docs() {
    check("docs");
}

#[test]
fn form() {
    check("form");
}

#[test]
fn modern() {
    check("modern");
}

#[test]
fn article_regions_links_and_structure() {
    let page = extract("article");
    assert_eq!(page.title, "Teletype terminal - Fixture Encyclopedia");
    assert_eq!(page.url, "https://fixtures.test/article.html");
    assert_eq!(
        page.viewport,
        Some(SemanticViewport::from_terminal_cells(100, 40))
    );
    assert!(page.has_main_region());
    let regions = page
        .blocks
        .iter()
        .map(|block| block.region)
        .collect::<Vec<_>>();
    for region in [
        SemanticRegion::Header,
        SemanticRegion::Navigation,
        SemanticRegion::Main,
        SemanticRegion::Footer,
    ] {
        assert!(regions.contains(&region), "{region:?} missing");
    }
    // The skip link (far off-screen) and the screen-reader-only note are hidden.
    let text = page
        .blocks
        .iter()
        .map(trowser_render::Block::plain_text)
        .collect::<String>();
    assert!(!text.contains("Jump to content"), "{text}");
    assert!(!text.contains("Note:"), "{text}");
    let links = page.links();
    assert!(
        links
            .iter()
            .any(|link| link.url == "https://fixtures.test/wiki/Serial_line")
    );
    assert!(
        links
            .iter()
            .any(|link| link.url == "https://fixtures.test/article.html#note1")
    );
    assert!(page.blocks.iter().any(|block| matches!(
        &block.kind,
        BlockKind::Code { language: Some(language), .. } if language == "text"
    )));
    assert!(
        page.blocks
            .iter()
            .any(|block| matches!(&block.kind, BlockKind::Table(_)))
    );
    // Block geometry comes from the engine's layout.
    assert!(
        page.blocks
            .iter()
            .any(|block| block.layout.is_some_and(|layout| layout.is_non_empty()))
    );
}

#[test]
fn block_ids_are_unique_and_stable_across_extractions() {
    let browser = browser();
    let tab = TabId::new("tab-0");
    let source = std::fs::read_to_string(fixtures().join("docs.html")).unwrap();
    let document = FetchedDocument {
        headers: Vec::new(),
        address: None,
        url: "https://fixtures.test/docs.html".to_string(),
        status: 200,
        kind: ContentKind::Html,
        source,
    };
    let first = browser
        .commit(&tab, &document, HistoryMode::Push, None)
        .unwrap();
    let second = browser
        .extract(&tab, Some(SemanticViewport::from_terminal_cells(60, 20)))
        .unwrap();
    let ids = |page: &SemanticPage| page.blocks.iter().map(|block| block.id).collect::<Vec<_>>();
    let unique = ids(&first)
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(unique.len(), first.blocks.len(), "block ids must be unique");
    assert_eq!(ids(&first), ids(&second));
}

#[test]
fn disclosures_toggle_and_controls_take_input() {
    let browser = browser();
    let tab = TabId::new("tab-0");
    let source = std::fs::read_to_string(fixtures().join("docs.html")).unwrap();
    let document = FetchedDocument {
        headers: Vec::new(),
        address: None,
        url: "https://fixtures.test/docs.html".to_string(),
        status: 200,
        kind: ContentKind::Html,
        source,
    };
    let page = browser
        .commit(&tab, &document, HistoryMode::Push, None)
        .unwrap();
    let (action, open) = page
        .blocks
        .iter()
        .find_map(|block| match &block.kind {
            BlockKind::Disclosure {
                action_id: Some(action),
                open,
                runs,
            } if runs_text(runs).contains("Why") => Some((action.clone(), *open)),
            _ => None,
        })
        .expect("closed disclosure");
    assert!(!open);
    assert_eq!(
        browser.activate(&tab, &action).unwrap(),
        trowser_browser_native::Activation::Changed
    );
    let page = browser.extract(&tab, None).unwrap();
    let text = page
        .blocks
        .iter()
        .map(trowser_render::Block::plain_text)
        .collect::<Vec<_>>();
    assert!(
        text.iter()
            .any(|text| text.contains("keeps scrolling cheap")),
        "{text:?}"
    );

    let source = std::fs::read_to_string(fixtures().join("form.html")).unwrap();
    let document = FetchedDocument {
        headers: Vec::new(),
        address: None,
        url: "https://fixtures.test/form.html".to_string(),
        status: 200,
        kind: ContentKind::Html,
        source,
    };
    let page = browser
        .commit(&tab, &document, HistoryMode::Push, None)
        .unwrap();
    let control = |page: &SemanticPage, kind: ControlKind| {
        page.blocks
            .iter()
            .find_map(|block| match &block.kind {
                BlockKind::Control(control) if control.kind == kind => Some(control.clone()),
                _ => None,
            })
            .unwrap()
    };
    let name = control(&page, ControlKind::TextInput);
    browser
        .input_text(&tab, name.action_id.as_ref().unwrap(), "Grace")
        .unwrap();
    let terms = control(&page, ControlKind::Checkbox);
    assert_eq!(terms.checked, Some(false));
    browser
        .activate(&tab, terms.action_id.as_ref().unwrap())
        .unwrap();
    let page = browser.extract(&tab, None).unwrap();
    assert_eq!(control(&page, ControlKind::TextInput).value, "Grace");
    assert_eq!(control(&page, ControlKind::Checkbox).checked, Some(true));
    // The password's value is never extracted.
    assert_eq!(control(&page, ControlKind::Password).value, "");
    // History: back returns to the docs page.
    assert_eq!(
        browser
            .history_entry(&tab, -1)
            .map(|(_, url)| url)
            .as_deref(),
        Some("https://fixtures.test/docs.html")
    );
}

#[test]
fn page_text_is_sanitized() {
    let browser = browser();
    let document = FetchedDocument {
        headers: Vec::new(),
        address: None,
        url: "https://fixtures.test/escape.html".to_string(),
        status: 200,
        kind: ContentKind::Html,
        source: "<title>T\u{1b}]0;x\u{7}</title><h1>Hi\u{1b}[31m</h1><p><a href='/a\u{1b}'>l\u{9b}2J</a></p>"
            .to_string(),
    };
    let page = browser
        .commit(&TabId::new("tab-0"), &document, HistoryMode::Push, None)
        .unwrap();
    let json = serde_json::to_string(&page).unwrap();
    assert!(
        !json.contains("\\u001b") && !json.contains("\\u0007") && !json.contains('\u{9b}'),
        "{json}"
    );
    assert!(json.contains("Hi[31m"), "{json}");
}

/// Prints the native page of `TROWSER_FIXTURE` (default `article`) with
/// block geometry, for debugging extraction differences.
#[test]
#[ignore = "debugging aid"]
fn dump_fixture() {
    let name = std::env::var("TROWSER_FIXTURE").unwrap_or_else(|_| "article".to_string());
    let page = extract(&name);
    for (block, line) in page.blocks.iter().zip(outline(&page).lines()) {
        let layout = block.layout.map_or_else(String::new, |layout| {
            format!(
                "@{},{} {}x{}",
                layout.x, layout.y, layout.width, layout.height
            )
        });
        println!("{:>4} {layout:<24} {line}", block.id.0);
    }
}

/// List markers the engine paints inside a scroll pane count for every item:
/// the ones the pane clips and, once it scrolled, the ones above its view.
#[test]
fn list_markers_inside_a_scrolled_pane_are_kept() {
    use bmux_html::models::{CellPoint, InputEvent, ScrollGranularity};
    let items: String = (1..=30).map(|n| format!("<li>Item {n}</li>")).collect();
    let document = FetchedDocument {
        headers: Vec::new(),
        address: None,
        url: "https://fixtures.test/pane-list.html".to_string(),
        status: 200,
        kind: ContentKind::Html,
        source: format!(
            "<!doctype html><title>List</title><h1>Docs</h1>\
             <div style=\"overflow:auto; height:5em\"><ul>{items}</ul></div>"
        ),
    };
    let native = browser();
    let tab = TabId::new("tab-0");
    let viewport = Some(SemanticViewport::from_terminal_cells(100, 40));
    let markers = |page: &SemanticPage| -> Vec<String> {
        page.blocks
            .iter()
            .filter(|block| block.plain_text().starts_with("Item "))
            .map(|block| {
                block
                    .containers
                    .iter()
                    .find_map(|container| match container {
                        Container::ListItem { marker, .. } => Some(marker.clone()),
                        _ => None,
                    })
                    .unwrap_or_default()
            })
            .collect()
    };
    let page = native
        .commit(&tab, &document, HistoryMode::Push, viewport)
        .expect("commit");
    let first = markers(&page);
    assert_eq!(first.len(), 30, "{first:?}");
    assert!(first.iter().all(|marker| !marker.is_empty()), "{first:?}");

    // Scroll the pane to its end: the first items leave its view.
    let snapshot = native.visual_layout(&tab, 100, 40).expect("layout");
    let pane = snapshot.scroll_containers[0].rect;
    native
        .dispatch(
            &tab,
            InputEvent::Scroll {
                point: Some(CellPoint::new(pane.col + 1, pane.row + 1)),
                delta_cols: 0,
                delta_rows: 1,
                granularity: ScrollGranularity::Document,
            },
        )
        .expect("scroll");
    let snapshot = native.visual_layout(&tab, 100, 40).expect("layout");
    assert!(
        snapshot.scroll_containers[0].offset.row > 0,
        "the pane scrolled"
    );
    let page = native.extract(&tab, viewport).expect("extract");
    let scrolled = markers(&page);
    assert_eq!(scrolled, first);
}

/// A table's cells are text only, so the controls in it are listed below it: without them a
/// page's button to unfold a table could not be reached.
#[test]
fn controls_inside_a_data_table_are_listed_below_it() {
    let document = FetchedDocument {
        headers: Vec::new(),
        address: None,
        url: "https://fixtures.test/table.html".to_string(),
        status: 200,
        kind: ContentKind::Html,
        source: "<!doctype html><title>Table</title><table>\
                 <caption>Browsers <button>Help</button></caption>\
                 <tr><th>Name<th><button>show</button>Share<tr><td>Chrome<td>63%</table><p>After"
            .to_string(),
    };
    let page = browser()
        .commit(
            &TabId::new("tab-0"),
            &document,
            HistoryMode::Push,
            Some(SemanticViewport::from_terminal_cells(100, 40)),
        )
        .expect("commit");
    let kinds: Vec<String> = page
        .blocks
        .iter()
        .map(|block| match &block.kind {
            BlockKind::Table(table) => format!("table of {}", table.rows.len()),
            BlockKind::Control(control) => format!("control {}", control.label),
            _ => block.plain_text(),
        })
        .collect();
    assert_eq!(
        kinds,
        ["table of 2", "control Help", "control show", "After"]
    );
}
