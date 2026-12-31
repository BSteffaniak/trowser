//! Page-script bounds and code offers of native tabs: the script limits of
//! `NativeBackendConfig` reach the engine (an unresponsive page is interrupted,
//! a page over its heap bound stops scripting and keeps its render), and a tab
//! sent to the background offers the code it compiled.
#![cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]

use std::time::Duration;

use bmux_html::HtmlEngine;
use bmux_html::models::TextRunKind;
use trowser_browser_native::{
    ContentKind, FetchedDocument, HistoryMode, NativeBackendConfig, NativeBrowser, ScriptLimits,
    SubresourcePolicy,
};
use trowser_render::{BlockKind, SemanticViewport, runs_text};
use trowser_session_models::TabId;

fn browser(script_limits: ScriptLimits) -> NativeBrowser {
    browser_with(NativeBackendConfig {
        script_limits,
        ..NativeBackendConfig::default()
    })
}

fn browser_with(config: NativeBackendConfig) -> NativeBrowser {
    let config = NativeBackendConfig {
        scripts: true,
        subresources: SubresourcePolicy {
            local: false,
            network: false,
            block_images: true,
            block_fonts: true,
        },
        ..config
    };
    NativeBrowser::with_engine(HtmlEngine::native(), &config).expect("native")
}

fn open(native: &NativeBrowser, tab: &str, html: &str) -> TabId {
    let url = format!("https://fixtures.test/{tab}.html");
    let tab = TabId::new(tab);
    let document = FetchedDocument {
        headers: Vec::new(),
        address: None,
        url,
        status: 200,
        kind: ContentKind::Html,
        source: html.to_string(),
    };
    native
        .commit(&tab, &document, HistoryMode::Push, None)
        .expect("commit");
    tab
}

