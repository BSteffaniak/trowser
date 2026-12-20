//! The comparison engine: one subject inspection against the oracle's.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use trowser_browser::{PageInspection, PxRect};
use trowser_render::{Block, BlockKind, SemanticPage, sanitize_terminal_text};

use crate::normalize::{
    ElementRecord, NormalizedDom, WhitespacePolicy, collapse_whitespace, normalize,
};

/// Longest value kept in a mismatch, in characters.
const MAX_VALUE_CHARS: usize = 160;

/// What is compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    /// Serialized DOM: the element tree, attributes and text.
    Dom,
    /// Computed style properties per element.
    Style,
    /// Border-box geometry per element.
    Geometry,
    /// trowser's extracted semantic blocks.
    Semantic,
}

impl Category {
    /// Every category, in report order.
    pub const ALL: [Self; 4] = [Self::Dom, Self::Style, Self::Geometry, Self::Semantic];

    /// The category's report name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dom => "dom",
            Self::Style => "style",
            Self::Geometry => "geometry",
            Self::Semantic => "semantic",
        }
    }
}

/// Comparison tolerances and report limits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompareOptions {
    /// Largest difference, in CSS pixels, between matching edges and sizes
    /// (and between pixel lengths in computed styles).
    pub geometry_tolerance_px: f64,
    /// Text comparison policy.
    pub whitespace: WhitespacePolicy,
    /// Mismatches kept per category per page.
    pub max_mismatches: usize,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self {
            geometry_tolerance_px: 1.0,
            whitespace: WhitespacePolicy::Collapse,
            max_mismatches: 20,
        }
    }
}

/// Matches out of comparisons for one category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CategoryStats {
    /// Comparisons that matched.
    pub matched: u64,
    /// Comparisons made.
    pub total: u64,
}

impl CategoryStats {
    /// Matched over total; 1 when nothing was compared.
    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        reason = "comparison counts stay far below 2^52"
    )]
    pub fn rate(self) -> f64 {
        if self.total == 0 {
            1.0
        } else {
            self.matched as f64 / self.total as f64
        }
    }

    const fn record(&mut self, matched: bool) {
        self.total += 1;
        if matched {
            self.matched += 1;
        }
    }

    /// The sum of two tallies.
    #[must_use]
    pub const fn add(self, other: Self) -> Self {
        Self {
            matched: self.matched + other.matched,
            total: self.total + other.total,
        }
    }
}

/// One difference between the oracle and the subject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mismatch {
    /// What differs.
    pub category: Category,
    /// Element path (`html[1]/body[1]/p[2]`), or `block[n]` for semantic
    /// blocks.
    pub path: String,
    /// The attribute, style property or geometry field that differs, if the
    /// mismatch is narrower than the whole element.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// The oracle's value (`None` when the oracle lacks it).
    pub oracle: Option<String>,
    /// The subject's value (`None` when the subject lacks it).
    pub subject: Option<String>,
}

/// The comparison of one page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageReport {
    /// The page compared.
    pub url: String,
    /// Tallies per category.
    pub categories: BTreeMap<Category, CategoryStats>,
    /// The mean of the category match rates (categories with no
    /// comparisons are left out; 1 when there are none at all).
    pub score: f64,
    /// Mismatches found, of which the first `max_mismatches` per category
    /// are kept.
    pub mismatch_count: u64,
    /// The first mismatches, in category then document order.
    pub mismatches: Vec<Mismatch>,
}

impl PageReport {
    /// The match rate of `category`.
    #[must_use]
    pub fn rate(&self, category: Category) -> f64 {
        self.categories
            .get(&category)
            .copied()
            .unwrap_or_default()
            .rate()
    }
}

struct Collector<'a> {
    options: &'a CompareOptions,
    stats: BTreeMap<Category, CategoryStats>,
    count: u64,
    kept: Vec<Mismatch>,
    kept_per_category: BTreeMap<Category, usize>,
}

