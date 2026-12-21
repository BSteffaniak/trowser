//! The omnibox: how a URL is shown in the toolbar, what typed text opens,
//! and the suggestions offered while typing.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use trowser_session_models::{TabId, TabSummary};

/// Most suggestions shown under the omnibox.
pub const MAX_SUGGESTIONS: usize = 8;

/// Most history entries kept.
const MAX_HISTORY: usize = 500;

/// How a page was reached, for the security indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    /// `https:`.
    Secure,
    /// `http:`.
    Insecure,
    /// A local file.
    File,
    /// Anything else (`about:`, `data:`, an empty tab).
    Other,
}

/// A URL split for display: the host is emphasized, the rest dimmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UrlParts<'a> {
    /// The connection kind.
    pub security: Security,
    /// What is emphasized: the host, or the whole URL when it has none.
    pub host: &'a str,
    /// Path, query and fragment after the host (empty for `/`).
    pub rest: &'a str,
}

/// Split `url` for display. `https://` is implied by the indicator and
/// dropped, as is a lone `/` path; `http://` is dropped too, since the
/// indicator warns about it.
#[must_use]
pub fn url_parts(url: &str) -> UrlParts<'_> {
    let (security, after) = if let Some(rest) = url.strip_prefix("https://") {
        (Security::Secure, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (Security::Insecure, rest)
    } else if let Some(path) = url.strip_prefix("file://") {
        return UrlParts {
            security: Security::File,
            host: path,
            rest: "",
        };
    } else {
        return UrlParts {
            security: Security::Other,
            host: url,
            rest: "",
        };
    };
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let (host, rest) = after.split_at(end);
    let rest = if rest == "/" { "" } else { rest };
    UrlParts {
        security,
        host,
        rest,
    }
}

/// One line of chrome text from page-provided text: every control
/// character (newlines, tabs, escapes) becomes a space and runs of spaces
/// collapse, so a title can never move the cursor or break the row.
#[must_use]
pub fn chrome_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut space = false;
    for ch in input.chars() {
        if ch.is_control() || ch.is_whitespace() {
            space = !out.is_empty();
        } else {
            if space {
                out.push(' ');
                space = false;
            }
            out.push(ch);
        }
    }
    out
}

/// The label of a tab: its title, else its URL's host, else "New tab".
#[must_use]
pub fn tab_label(title: &str, url: &str) -> String {
    let title = chrome_text(title);
    if !title.is_empty() {
        return title;
    }
    let parts = url_parts(url);
    let host = chrome_text(parts.host);
    if host.is_empty() || url == "about:blank" {
        "New tab".to_string()
    } else if parts.security == Security::File {
        host.rsplit('/').next().unwrap_or(&host).to_string()
    } else {
        host
    }
}

/// The favicon stand-in of a tab: the first letter of its host, uppercased.
#[must_use]
pub fn site_initial(url: &str) -> Option<char> {
    let parts = url_parts(url);
    if !matches!(parts.security, Security::Secure | Security::Insecure) {
        return None;
    }
    let host = parts.host.strip_prefix("www.").unwrap_or(parts.host);
    host.chars()
        .find(char::is_ascii_alphanumeric)
        .map(|ch| ch.to_ascii_uppercase())
}

/// What omnibox text opens.
///
/// A URL as typed when it has a scheme or names a host (`example.com/docs`,
/// `localhost:8080`) or a local path, and a search otherwise (text with
/// spaces, or a single word without a dot).
///
/// `search_url` has `{}` where the URL-encoded query goes. Returns `None`
/// for blank input.
#[must_use]
pub fn resolve_input(input: &str, search_url: &str) -> Option<String> {
    let text = input.trim();
    if text.is_empty() {
        return None;
    }
    let has_space = text.contains(char::is_whitespace);
    if !has_space && (text.contains("://") || has_scheme(text)) {
        return Some(text.to_string());
    }
    if !has_space && (text.starts_with('/') || text.starts_with("./") || text.starts_with("~/")) {
        return Some(text.to_string());
    }
    // A relative path to a file: `docs/page.html`.
    if !has_space
        && let Some((first, _)) = text.split_once('/')
        && !first.contains(['.', ':'])
        && text.rsplit('/').next().is_some_and(|name| {
            name.rsplit_once('.').is_some_and(|(stem, ext)| {
                !stem.is_empty() && !ext.is_empty() && ext.chars().all(char::is_alphanumeric)
            })
        })
    {
        return Some(text.to_string());
    }
    let host = text.split(['/', '?', '#']).next().unwrap_or_default();
    let (name, port) = host
        .split_once(':')
        .map_or((host, None), |(name, port)| (name, Some(port)));
    let port_ok =
        port.is_none_or(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
    let hostlike = !has_space
        && port_ok
        && (name.eq_ignore_ascii_case("localhost")
            || (name.contains('.')
                && !name.starts_with('.')
                && !name.ends_with('.')
                && name
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || matches!(ch, '.' | '-'))));
    if hostlike {
        return Some(format!("https://{text}"));
    }
    Some(search_url.replace("{}", &encode_query(text)))
}

