#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Serializable session model types for trowser.

use serde::{Deserialize, Serialize};

/// Stable identifier for a browser tab in a trowser daemon session.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TabId(pub String);

impl TabId {
    /// Creates a new tab id from a string-like value.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the id as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Stable identifier for a loaded page within a tab.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PageId(pub String);

impl PageId {
    /// Creates a new page id from a string-like value.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the id as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Stable identifier for an actionable DOM element in a page.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ActionId(pub String);

impl ActionId {
    /// Creates a new action id from a string-like value.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the id as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The browser backend a tab runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabBackend {
    /// Chromium over CDP.
    Cdp,
    /// trowser's native engine, hosted in the daemon.
    Native,
}

/// Browser tab metadata shared between daemon and client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabSummary {
    /// Tab id assigned by trowser.
    pub id: TabId,
    /// Current page URL.
    pub url: String,
    /// Current page title.
    pub title: String,
    /// Whether this tab is currently selected by the daemon session.
    pub active: bool,
    /// Whether this tab is not backed by a live browser target.
    pub sleeping: bool,
    /// The backend the tab runs on; `None` in sessions saved before it was
    /// recorded (the daemon then chooses one for the URL again).
    pub backend: Option<TabBackend>,
    /// Whether the backend was chosen automatically, so a native tab may
    /// still move to Chromium when the native engine cannot show a page.
    pub backend_fallback: bool,
    /// Whether the tab can go back and forward in its history; `None` when
    /// the backend does not report it (clients then offer both).
    pub history: Option<TabHistory>,
}

/// Where a tab stands in its history.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabHistory {
    /// An earlier entry exists.
    pub back: bool,
    /// A later entry exists.
    pub forward: bool,
}

impl Default for TabSummary {
    fn default() -> Self {
        Self {
            id: TabId::new("tab-0"),
            url: String::new(),
            title: String::new(),
            active: false,
            sleeping: false,
            backend: None,
            backend_fallback: false,
            history: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{SessionSnapshot, TabBackend, TabHistory, TabSummary};

    #[test]
    fn tab_summaries_without_a_backend_still_parse() {
        let snapshot: SessionSnapshot = serde_json::from_str(
            r#"{"tabs":[{"id":"tab-1","url":"https://x.test/","title":"X"}],"active_tab":"tab-1"}"#,
        )
        .expect("old session");
        assert_eq!(snapshot.tabs[0].backend, None);
        assert!(!snapshot.tabs[0].backend_fallback);
        assert_eq!(snapshot.tabs[0].history, None);
    }

    #[test]
    fn tab_backends_round_trip() {
        let snapshot = SessionSnapshot {
            tabs: vec![TabSummary {
                backend: Some(TabBackend::Native),
                backend_fallback: true,
                history: Some(TabHistory {
                    back: true,
                    forward: false,
                }),
                ..TabSummary::default()
            }],
            active_tab: None,
        };
        let json = serde_json::to_string(&snapshot).expect("encode");
        assert!(json.contains(r#""backend":"native""#), "{json}");
        assert_eq!(
            serde_json::from_str::<SessionSnapshot>(&json).expect("decode"),
            snapshot
        );
    }
}

/// Persistable session snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionSnapshot {
    /// Known tabs in stable display order.
    pub tabs: Vec<TabSummary>,
    /// Active tab id when one exists.
    pub active_tab: Option<TabId>,
}