impl Collector<'_> {
    fn tally(&mut self, category: Category, matched: bool) {
        self.stats.entry(category).or_default().record(matched);
    }

    fn mismatch(
        &mut self,
        category: Category,
        path: &str,
        field: Option<&str>,
        oracle: Option<&str>,
        subject: Option<&str>,
    ) {
        self.count += 1;
        let kept = self.kept_per_category.entry(category).or_insert(0);
        if *kept < self.options.max_mismatches {
            *kept += 1;
            self.kept.push(Mismatch {
                category,
                path: clean(path),
                field: field.map(clean),
                oracle: oracle.map(clean),
                subject: subject.map(clean),
            });
        }
    }
}

/// Make page-controlled text safe to print and bounded.
fn clean(text: &str) -> String {
    let text = sanitize_terminal_text(text).replace(['\n', '\t'], " ");
    if text.chars().count() > MAX_VALUE_CHARS {
        let mut cut = text.chars().take(MAX_VALUE_CHARS).collect::<String>();
        cut.push('…');
        cut
    } else {
        text
    }
}

/// Compare `subject` against `oracle`.
#[must_use]
pub fn compare(
    oracle: &PageInspection,
    subject: &PageInspection,
    options: &CompareOptions,
) -> PageReport {
    let oracle_dom = normalize(oracle.root.as_ref(), options.whitespace);
    let subject_dom = normalize(subject.root.as_ref(), options.whitespace);
    let mut collector = Collector {
        options,
        stats: Category::ALL
            .iter()
            .map(|category| (*category, CategoryStats::default()))
            .collect(),
        count: 0,
        kept: Vec::new(),
        kept_per_category: BTreeMap::new(),
    };
    compare_dom(&oracle_dom, &subject_dom, &mut collector);
    compare_styles(&oracle_dom, &subject_dom, &mut collector);
    compare_geometry(&oracle_dom, &subject_dom, &mut collector);
    compare_semantic(&oracle.page, &subject.page, &mut collector);

    let measured = collector
        .stats
        .values()
        .filter(|stats| stats.total > 0)
        .map(|stats| stats.rate())
        .collect::<Vec<_>>();
    let score = if measured.is_empty() {
        1.0
    } else {
        #[allow(clippy::cast_precision_loss, reason = "at most four categories")]
        let count = measured.len() as f64;
        measured.iter().sum::<f64>() / count
    };
    PageReport {
        url: clean(&oracle.url),
        categories: collector.stats,
        score,
        mismatch_count: collector.count,
        mismatches: collector.kept,
    }
}

/// Every element path in either tree, oracle order first.
fn union_paths<'a>(oracle: &'a NormalizedDom, subject: &'a NormalizedDom) -> Vec<&'a str> {
    let mut seen = BTreeSet::new();
    oracle
        .elements
        .iter()
        .chain(&subject.elements)
        .map(|record| record.path.as_str())
        .filter(|path| seen.insert(*path))
        .collect()
}

fn compare_dom(oracle: &NormalizedDom, subject: &NormalizedDom, out: &mut Collector<'_>) {
    let oracle_paths = oracle.by_path();
    let subject_paths = subject.by_path();
    for path in union_paths(oracle, subject) {
        match (oracle_paths.get(path), subject_paths.get(path)) {
            (Some(expected), Some(actual)) => {
                let matched = element_matches(expected, actual, path, out);
                out.tally(Category::Dom, matched);
            }
            (Some(_), None) => {
                out.tally(Category::Dom, false);
                out.mismatch(Category::Dom, path, None, Some("element"), None);
            }
            (None, Some(_)) => {
                out.tally(Category::Dom, false);
                out.mismatch(Category::Dom, path, None, None, Some("element"));
            }
            (None, None) => {}
        }
    }
}

fn element_matches(
    expected: &ElementRecord,
    actual: &ElementRecord,
    path: &str,
    out: &mut Collector<'_>,
) -> bool {
    let mut matched = true;
    let names = expected
        .attributes
        .keys()
        .chain(actual.attributes.keys())
        .collect::<BTreeSet<_>>();
    for name in names {
        let (left, right) = (expected.attributes.get(name), actual.attributes.get(name));
        if left != right {
            matched = false;
            out.mismatch(
                Category::Dom,
                path,
                Some(&format!("@{name}")),
                left.map(String::as_str),
                right.map(String::as_str),
            );
        }
    }
    if expected.text != actual.text {
        matched = false;
        out.mismatch(
            Category::Dom,
            path,
            Some("#text"),
            Some(&expected.text),
            Some(&actual.text),
        );
    }
    matched
}

