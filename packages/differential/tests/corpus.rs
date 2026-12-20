//! The differential corpus: `tests/fixtures/pages/*.html` and
//! `tests/corpus/*.html` at the repository root.
//!
//! `corpus_scores_do_not_regress` loads every page through Chromium and the
//! native backend and fails when a page's scores fall below the committed
//! `tests/corpus/baseline.json`. It needs Chromium, so it only runs with
//! `TROWSER_DIFFERENTIAL=1` and skips (passing) when no Chromium is found.
//! `TROWSER_UPDATE_BASELINE=1` rewrites the baseline from the current run.
//!
//! The other tests need no Chromium: every corpus page must load on the
//! native backend, and a page compared with itself must score 1.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use trowser_browser::InspectRequest;
use trowser_browser_native::{NativeBackendConfig, NativeBrowser};
use trowser_differential::{
    Baseline, BaselineScores, CompareOptions, RunConfig, compare, find_chromium, run, target_url,
};
use trowser_session_models::TabId;

const ENABLE_ENV: &str = "TROWSER_DIFFERENTIAL";
const UPDATE_ENV: &str = "TROWSER_UPDATE_BASELINE";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Corpus pages as (key relative to the repository root, path).
fn corpus() -> Vec<(String, PathBuf)> {
    let root = repo_root();
    let mut pages = Vec::new();
    for dir in ["tests/fixtures/pages", "tests/corpus"] {
        let mut entries = std::fs::read_dir(root.join(dir))
            .unwrap_or_else(|error| panic!("{dir}: {error}"))
            .map(|entry| entry.expect("corpus entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "html"))
            .collect::<Vec<_>>();
        entries.sort();
        for path in entries {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            pages.push((format!("{dir}/{name}"), path));
        }
    }
    pages
}

#[test]
fn corpus_has_layout_and_script_pages() {
    let keys = corpus().into_iter().map(|(key, _)| key).collect::<Vec<_>>();
    for expected in [
        "tests/fixtures/pages/article.html",
        "tests/corpus/flex.html",
        "tests/corpus/grid.html",
        "tests/corpus/floats.html",
        "tests/corpus/tables.html",
        "tests/corpus/positioned.html",
        "tests/corpus/script-dom.html",
    ] {
        assert!(keys.iter().any(|key| key == expected), "missing {expected}");
    }
}

#[test]
fn corpus_pages_inspect_on_the_native_backend() {
    let native = NativeBrowser::new(&NativeBackendConfig::default()).expect("native backend");
    let request = InspectRequest::default();
    for (key, path) in corpus() {
        let tab = TabId::new("tab-0");
        let url = target_url(path.to_str().unwrap()).expect("url");
        native.load_blocking(&tab, &url).expect("load");
        let inspection = native
            .inspect(&tab, &request)
            .unwrap_or_else(|error| panic!("{key}: {error}"));
        let root = inspection
            .root
            .as_ref()
            .unwrap_or_else(|| panic!("{key}: no root"));
        assert_eq!(root.tag, "html", "{key}");
        assert!(root.rect.is_some(), "{key}: the root has no box");
        assert!(
            root.style.contains_key("display"),
            "{key}: no computed style"
        );
        assert!(!inspection.page.blocks.is_empty(), "{key}: no blocks");

        let report = compare(&inspection, &inspection, &CompareOptions::default());
        assert!(
            (report.score - 1.0).abs() < f64::EPSILON && report.mismatch_count == 0,
            "{key}: a page compared with itself scored {}",
            report.score
        );
    }
}

#[tokio::test]
async fn corpus_scores_do_not_regress() {
    if std::env::var_os(ENABLE_ENV).is_none() {
        eprintln!("skipped: set {ENABLE_ENV}=1 to run the Chromium differential corpus");
        return;
    }
    if find_chromium(None).is_none() {
        eprintln!(
            "skipped: no Chromium-compatible browser on PATH (try `nix shell nixpkgs#chromium`)"
        );
        return;
    }
    let pages = corpus();
    let targets = pages
        .iter()
        .map(|(_, path)| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let report = run(&RunConfig::default(), &targets)
        .await
        .expect("differential run");
    println!("{}", report.to_text());

    let keys = pages
        .iter()
        .map(|(key, path)| {
            (
                target_url(path.to_str().unwrap()).expect("url"),
                key.clone(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let current = report
        .pages
        .iter()
        .filter_map(|page| {
            let key = keys.get(&page.url)?;
            Some((key.clone(), BaselineScores::from_report(page)))
        })
        .collect::<BTreeMap<_, _>>();

    let baseline_path = repo_root().join("tests/corpus/baseline.json");
    if std::env::var_os(UPDATE_ENV).is_some() {
        Baseline { pages: current }
            .save(&baseline_path)
            .expect("write baseline");
        return;
    }
    let baseline = Baseline::load(&baseline_path).expect("read baseline");
    let regressions = baseline.regressions(&current);
    assert!(
        regressions.is_empty(),
        "differential scores regressed below tests/corpus/baseline.json \
         (rerun with {UPDATE_ENV}=1 if the change is intended):\n{}",
        regressions
            .iter()
            .map(|regression| format!(
                "  {} {}: {:.4} -> {:.4}",
                regression.page, regression.metric, regression.baseline, regression.current
            ))
            .collect::<Vec<_>>()
            .join("\n")
    );
}
