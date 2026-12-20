//! Corpus reports, their text rendering, and score baselines.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::compare::{Category, CategoryStats, CompareOptions, PageReport};

/// Scores may fall this far below the baseline before a check fails, to
/// absorb font and rounding differences between machines.
pub const BASELINE_SLACK: f64 = 0.005;

/// A page that could not be compared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageFailure {
    /// The page.
    pub url: String,
    /// Which backend failed (`chromium` or `native`).
    pub backend: String,
    /// The error.
    pub error: String,
}

/// Totals over every compared page.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Summary {
    /// Pages compared.
    pub pages: usize,
    /// Pages that could not be compared.
    pub failures: usize,
    /// Tallies per category, summed over pages.
    pub categories: BTreeMap<Category, CategoryStats>,
    /// Match rate per category over the summed tallies.
    pub rates: BTreeMap<Category, f64>,
    /// The mean page score (0 when no page was compared).
    pub score: f64,
}

/// The comparison of a set of pages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffReport {
    /// The backend used as the reference.
    pub oracle: String,
    /// The backend under test.
    pub subject: String,
    /// The options pages were compared with.
    pub options: CompareOptions,
    /// Per-page results, in input order.
    pub pages: Vec<PageReport>,
    /// Pages that could not be compared.
    pub failures: Vec<PageFailure>,
    /// Totals.
    pub summary: Summary,
}

impl DiffReport {
    /// A report over `pages`, with its summary computed.
    #[must_use]
    pub fn new(
        options: CompareOptions,
        pages: Vec<PageReport>,
        failures: Vec<PageFailure>,
    ) -> Self {
        let summary = summarize(&pages, failures.len());
        Self {
            oracle: "chromium".to_string(),
            subject: "native".to_string(),
            options,
            pages,
            failures,
            summary,
        }
    }

    /// A human-readable rendering: one line per page with its category
    /// rates, its first mismatches indented beneath, then the summary.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "differential: {} (subject) against {} (oracle), geometry ±{} px",
            self.subject, self.oracle, self.options.geometry_tolerance_px
        );
        for page in &self.pages {
            let _ = write!(out, "\n{}  score {:.3}", page.url, page.score);
            for category in Category::ALL {
                let stats = page.categories.get(&category).copied().unwrap_or_default();
                let _ = write!(
                    out,
                    "  {} {:.3} ({}/{})",
                    category.as_str(),
                    stats.rate(),
                    stats.matched,
                    stats.total
                );
            }
            out.push('\n');
            for mismatch in &page.mismatches {
                let field = mismatch
                    .field
                    .as_deref()
                    .map_or_else(String::new, |field| format!(" {field}"));
                let side = |value: Option<&str>| {
                    value.map_or_else(|| "(missing)".to_string(), |value| format!("{value:?}"))
                };
                let _ = writeln!(
                    out,
                    "  {:<8} {}{}: oracle {} subject {}",
                    mismatch.category.as_str(),
                    mismatch.path,
                    field,
                    side(mismatch.oracle.as_deref()),
                    side(mismatch.subject.as_deref())
                );
            }
            let hidden = page
                .mismatch_count
                .saturating_sub(page.mismatches.len() as u64);
            if hidden > 0 {
                let _ = writeln!(out, "  ... {hidden} more mismatches");
            }
        }
        for failure in &self.failures {
            let _ = writeln!(
                out,
                "\n{}  FAILED on {}: {}",
                failure.url, failure.backend, failure.error
            );
        }
        let summary = &self.summary;
        let _ = write!(
            out,
            "\nsummary: {} pages, {} failed, score {:.3}",
            summary.pages, summary.failures, summary.score
        );
        for category in Category::ALL {
            let _ = write!(
                out,
                "  {} {:.3}",
                category.as_str(),
                summary.rates.get(&category).copied().unwrap_or(1.0)
            );
        }
        out.push('\n');
        trowser_render::sanitize_terminal_text(&out)
    }
}

fn summarize(pages: &[PageReport], failures: usize) -> Summary {
    let mut categories = BTreeMap::<Category, CategoryStats>::new();
    for page in pages {
        for (category, stats) in &page.categories {
            let entry = categories.entry(*category).or_default();
            *entry = entry.add(*stats);
        }
    }
    let rates = categories
        .iter()
        .map(|(category, stats)| (*category, stats.rate()))
        .collect();
    let score = if pages.is_empty() {
        0.0
    } else {
        #[allow(clippy::cast_precision_loss, reason = "page counts are small")]
        let count = pages.len() as f64;
        pages.iter().map(|page| page.score).sum::<f64>() / count
    };
    Summary {
        pages: pages.len(),
        failures,
        categories,
        rates,
        score,
    }
}

/// Committed scores per page, which corpus runs must not fall below.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Baseline {
    /// Scores by page key (a path relative to the repository root).
    pub pages: BTreeMap<String, BaselineScores>,
}