/// Computed styles of elements both pages have. Where the oracle does not
/// render an element (`display: none`) only `display` is compared, and the
/// subtrees of such elements (the whole `<head>`, hidden panels) are
/// skipped: engines need not compute styles nothing can see.
fn compare_styles(oracle: &NormalizedDom, subject: &NormalizedDom, out: &mut Collector<'_>) {
    let subject_paths = subject.by_path();
    let mut hidden_roots = Vec::<String>::new();
    for expected in &oracle.elements {
        if hidden_roots
            .iter()
            .any(|root| is_descendant(&expected.path, root))
        {
            continue;
        }
        let hidden = expected
            .style
            .get("display")
            .is_some_and(|display| display.trim().eq_ignore_ascii_case("none"));
        if hidden {
            hidden_roots.push(expected.path.clone());
        }
        let Some(actual) = subject_paths.get(expected.path.as_str()) else {
            continue;
        };
        for (property, value) in &expected.style {
            if hidden && property != "display" {
                continue;
            }
            let other = actual.style.get(property);
            let matched = other.is_some_and(|other| {
                style_values_match(property, value, other, out.options.geometry_tolerance_px)
            });
            out.tally(Category::Style, matched);
            if !matched {
                out.mismatch(
                    Category::Style,
                    &expected.path,
                    Some(property),
                    Some(value),
                    other.map(String::as_str),
                );
            }
        }
    }
}

fn is_descendant(path: &str, ancestor: &str) -> bool {
    path.len() > ancestor.len()
        && path.starts_with(ancestor)
        && path.as_bytes()[ancestor.len()] == b'/'
}

fn compare_geometry(oracle: &NormalizedDom, subject: &NormalizedDom, out: &mut Collector<'_>) {
    let subject_paths = subject.by_path();
    let tolerance = out.options.geometry_tolerance_px;
    for expected in &oracle.elements {
        let Some(actual) = subject_paths.get(expected.path.as_str()) else {
            continue;
        };
        match (expected.rect, actual.rect) {
            (None, None) => {}
            (Some(left), Some(right)) if rects_match(left, right, tolerance) => {
                out.tally(Category::Geometry, true);
            }
            (left, right) => {
                out.tally(Category::Geometry, false);
                out.mismatch(
                    Category::Geometry,
                    &expected.path,
                    None,
                    left.map(format_rect).as_deref(),
                    right.map(format_rect).as_deref(),
                );
            }
        }
    }
}

fn rects_match(left: PxRect, right: PxRect, tolerance: f64) -> bool {
    let close = |a: f64, b: f64| (a - b).abs() <= tolerance + f64::EPSILON;
    close(left.x, right.x)
        && close(left.y, right.y)
        && close(left.width, right.width)
        && close(left.height, right.height)
}

