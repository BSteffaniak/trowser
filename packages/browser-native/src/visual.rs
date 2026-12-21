//! The cell layout of native tabs, for visual page mode.
//!
//! The daemon lays a tab's document out on the client's cells and sends the
//! resulting `LayoutSnapshot`; the client paints it with `bmux_html_view`.
//! Every page-controlled string is masked first, so nothing a page writes
//! reaches the terminal raw.

use bmux_html::models::{IslandSource, LayoutSnapshot};
use trowser_render::{mask_terminal_controls, sanitize_terminal_text};

fn mask(text: &mut String) {
    if text.chars().any(char::is_control) {
        *text = mask_terminal_controls(text);
    }
}

fn strip(text: &mut String) {
    if text.chars().any(char::is_control) {
        *text = sanitize_terminal_text(text).replace(['\n', '\t'], " ");
    }
}

/// [`strip`] for a shared string (link targets and anchor names are interned).
fn strip_shared(text: &mut std::sync::Arc<str>) {
    if text.chars().any(char::is_control) {
        *text = sanitize_terminal_text(text)
            .replace(['\n', '\t'], " ")
            .into();
    }
}

/// Remove terminal control characters from every page-controlled string in
/// `snapshot`. Run text keeps its length (controls become spaces), so the
/// byte ranges of its clusters stay valid.
pub fn sanitize_snapshot(snapshot: &mut LayoutSnapshot) {
    if let Some(title) = &mut snapshot.title {
        strip(title);
    }
    for run in &mut snapshot.runs {
        mask(&mut run.text);
    }
    for link in &mut snapshot.links {
        strip_shared(&mut link.href);
    }
    for anchor in &mut snapshot.anchors {
        strip_shared(&mut anchor.name);
    }
    for island in &mut snapshot.islands {
        for text in [&mut island.alt, &mut island.caption].into_iter().flatten() {
            strip(text);
        }
        if let IslandSource::Unavailable { reason } = &mut island.source {
            strip(reason);
        }
    }
    if let Some(error) = &mut snapshot.error {
        strip(&mut error.message);
    }
}

#[cfg(test)]
mod tests {
    use bmux_html::models::{CellPoint, LayoutSnapshot, NodeId, TextCluster, TextRun};

    use super::sanitize_snapshot;

    #[test]
    fn page_text_is_masked_without_moving_clusters() {
        let text = "a\u{1b}]0;pwned\u{7}b".to_string();
        let mut snapshot = LayoutSnapshot {
            title: Some("x\u{1b}[2Jy".to_string()),
            runs: vec![TextRun {
                node: NodeId(1),
                context: NodeId(1),
                origin: CellPoint::new(0, 0),
                clusters: vec![TextCluster {
                    offset: 0,
                    width: 1,
                    text: 0..u32::try_from(text.len()).unwrap(),
                }],
                source: 0..u32::try_from(text.len()).unwrap(),
                text: text.clone(),
                style: bmux_html::models::TextStyle::default(),
                background: None,
                link: None,
                kind: bmux_html::models::TextRunKind::Content,
                clip: None,
            }],
            ..LayoutSnapshot::default()
        };
        sanitize_snapshot(&mut snapshot);
        assert_eq!(snapshot.title.as_deref(), Some("x[2Jy"));
        assert_eq!(snapshot.runs[0].text.len(), text.len());
        assert!(!snapshot.runs[0].text.chars().any(char::is_control));
    }
}