fn text(native: &NativeBrowser, tab: &TabId) -> String {
    native
        .visual_layout(tab, 60, 10)
        .expect("layout")
        .runs
        .iter()
        .filter(|run| run.kind == TextRunKind::Content)
        .map(|run| run.text.clone())
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn an_unresponsive_script_is_interrupted_and_later_scripts_run() {
    let native = browser(ScriptLimits {
        turn: Duration::from_millis(200),
        ..ScriptLimits::default()
    });
    let tab = open(
        &native,
        "spin",
        "<p id=a>before</p><p id=b>waiting</p>\
         <script>document.getElementById('a').textContent = 'ran'; for (;;) {}</script>\
         <script>document.getElementById('b').textContent = 'next';</script>",
    );
    let shown = text(&native, &tab);
    assert!(shown.contains("ran"), "{shown}");
    assert!(shown.contains("next"), "{shown}");
}

#[test]
fn a_page_over_its_heap_bound_stops_scripting_and_keeps_its_render() {
    let native = browser(ScriptLimits {
        memory_bytes: 16 * 1024 * 1024,
        ..ScriptLimits::default()
    });
    let tab = open(
        &native,
        "grow",
        "<p id=a>static text</p><p id=b>waiting</p>\
         <script>document.getElementById('b').textContent = 'started';\
         const keep = []; for (;;) keep.push(new Array(1024).fill('x'));</script>\
         <script>document.getElementById('b').textContent = 'not reached';</script>",
    );
    let shown = text(&native, &tab);
    assert!(shown.contains("static text"), "{shown}");
    // QuickJS throws a catchable `null` once its heap is too full to build an
    // error: the bound holds, but only that script ends.
    #[cfg(feature = "native-scripts")]
    assert!(!shown.contains("not reached"), "{shown}");
}

#[test]
fn a_zero_heap_bound_is_no_limit() {
    let native = browser(ScriptLimits {
        memory_bytes: 0,
        ..ScriptLimits::default()
    });
    // More than the bound the test above stops a page at.
    let tab = open(
        &native,
        "big",
        "<p id=a>waiting</p>\
         <script>const keep = []; for (let i = 0; i < 3000; i++) keep.push(new Array(1024).fill(i));\
         document.getElementById('a').textContent = 'kept ' + keep.length;</script>",
    );
    let shown = text(&native, &tab);
    assert!(shown.contains("kept 3000"), "{shown}");
}

/// Text of 40 MiB, outside the script heap.
const LONG_TEXT: &str = "<p id=a>static text</p><p id=b>waiting</p><p id=c hidden></p>\
     <script>const show = (text) => { document.getElementById('b').textContent = text; };\
     show('started'); const mib = 'x'.repeat(1 << 20);\
     for (let i = 0; i < 40; i++) document.getElementById('c').append(mib);\
     show('all of it');</script>";

#[test]
fn a_page_over_its_memory_bound_stops_scripting_and_keeps_its_render() {
    let native = browser_with(NativeBackendConfig {
        page_memory_bytes: 16 * 1024 * 1024,
        ..NativeBackendConfig::default()
    });
    let tab = open(&native, "long", LONG_TEXT);
    let shown = text(&native, &tab);
    assert!(shown.contains("static text started"), "{shown}");
    let page = native.extract(&tab, None).expect("extract");
    assert!(page.notice.is_some_and(|notice| notice.retry));
}

#[test]
fn a_zero_page_memory_bound_is_no_limit() {
    let native = browser_with(NativeBackendConfig {
        page_memory_bytes: 0,
        ..NativeBackendConfig::default()
    });
    let tab = open(&native, "long", LONG_TEXT);
    let shown = text(&native, &tab);
    assert!(shown.contains("static text all of it"), "{shown}");
    let page = native.extract(&tab, None).expect("extract");
    assert_eq!(page.notice, None);
}

/// A library whose function is big enough to be offered and compiles on its
/// first call (bmux_js compiles function bodies lazily).
#[cfg(feature = "native-scripts")]
fn library(name: &str) -> String {
    let filler = "  // filler to make the body big\n".repeat(700);
    format!(
        "<p id=out>x</p><script>\
         function {name}(n) {{\n{filler}  let s = 0; for (let i = 0; i < n; i++) s += i; return s;\n}}\
         document.getElementById('out').textContent = String({name}(4));</script>"
    )
}

#[cfg(feature = "native-scripts")]
#[test]
fn a_tab_sent_to_the_background_offers_what_it_compiled() {
    let native = browser(ScriptLimits::default());
    // A tab kept in front still holds the body it compiled on load.
    let front = open(&native, "front", &library("front_lib"));
    assert!(text(&native, &front).contains('6'));
    // One sent to the background offered it then: nothing is left to offer.
    let back = open(&native, "back", &library("back_lib"));
    assert!(text(&native, &back).contains('6'));
    native.set_hidden(&back, true).expect("hide");
    assert!(!native.offer_code(&back).expect("offer"));
    assert!(native.offer_code(&front).expect("offer"));
    assert!(!native.offer_code(&front).expect("offer again"));
}

/// Trees far deeper than the page thread's stack are walked for the semantic page too.
#[test]
fn deep_trees_are_extracted() {
    let native = browser(ScriptLimits::default());
    for (name, levels, make) in [
        ("blocks", 5_000, "document.createElement('div')"),
        (
            "labels",
            40_000,
            "Object.assign(document.createElement('label'), { htmlFor: 'i' })",
        ),
        (
            "contents",
            40_000,
            "Object.assign(document.createElement('span'), { style: 'display: contents' })",
        ),
    ] {
        let html = format!(
            "<p>before</p><div hidden><input id=i></div><div id=host></div><p>after</p>\
             <script>let at = document.getElementById('host'); \
             for (let i = 0; i < {levels}; i++) {{ const e = {make}; at.append(e, ' '); at = e }} \
             at.textContent = 'deep'</script>"
        );
        let tab = open(&native, name, &html);
        let page = native
            .extract(&tab, Some(SemanticViewport::from_terminal_cells(60, 20)))
            .expect("extract");
        let shown: String = page
            .blocks
            .iter()
            .filter_map(|block| match &block.kind {
                BlockKind::Paragraph { runs } => Some(runs_text(runs)),
                _ => None,
            })
            .collect();
        assert!(
            shown.contains("before") && shown.contains("after"),
            "{name}: {shown}"
        );
        assert!(native.close_tab(&tab));
    }
}

/// Scripts that run while a page is loaded see what it is shown in, as those that run later do.
#[test]
fn the_first_scripts_see_the_viewport() {
    let native = browser(ScriptLimits::default());
    let html = "<p id=out></p><script>
        let at = document.getElementById('out');
        at.textContent = [innerWidth, innerHeight, matchMedia('(min-width: 900px)').matches].join();
        addEventListener('load', () => at.append(' ', [innerWidth, innerHeight].join()));
        </script>";
    let shown = |name: &str, cells: (u16, u16)| {
        let document = FetchedDocument {
            headers: Vec::new(),
            address: None,
            url: format!("https://fixtures.test/{name}.html"),
            status: 200,
            kind: ContentKind::Html,
            source: html.to_string(),
        };
        let viewport = SemanticViewport::from_terminal_cells(cells.0, cells.1);
        let page = native
            .commit(
                &TabId::new(name),
                &document,
                HistoryMode::Push,
                Some(viewport),
            )
            .expect("commit");
        page.blocks[0].plain_text()
    };
    let (narrow, wide) = (shown("narrow", (50, 20)), shown("wide", (200, 60)));
    let numbers = |text: &str| -> Vec<u32> {
        text.split([',', ' '])
            .filter_map(|part| part.parse().ok())
            .collect()
    };
    let (small, large) = (numbers(&narrow), numbers(&wide));
    assert_eq!(small[0] * 4, large[0], "{narrow} | {wide}");
    assert_eq!(small[1] * 3, large[1], "{narrow} | {wide}");
    assert!(
        narrow.contains("false") && wide.contains("true"),
        "{narrow} | {wide}"
    );
    assert_eq!(small[..2], small[2..], "{narrow}");
}
