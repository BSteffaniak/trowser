//! Timers and animation frames of native documents, run by `tick` on the
//! document's own timeline (page scripts need the `native-scripts` feature).
#![cfg(feature = "native-scripts")]

use std::time::Duration;

use bmux_html::HtmlEngine;
use bmux_html::models::{Activation, TextRunKind};
use trowser_browser_native::{
    ContentKind, FetchedDocument, HistoryMode, NativeBackendConfig, NativeBrowser,
    SubresourcePolicy,
};
use trowser_session_models::TabId;

fn hosted(html: &str) -> (NativeBrowser, TabId) {
    let config = NativeBackendConfig {
        scripts: true,
        subresources: SubresourcePolicy {
            local: false,
            network: false,
            block_images: true,
            block_fonts: true,
        },
        ..NativeBackendConfig::default()
    };
    let native = NativeBrowser::with_engine(HtmlEngine::native(), &config).expect("native");
    let tab = TabId::new("tab-0");
    let document = FetchedDocument {
        headers: Vec::new(),
        url: "https://fixtures.test/timers.html".to_string(),
        status: 200,
        kind: ContentKind::Html,
        source: html.to_string(),
    };
    native
        .commit(&tab, &document, HistoryMode::Push, None)
        .expect("commit");
    (native, tab)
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
fn due_timers_run_on_tick_and_report_the_next_wake() {
    let (native, tab) = hosted(
        "<p id=c>early</p><script>\
         setTimeout(() => { document.getElementById('c').textContent = 'later'; }, 500);\
         </script>",
    );
    // Loading and the first layout can take tens of milliseconds in debug
    // builds (system fonts load for script geometry), so the timer is far
    // enough out to still be pending at the first tick.
    assert!(text(&native, &tab).contains("early"));
    let first = native.tick(&tab).expect("tick");
    let wake = first.next_wake.expect("a timer is scheduled");
    assert!(wake <= Duration::from_millis(500), "{wake:?}");
    std::thread::sleep(Duration::from_millis(600));
    let second = native.tick(&tab).expect("tick");
    assert!(second.changed);
    assert_eq!(second.next_wake, None);
    assert!(text(&native, &tab).contains("later"));
}

#[test]
fn timer_navigations_come_back_as_activations() {
    let (native, tab) = hosted(
        "<p>Redirecting</p><script>\
         setTimeout(() => { location.href = 'next.html'; }, 10);\
         </script>",
    );
    let _ = text(&native, &tab);
    std::thread::sleep(Duration::from_millis(30));
    let outcome = native.tick(&tab).expect("tick");
    assert!(
        outcome.activations.iter().any(
            |activation| matches!(activation, Activation::Navigate { href } if href.ends_with("/next.html"))
        ),
        "{:?}",
        outcome.activations
    );
}