/// Whether `text` starts with a URL scheme such as `about:` (not a
/// `host:port`).
fn has_scheme(text: &str) -> bool {
    let Some((scheme, rest)) = text.split_once(':') else {
        return false;
    };
    scheme.starts_with(|ch: char| ch.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
        && !rest.starts_with(|ch: char| ch.is_ascii_digit())
        && !scheme.contains('.')
}

/// `application/x-www-form-urlencoded` encoding of a query.
fn encode_query(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// What accepting a suggestion does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuggestionAction {
    /// Open this URL.
    Open(String),
    /// Switch to this open tab.
    SwitchTab(TabId),
}

/// Where a suggestion comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionKind {
    /// What was typed, as a URL.
    Typed,
    /// A search for what was typed.
    Search,
    /// An open tab.
    Tab,
    /// A page visited before.
    History,
}

/// One omnibox suggestion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// Stable id for the completion list.
    pub id: String,
    /// Where it comes from.
    pub kind: SuggestionKind,
    /// Main text (a title, or the URL).
    pub title: String,
    /// Secondary text (the URL under a title).
    pub detail: String,
    /// What accepting it does.
    pub action: SuggestionAction,
}

/// A visited page.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Visit {
    title: String,
    visits: u32,
    last: u64,
}

/// Pages visited in this session, for suggestions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
    visits: BTreeMap<String, Visit>,
    clock: u64,
}

impl History {
    /// Record a visit to `url` titled `title`. Blank and `about:` pages are
    /// not recorded.
    pub fn record(&mut self, url: &str, title: &str) {
        if url.is_empty() || url.starts_with("about:") || url.starts_with("data:") {
            return;
        }
        self.clock += 1;
        let clock = self.clock;
        let entry = self.visits.entry(url.to_string()).or_insert(Visit {
            title: String::new(),
            visits: 0,
            last: clock,
        });
        entry.visits = entry.visits.saturating_add(1);
        entry.last = clock;
        let title = chrome_text(title);
        if !title.is_empty() {
            entry.title = title;
        }
        if self.visits.len() > MAX_HISTORY
            && let Some(oldest) = self
                .visits
                .iter()
                .min_by_key(|(_, visit)| visit.last)
                .map(|(url, _)| url.clone())
        {
            self.visits.remove(&oldest);
        }
    }