/// One page's committed scores, rounded to four decimals.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BaselineScores {
    /// Overall page score.
    pub score: f64,
    /// Match rate per category.
    pub categories: BTreeMap<Category, f64>,
}

impl BaselineScores {
    /// The scores of a page report.
    #[must_use]
    pub fn from_report(report: &PageReport) -> Self {
        Self {
            score: round4(report.score),
            categories: Category::ALL
                .iter()
                .map(|category| (*category, round4(report.rate(*category))))
                .collect(),
        }
    }
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

/// A score that fell below its baseline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Regression {
    /// The page key.
    pub page: String,
    /// `score` or a category name; `missing` when the page could not be
    /// compared at all.
    pub metric: String,
    /// The committed value.
    pub baseline: f64,
    /// The value measured now.
    pub current: f64,
}

impl Baseline {
    /// Read a baseline file; a missing file is an empty baseline.
    ///
    /// # Errors
    ///
    /// * The file exists but cannot be read or parsed.
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    /// Write the baseline as pretty JSON with a trailing newline.
    ///
    /// # Errors
    ///
    /// * The file cannot be written.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let mut text = serde_json::to_string_pretty(self).map_err(|error| error.to_string())?;
        text.push('\n');
        std::fs::write(path, text).map_err(|error| format!("{}: {error}", path.display()))
    }

    /// The scores that fell more than [`BASELINE_SLACK`] below the baseline.
    /// `current` maps page keys to their measured scores; a baseline page
    /// absent from it is a regression.
    #[must_use]
    pub fn regressions(&self, current: &BTreeMap<String, BaselineScores>) -> Vec<Regression> {
        let mut regressions = Vec::new();
        for (page, expected) in &self.pages {
            let Some(actual) = current.get(page) else {
                regressions.push(Regression {
                    page: page.clone(),
                    metric: "missing".to_string(),
                    baseline: expected.score,
                    current: 0.0,
                });
                continue;
            };
            let mut check = |metric: &str, baseline: f64, current: f64| {
                if current + BASELINE_SLACK < baseline {
                    regressions.push(Regression {
                        page: page.clone(),
                        metric: metric.to_string(),
                        baseline,
                        current,
                    });
                }
            };
            check("score", expected.score, actual.score);
            for (category, baseline) in &expected.categories {
                let current = actual.categories.get(category).copied().unwrap_or(0.0);
                check(category.as_str(), *baseline, current);
            }
        }
        regressions
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::compare::{Category, CategoryStats, CompareOptions, PageReport};

    use super::{Baseline, BaselineScores, DiffReport};

    fn report(url: &str, dom: (u64, u64), score: f64) -> PageReport {
        PageReport {
            url: url.to_string(),
            categories: [(
                Category::Dom,
                CategoryStats {
                    matched: dom.0,
                    total: dom.1,
                },
            )]
            .into(),
            score,
            mismatch_count: 0,
            mismatches: Vec::new(),
        }
    }

    #[test]
    fn summaries_sum_tallies_and_average_scores() {
        let report = DiffReport::new(
            CompareOptions::default(),
            vec![report("a", (1, 2), 0.5), report("b", (3, 4), 0.75)],
            Vec::new(),
        );
        assert_eq!(report.summary.pages, 2);
        assert_eq!(report.summary.categories[&Category::Dom].matched, 4);
        assert!((report.summary.rates[&Category::Dom] - 4.0 / 6.0).abs() < 1e-9);
        assert!((report.summary.score - 0.625).abs() < 1e-9);
        let text = report.to_text();
        assert!(text.contains("a  score 0.500  dom 0.500 (1/2)"));
        assert!(text.contains("summary: 2 pages, 0 failed, score 0.625"));
        let json = serde_json::to_string(&report).expect("json");
        let back: DiffReport = serde_json::from_str(&json).expect("round trip");
        assert_eq!(back, report);
    }

    #[test]
    fn baselines_flag_regressions_beyond_the_slack() {
        let mut baseline = Baseline::default();
        baseline.pages.insert(
            "a".to_string(),
            BaselineScores::from_report(&report("a", (9, 10), 0.9)),
        );
        baseline.pages.insert(
            "gone".to_string(),
            BaselineScores::from_report(&report("gone", (1, 1), 1.0)),
        );
        let mut current = BTreeMap::new();
        current.insert(
            "a".to_string(),
            BaselineScores::from_report(&report("a", (8, 10), 0.898)),
        );
        let regressions = baseline.regressions(&current);
        let metrics = regressions
            .iter()
            .map(|regression| format!("{}:{}", regression.page, regression.metric))
            .collect::<Vec<_>>();
        assert_eq!(metrics, ["a:dom", "gone:missing"]);
        let json = serde_json::to_string(&baseline).expect("json");
        assert_eq!(
            serde_json::from_str::<Baseline>(&json).expect("parse"),
            baseline
        );
    }
}
