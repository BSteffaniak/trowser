//! Golden renders of the fixture pages in `tests/fixtures/pages`.
//!
//! Each `<name>.json` is a page model captured from the matching HTML
//! fixture with `trowser --json open --non-interactive <name>.html` (image
//! previews dropped, `file://` URLs rewritten to `https://fixtures.test/`).
//! Every page renders in both modes at 80 columns and must match
//! `<name>.<mode>.txt`. Set `TROWSER_UPDATE_SNAPSHOTS=1` to rewrite them.

use std::path::{Path, PathBuf};

use trowser_render::SemanticPage;
use trowser_terminal::{RenderMode, TerminalRenderOptions, render_plain_text};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/pages")
}

fn check(name: &str) {
    let json = std::fs::read_to_string(fixtures().join(format!("{name}.json")))
        .expect("fixture page model");
    let page: SemanticPage = serde_json::from_str(&json).expect("valid page model");
    let update = std::env::var_os("TROWSER_UPDATE_SNAPSHOTS").is_some();
    let mut mismatches = Vec::new();
    for mode in [RenderMode::Reader, RenderMode::Page] {
        let rendered = render_plain_text(&page, &TerminalRenderOptions { width: 80 }, mode);
        let path = fixtures().join(format!("{name}.{}.txt", mode.label()));
        if update {
            std::fs::write(&path, &rendered).expect("write snapshot");
            continue;
        }
        let expected = std::fs::read_to_string(&path).unwrap_or_default();
        if rendered != expected {
            mismatches.push(format!(
                "{} differs; rerun with TROWSER_UPDATE_SNAPSHOTS=1 to accept\n--- rendered\n{rendered}",
                path.display()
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