    /// Number of pages recorded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.visits.len()
    }

    /// Whether nothing was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.visits.is_empty()
    }

    /// Suggestions for omnibox text `input`: what it opens first (a URL or a
    /// search), then matching open tabs, then matching history, best first.
    #[must_use]
    pub fn suggest(&self, input: &str, tabs: &[TabSummary], search_url: &str) -> Vec<Suggestion> {
        let query = input.trim().to_lowercase();
        let mut out = Vec::new();
        if query.is_empty() {
            return out;
        }
        if let Some(target) = resolve_input(input, search_url) {
            let search = search_url.replace("{}", &encode_query(input.trim()));
            let (kind, title) = if target == search {
                (
                    SuggestionKind::Search,
                    format!("Search for “{}”", chrome_text(input.trim())),
                )
            } else {
                (SuggestionKind::Typed, chrome_text(&target))
            };
            out.push(Suggestion {
                id: "typed".to_string(),
                kind,
                title,
                detail: String::new(),
                action: SuggestionAction::Open(target),
            });
        }
        let matches = |url: &str, title: &str| {
            let bare = url
                .split_once("://")
                .map_or(url, |(_, rest)| rest)
                .to_lowercase();
            bare.contains(&query) || title.to_lowercase().contains(&query)
        };
        for tab in tabs.iter().filter(|tab| !tab.active) {
            if out.len() >= MAX_SUGGESTIONS {
                break;
            }
            if matches(&tab.url, &tab.title) {
                out.push(Suggestion {
                    id: format!("tab:{}", tab.id.as_str()),
                    kind: SuggestionKind::Tab,
                    title: tab_label(&tab.title, &tab.url),
                    detail: chrome_text(&tab.url),
                    action: SuggestionAction::SwitchTab(tab.id.clone()),
                });
            }
        }
        let mut found = self
            .visits
            .iter()
            .filter(|(url, visit)| matches(url, &visit.title))
            .collect::<Vec<_>>();
        // Pages whose host starts with the query first, then the most
        // visited, then the most recent.
        found.sort_by_key(|(url, visit)| {
            let host_prefix = url_parts(url)
                .host
                .trim_start_matches("www.")
                .to_lowercase()
                .starts_with(&query);
            (
                std::cmp::Reverse(host_prefix),
                std::cmp::Reverse(visit.visits),
                std::cmp::Reverse(visit.last),
            )
        });
        for (url, visit) in found {
            if out.len() >= MAX_SUGGESTIONS {
                break;
            }
            let opened = out.iter().any(|suggestion| match &suggestion.action {
                SuggestionAction::Open(target) => target == url,
                SuggestionAction::SwitchTab(_) => suggestion.detail == chrome_text(url),
            });
            if opened {
                continue;
            }
            out.push(Suggestion {
                id: format!("history:{url}"),
                kind: SuggestionKind::History,
                title: if visit.title.is_empty() {
                    chrome_text(url)
                } else {
                    visit.title.clone()
                },
                detail: if visit.title.is_empty() {
                    String::new()
                } else {
                    chrome_text(url)
                },
                action: SuggestionAction::Open(url.clone()),
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use trowser_session_models::{TabId, TabSummary};

    use super::{
        History, Security, SuggestionAction, SuggestionKind, chrome_text, resolve_input,
        site_initial, tab_label, url_parts,
    };

    const SEARCH: &str = "https://search.test/?q={}";

    #[test]
    fn urls_split_into_security_host_and_rest() {
        let parts = url_parts("https://example.com/docs?a=1");
        assert_eq!(parts.security, Security::Secure);
        assert_eq!(parts.host, "example.com");
        assert_eq!(parts.rest, "/docs?a=1");
        assert_eq!(url_parts("https://example.com/").rest, "");
        assert_eq!(url_parts("http://plain.test").security, Security::Insecure);
        let file = url_parts("file:///tmp/a.html");
        assert_eq!((file.security, file.host), (Security::File, "/tmp/a.html"));
        assert_eq!(url_parts("about:blank").security, Security::Other);
    }

    #[test]
    fn typed_text_opens_urls_hosts_paths_or_a_search() {
        let open = |text| resolve_input(text, SEARCH);
        assert_eq!(open("  "), None);
        assert_eq!(
            open("https://a.test/x").as_deref(),
            Some("https://a.test/x")
        );
        assert_eq!(open("about:blank").as_deref(), Some("about:blank"));
        assert_eq!(
            open("example.com/docs").as_deref(),
            Some("https://example.com/docs")
        );
        assert_eq!(
            open("localhost:8080").as_deref(),
            Some("https://localhost:8080")
        );
        assert_eq!(open("/tmp/page.html").as_deref(), Some("/tmp/page.html"));
        assert_eq!(
            open("tests/pages/a.html").as_deref(),
            Some("tests/pages/a.html")
        );
        assert_eq!(
            open("and/or").as_deref(),
            Some("https://search.test/?q=and%2For")
        );
        assert_eq!(
            open("rust terminal browser").as_deref(),
            Some("https://search.test/?q=rust+terminal+browser")
        );
        assert_eq!(open("rust").as_deref(), Some("https://search.test/?q=rust"));
        assert_eq!(
            open("a&b=c?").as_deref(),
            Some("https://search.test/?q=a%26b%3Dc%3F")
        );
        assert_eq!(
            open("what is a.b").as_deref(),
            Some("https://search.test/?q=what+is+a.b")
        );
    }

    #[test]
    fn chrome_text_keeps_one_clean_line() {
        assert_eq!(chrome_text(" a\n\tb\u{1b}[31mc  d "), "a b [31mc d");
        assert_eq!(
            tab_label("", "https://www.example.com/x"),
            "www.example.com"
        );
        assert_eq!(tab_label("", "file:///tmp/page.html"), "page.html");
        assert_eq!(tab_label("", ""), "New tab");
        assert_eq!(tab_label("T\u{7}itle", ""), "T itle");
        assert_eq!(site_initial("https://www.rust-lang.org/"), Some('R'));
        assert_eq!(site_initial("file:///x"), None);
    }

    #[test]
    fn suggestions_offer_the_input_tabs_then_history() {
        let mut history = History::default();
        history.record("https://docs.example.com/guide", "Guide");
        history.record("https://example.com/", "Example");
        history.record("https://example.com/", "Example");
        history.record("https://other.test/", "Other");
        let tabs = vec![
            TabSummary {
                id: TabId::new("tab-1"),
                url: "https://example.com/".to_string(),
                active: true,
                ..TabSummary::default()
            },
            TabSummary {
                id: TabId::new("tab-2"),
                url: "https://news.example.org/".to_string(),
                title: "News".to_string(),
                ..TabSummary::default()
            },
        ];
        let found = history.suggest("exam", &tabs, SEARCH);
        assert_eq!(found[0].kind, SuggestionKind::Search);
        assert_eq!(found[1].kind, SuggestionKind::Tab);
        assert_eq!(
            found[1].action,
            SuggestionAction::SwitchTab(TabId::new("tab-2"))
        );
        // The most visited page whose host starts with the query leads.
        assert_eq!(
            found[2].action,
            SuggestionAction::Open("https://example.com/".to_string())
        );
        assert_eq!(found[3].title, "Guide");
        assert_eq!(found.len(), 4);
        let typed = history.suggest("example.com", &tabs, SEARCH);
        assert_eq!(typed[0].kind, SuggestionKind::Typed);
        assert_eq!(
            typed[0].action,
            SuggestionAction::Open("https://example.com".to_string())
        );
        assert_eq!(history.suggest("", &tabs, SEARCH).len(), 0);
    }
}
