//! Reader and page renders of the fixture pages on the native backend.
//!
//! Each `tests/fixtures/pages/<name>.html` is loaded into the native
//! (`bmux_html`) backend at `https://fixtures.test/<name>.html`, the URL the
//! CDP captures were rewritten to, with scripts off. Both render modes at 80
//! columns must match the CDP snapshot `<name>.<mode>.txt`, or, where the
//! engines legitimately differ, `<name>.native.<mode>.txt`. CDP snapshots are
//! never written here. Set `TROWSER_UPDATE_SNAPSHOTS=1` to rewrite the native
//! ones.

use std::path::{Path, PathBuf};

use trowser_browser_native::{
    ContentKind, FetchedDocument, HistoryMode, NativeBackendConfig, NativeBrowser,
    SubresourcePolicy,
};
use trowser_render::{SemanticPage, SemanticViewport};
use trowser_session_models::TabId;
use trowser_terminal::{RenderMode, TerminalRenderOptions, render_plain_text};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/pages")
}

fn extract(name: &str) -> SemanticPage {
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
    let browser = NativeBrowser::new(&config).expect("native browser");
    let source =
        std::fs::read_to_string(fixtures().join(format!("{name}.html"))).expect("HTML fixture");
    let document = FetchedDocument {
        headers: Vec::new(),
        address: None,
        url: format!("https://fixtures.test/{name}.html"),
        status: 200,
        kind: ContentKind::Html,
        source,
    };
    browser
        .commit(
            &TabId::new("tab-0"),
            &document,
            HistoryMode::Push,
            Some(SemanticViewport::from_terminal_cells(100, 40)),
        )
        .expect("native extraction")
}

fn check(name: &str) {
    let page = extract(name);
    let update = std::env::var_os("TROWSER_UPDATE_SNAPSHOTS").is_some();
    let mut mismatches = Vec::new();
    for mode in [RenderMode::Reader, RenderMode::Page] {
        let rendered = render_plain_text(&page, &TerminalRenderOptions { width: 80 }, mode);
        let cdp_path = fixtures().join(format!("{name}.{}.txt", mode.label()));
        let native_path = fixtures().join(format!("{name}.native.{}.txt", mode.label()));
        let cdp = std::fs::read_to_string(&cdp_path).unwrap_or_default();
        if rendered == cdp {
            if update && native_path.exists() {
                std::fs::remove_file(&native_path).expect("remove stale native snapshot");
            }
            assert!(
                !native_path.exists(),
                "{} is stale: the native render now matches CDP; delete it",
                native_path.display()
            );
            continue;
        }
        if update {
            std::fs::write(&native_path, &rendered).expect("write native snapshot");
            continue;
        }
        let native = std::fs::read_to_string(&native_path).unwrap_or_default();
        if rendered != native {
            mismatches.push(format!(
                "{} differs (and so does {}); rerun with TROWSER_UPDATE_SNAPSHOTS=1 to accept\n--- rendered\n{rendered}",
                native_path.display(),
                cdp_path.display()
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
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
