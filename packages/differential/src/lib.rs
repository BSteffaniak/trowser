#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Differential testing of trowser's native engine against Chromium.
//!
//! The same page is loaded through `trowser_browser_cdp` (Chromium, the
//! oracle) and `trowser_browser_native` (the subject), each reporting a
//! backend-neutral [`trowser_browser::PageInspection`]. [`compare()`] matches
//! elements by a stable path ([`normalize`]) and scores four categories:
//!
//! * `dom`: the serialized DOM after load and scripts (attributes sorted,
//!   whitespace-only text dropped, other text whitespace-collapsed);
//! * `style`: computed values of a fixed property list per element;
//! * `geometry`: border boxes in CSS px at a fixed viewport, within a
//!   tolerance (±1 px by default);
//! * `semantic`: trowser's extracted semantic blocks, aligned by kind and
//!   text.
//!
//! [`run()`] drives both backends over a list of pages and produces a
//! [`DiffReport`]; [`Baseline`] holds committed scores that corpus runs must
//! not regress below.
//!
//! This is a development and test tool: it starts a headless Chromium (one
//! renderer process for the run) next to native documents, and is not part
//! of the default `trowser` binary.

pub mod compare;
pub mod normalize;
pub mod report;
pub mod run;

pub use compare::{Category, CategoryStats, CompareOptions, Mismatch, PageReport, compare};
pub use normalize::{ElementRecord, NormalizedDom, WhitespacePolicy, normalize};
pub use report::{
    BASELINE_SLACK, Baseline, BaselineScores, DiffReport, PageFailure, Regression, Summary,
};
pub use run::{DiffError, RunConfig, find_chromium, run, target_url};
pub use trowser_browser::{DEFAULT_STYLE_PROPERTIES, InspectRequest, PageInspection};
