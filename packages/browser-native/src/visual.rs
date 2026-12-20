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
        strip(&mut link.href);
    }
    for anchor in &mut snapshot.anchors {
        strip(&mut anchor.name);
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

/// The URL a GET form submission navigates to: `action` (or `current` when
/// the form has none) with its query replaced by the `application/x-www-form-urlencoded`
/// `fields`. Fragments are dropped, as browsers do.
#[must_use]
pub fn get_submission_url(
    current: &str,
    action: Option<&str>,
    fields: &[(String, String)],
) -> String {
    let target = action
        .filter(|action| !action.is_empty())
        .unwrap_or(current);
    let target = target.split('#').next().unwrap_or(target);
    let target = target.split('?').next().unwrap_or(target);
    let query = fields
        .iter()
        .map(|(name, value)| format!("{}={}", form_encode(name), form_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{target}?{query}")
}

/// `application/x-www-form-urlencoded` byte serialization.
fn form_encode(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b' ' => out.push('+'),
            b'*' | b'-' | b'.' | b'_' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => {
                out.push(char::from(byte));
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use bmux_html::models::{CellPoint, LayoutSnapshot, NodeId, TextCluster, TextRun};

    use super::sanitize_snapshot;

    #[test]
    fn get_submissions_replace_the_query() {
        let fields = vec![
            ("q".to_string(), "rust & c++".to_string()),
            ("lang".to_string(), "é".to_string()),
        ];
        assert_eq!(
            super::get_submission_url(
                "https://x.test/a?old=1#top",
                Some("https://x.test/search?x=2"),
                &fields
            ),
            "https://x.test/search?q=rust+%26+c%2B%2B&lang=%C3%A9"
        );
        assert_eq!(
            super::get_submission_url("https://x.test/a?old=1#top", None, &[]),
            "https://x.test/a?"
        );
    }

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