fn format_rect(rect: PxRect) -> String {
    format!(
        "{} {} {}x{}",
        round2(rect.x),
        round2(rect.y),
        round2(rect.width),
        round2(rect.height)
    )
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// Whether two computed values of `property` are equivalent: colors by
/// RGBA, pixel lengths within `tolerance`, numbers within a thousandth,
/// keywords case-insensitively.
#[must_use]
pub fn style_values_match(property: &str, left: &str, right: &str, tolerance: f64) -> bool {
    let left = normalize_value(property, left);
    let right = normalize_value(property, right);
    if left == right {
        return true;
    }
    if let (Some(a), Some(b)) = (parse_color(&left), parse_color(&right)) {
        return a[..3] == b[..3] && (a[3] - b[3]).abs() < 0.01;
    }
    if let (Some(a), Some(b)) = (parse_px(&left), parse_px(&right)) {
        return (a - b).abs() <= tolerance + f64::EPSILON;
    }
    if let (Ok(a), Ok(b)) = (left.parse::<f64>(), right.parse::<f64>()) {
        return (a - b).abs() < 0.001;
    }
    false
}

fn normalize_value(property: &str, value: &str) -> String {
    let value = collapse_whitespace(value).to_ascii_lowercase();
    match (property, value.as_str()) {
        ("font-weight", "normal") => "400".to_string(),
        ("font-weight", "bold") => "700".to_string(),
        (_, "0") => "0px".to_string(),
        _ => value,
    }
}

fn parse_px(value: &str) -> Option<f64> {
    value.strip_suffix("px")?.trim().parse().ok()
}

/// `[r, g, b, a]` with channels 0-255 and alpha 0-1.
fn parse_color(value: &str) -> Option<[f64; 4]> {
    match value {
        "transparent" => return Some([0.0, 0.0, 0.0, 0.0]),
        "black" => return Some([0.0, 0.0, 0.0, 1.0]),
        "white" => return Some([255.0, 255.0, 255.0, 1.0]),
        _ => {}
    }
    if let Some(hex) = value.strip_prefix('#') {
        return parse_hex(hex);
    }
    let inner = value
        .strip_prefix("rgba(")
        .or_else(|| value.strip_prefix("rgb("))?
        .strip_suffix(')')?;
    let parts = inner
        .split([',', ' ', '/'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if !(3..=4).contains(&parts.len()) {
        return None;
    }
    let channel = |part: &str| -> Option<f64> {
        part.strip_suffix('%').map_or_else(
            || part.parse().ok(),
            |percent| percent.parse::<f64>().ok().map(|p| p * 2.55),
        )
    };
    let alpha = parts.get(3).map_or(Some(1.0), |part| {
        part.strip_suffix('%').map_or_else(
            || part.parse().ok(),
            |percent| percent.parse::<f64>().ok().map(|p| p / 100.0),
        )
    })?;
    Some([
        channel(parts[0])?.round(),
        channel(parts[1])?.round(),
        channel(parts[2])?.round(),
        alpha,
    ])
}

fn parse_hex(hex: &str) -> Option<[f64; 4]> {
    let digit = |index: usize, width: usize| -> Option<f64> {
        let part = hex.get(index * width..(index + 1) * width)?;
        let value = u8::from_str_radix(part, 16).ok()?;
        Some(f64::from(if width == 1 { value * 17 } else { value }))
    };
    match hex.len() {
        3 => Some([digit(0, 1)?, digit(1, 1)?, digit(2, 1)?, 1.0]),
        4 => Some([
            digit(0, 1)?,
            digit(1, 1)?,
            digit(2, 1)?,
            digit(3, 1)? / 255.0,
        ]),
        6 => Some([digit(0, 2)?, digit(1, 2)?, digit(2, 2)?, 1.0]),
        8 => Some([
            digit(0, 2)?,
            digit(1, 2)?,
            digit(2, 2)?,
            digit(3, 2)? / 255.0,
        ]),
        _ => None,
    }
}

/// A block's kind and normalized text, the unit semantic pages are aligned
/// by.
#[must_use]
pub fn block_signature(block: &Block) -> String {
    let kind = match &block.kind {
        BlockKind::Heading { level, .. } => format!("h{level}"),
        BlockKind::Paragraph { .. } => "p".to_string(),
        BlockKind::Code { .. } => "code".to_string(),
        BlockKind::Table(_) => "table".to_string(),
        BlockKind::Rule => "rule".to_string(),
        BlockKind::Image(_) => "image".to_string(),
        BlockKind::Media(_) => "media".to_string(),
        BlockKind::Control(_) => "control".to_string(),
        BlockKind::Disclosure { .. } => "disclosure".to_string(),
    };
    let text = collapse_whitespace(&block.plain_text());
    if text.is_empty() {
        kind
    } else {
        format!("{kind} {text}")
    }
}

/// Align the two block sequences by their longest common subsequence of
/// signatures. Every block in either page is one comparison; blocks on the
/// common subsequence match.
fn compare_semantic(oracle: &SemanticPage, subject: &SemanticPage, out: &mut Collector<'_>) {
    let left = oracle
        .blocks
        .iter()
        .map(block_signature)
        .collect::<Vec<_>>();
    let right = subject
        .blocks
        .iter()
        .map(block_signature)
        .collect::<Vec<_>>();
    for step in align(&left, &right) {
        match step {
            Step::Both(_, _) => out.tally(Category::Semantic, true),
            Step::Left(index) => {
                out.tally(Category::Semantic, false);
                out.mismatch(
                    Category::Semantic,
                    &format!("block[{index}]"),
                    None,
                    Some(&left[index]),
                    None,
                );
            }
            Step::Right(index) => {
                out.tally(Category::Semantic, false);
                out.mismatch(
                    Category::Semantic,
                    &format!("block[{index}]"),
                    None,
                    None,
                    Some(&right[index]),
                );
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Both(usize, usize),
    Left(usize),
    Right(usize),
}

/// Longest-common-subsequence alignment.
fn align(left: &[String], right: &[String]) -> Vec<Step> {
    let (n, m) = (left.len(), right.len());
    let mut table = vec![vec![0_u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i][j] = if left[i] == right[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut steps = Vec::with_capacity(n.max(m));
    while i < n && j < m {
        if left[i] == right[j] {
            steps.push(Step::Both(i, j));
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            steps.push(Step::Left(i));
            i += 1;
        } else {
            steps.push(Step::Right(j));
            j += 1;
        }
    }
    steps.extend((i..n).map(Step::Left));
    steps.extend((j..m).map(Step::Right));
    steps
}

#[cfg(test)]
mod tests {
    use trowser_browser::{
        InspectRequest, InspectedElement, InspectedNode, PageInspection, PxRect,
    };
    use trowser_render::{Block, BlockId, BlockKind, SemanticPage};

    use super::{Category, CompareOptions, compare, style_values_match};

    fn page(
        body_children: Vec<InspectedNode>,
        rect: Option<PxRect>,
        blocks: &[&str],
    ) -> PageInspection {
        let body = InspectedElement {
            tag: "body".to_string(),
            rect,
            style: [("display".to_string(), "block".to_string())].into(),
            children: body_children,
            ..InspectedElement::default()
        };
        PageInspection {
            url: "file:///page.html".to_string(),
            request: InspectRequest::default(),
            root: Some(InspectedElement {
                tag: "html".to_string(),
                children: vec![InspectedNode::Element(body)],
                ..InspectedElement::default()
            }),
            page: SemanticPage {
                blocks: blocks
                    .iter()
                    .zip(1..)
                    .map(|(text, id)| Block::new(BlockId(id), BlockKind::paragraph(*text)))
                    .collect(),
                ..SemanticPage::default()
            },
        }
    }

    fn p(text: &str) -> InspectedNode {
        InspectedNode::Element(InspectedElement {
            tag: "p".to_string(),
            children: vec![InspectedNode::Text {
                text: text.to_string(),
            }],
            ..InspectedElement::default()
        })
    }

    const fn rect(x: f64, y: f64, width: f64, height: f64) -> PxRect {
        PxRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn identical_pages_score_one() {
        let oracle = page(vec![p("a")], Some(rect(8.0, 8.0, 1008.0, 20.0)), &["a"]);
        let report = compare(&oracle, &oracle.clone(), &CompareOptions::default());
        assert!((report.score - 1.0).abs() < f64::EPSILON);
        assert_eq!(report.mismatch_count, 0);
        assert_eq!(report.categories[&Category::Dom].total, 3);
    }

    #[test]
    fn geometry_honours_the_tolerance() {
        let oracle = page(vec![], Some(rect(8.0, 8.0, 1008.0, 20.0)), &[]);
        let close = page(vec![], Some(rect(8.9, 7.2, 1008.0, 21.0)), &[]);
        let far = page(vec![], Some(rect(8.0, 8.0, 1008.0, 22.0)), &[]);
        let options = CompareOptions::default();
        assert!((compare(&oracle, &close, &options).rate(Category::Geometry) - 1.0).abs() < 1e-9);
        let report = compare(&oracle, &far, &options);
        assert!(report.rate(Category::Geometry) < 0.5);
        assert_eq!(report.mismatches[0].path, "html[1]/body[1]");
        assert_eq!(report.mismatches[0].subject.as_deref(), Some("8 8 1008x22"));
    }

    #[test]
    fn missing_elements_text_and_blocks_are_mismatches() {
        let oracle = page(vec![p("a"), p("b")], None, &["a", "b", "c"]);
        let subject = page(vec![p("a"), p("x\u{1b}[2J")], None, &["a", "c"]);
        let report = compare(&oracle, &subject, &CompareOptions::default());
        assert_eq!(report.categories[&Category::Dom].matched, 3);
        assert_eq!(report.categories[&Category::Dom].total, 4);
        assert_eq!(report.categories[&Category::Semantic].matched, 2);
        assert_eq!(report.categories[&Category::Semantic].total, 3);
        let text = report
            .mismatches
            .iter()
            .find(|mismatch| mismatch.field.as_deref() == Some("#text"))
            .expect("text mismatch");
        assert_eq!(text.path, "html[1]/body[1]/p[2]");
        assert_eq!(text.subject.as_deref(), Some("x[2J"));
        let missing = page(vec![p("a")], None, &[]);
        let report = compare(&oracle, &missing, &CompareOptions::default());
        assert!(
            report
                .mismatches
                .iter()
                .any(|mismatch| mismatch.path == "html[1]/body[1]/p[2]"
                    && mismatch.subject.is_none())
        );
    }

    #[test]
    fn hidden_elements_compare_only_display() {
        let hidden = |children: Vec<InspectedNode>, color: &str| {
            InspectedNode::Element(InspectedElement {
                tag: "div".to_string(),
                style: [
                    ("display".to_string(), "none".to_string()),
                    ("color".to_string(), color.to_string()),
                ]
                .into(),
                children,
                ..InspectedElement::default()
            })
        };
        let styled_p = |color: &str| {
            InspectedNode::Element(InspectedElement {
                tag: "p".to_string(),
                style: [("color".to_string(), color.to_string())].into(),
                ..InspectedElement::default()
            })
        };
        let oracle = page(vec![hidden(vec![styled_p("red")], "red")], None, &[]);
        let subject = page(vec![hidden(vec![styled_p("blue")], "blue")], None, &[]);
        let report = compare(&oracle, &subject, &CompareOptions::default());
        // body display and div display; the div's color and its child are skipped.
        assert_eq!(report.categories[&Category::Style].total, 2);
        assert_eq!(report.categories[&Category::Style].matched, 2);
    }

    #[test]
    fn mismatch_lists_are_capped() {
        let oracle = page((0..50).map(|i| p(&i.to_string())).collect(), None, &[]);
        let subject = page(vec![], None, &[]);
        let options = CompareOptions {
            max_mismatches: 5,
            ..CompareOptions::default()
        };
        let report = compare(&oracle, &subject, &options);
        assert_eq!(report.mismatches.len(), 5);
        assert_eq!(report.mismatch_count, 50);
    }

    #[test]
    fn style_values_compare_by_meaning() {
        assert!(style_values_match("color", "rgb(255, 0, 0)", "#f00", 1.0));
        assert!(style_values_match(
            "color",
            "rgba(0, 0, 0, 0)",
            "transparent",
            1.0
        ));
        assert!(style_values_match(
            "color",
            "rgb(0 128 0 / 50%)",
            "rgba(0, 128, 0, 0.5)",
            1.0
        ));
        assert!(!style_values_match(
            "color",
            "rgb(255, 0, 0)",
            "rgb(0, 0, 255)",
            1.0
        ));
        assert!(style_values_match("width", "100.4px", "100px", 1.0));
        assert!(!style_values_match("width", "103px", "100px", 1.0));
        assert!(style_values_match("margin-top", "0px", "0", 1.0));
        assert!(style_values_match("font-weight", "400", "normal", 1.0));
        assert!(style_values_match("display", "Block", "block", 1.0));
        assert!(style_values_match("flex-grow", "1", "1.0", 1.0));
        assert!(!style_values_match("display", "flex", "block", 1.0));
    }
}
