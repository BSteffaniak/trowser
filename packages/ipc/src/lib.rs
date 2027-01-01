#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! IPC protocol models for trowser.

pub mod visual;

use std::time::Duration;

use bmux_html_models::InputEvent;
use serde::{Deserialize, Serialize};
use trowser_render::{SemanticPage, SemanticViewport};
use trowser_session_models::{ActionId, SessionSnapshot, TabId};

pub use trowser_browser::{
    ConsoleCursor, ConsoleEntry, ConsoleKind, ConsoleLevel, ConsoleLog, ConsolePart,
};
pub use visual::{
    BandContent, BandPatch, BandUpdate, HeaderPatch, IslandRaster, ItemRun, VisualFrame,
    VisualFrameError, VisualHeader, VisualImages, VisualMatch, VisualUpdate, layout,
};

/// Current trowser IPC protocol version.
///
/// Version 5 added [`BackendPreference`] to `Open` and `Navigate` and the
/// `native_backend` capability. Version 6 added visual page mode:
/// [`Request::VisualSnapshot`], [`Request::VisualInput`], [`Response::Visual`]
/// and the `visual_frames` capability. Version 7 added each tab's backend
/// to [`trowser_session_models::TabSummary`]. Version 8 added visual
/// frames' scroll containers and updates' unconsumed scroll. Version 9 added
/// [`Request::NavigateActive`] and each tab's history position
/// (`TabSummary::history`). Version 10 added matches inside scroll panes:
/// [`VisualMatch::hidden`] and [`Request::VisualRevealMatch`]. Version 11 added
/// [`Request::Print`] and [`Response::Printed`]. Version 12 added patched bands
/// ([`BandUpdate::Patch`]) and header lists patched from the base frame
/// ([`HeaderPatch`]). Version 13 added windowed visual frames
/// ([`ViewportHint::scroll_row`]). Version 14 added [`Request::Settle`] and
/// [`Response::Settled`]; an older daemon drops the connection that asks. Version 15 added
/// [`SemanticPage::notice`] and [`SemanticPage::failed`]. Version 16 added
/// [`Request::VisualWait`]; an older daemon drops the connection that asks, and its clients ask
/// for frames after [`VisualUpdate::wake_ms`] as before. Version 17 added [`Request::Console`],
/// [`Request::ClearConsole`] and [`Response::Console`]; an older daemon drops the connection that
/// asks.
pub const PROTOCOL_VERSION: u16 = 17;

/// Initial client hello.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientHello {
    /// Client-supported protocol version.
    pub protocol_version: u16,
    /// Human-readable client name.
    pub client_name: String,
}

impl Default for ClientHello {
    fn default() -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            client_name: "trowser-cli".to_string(),
        }
    }
}

/// Daemon hello response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerHello {
    /// Selected protocol version.
    pub protocol_version: u16,
    /// Server capabilities.
    pub capabilities: ProtocolCapabilities,
}

/// Terminal viewport hint sent by clients for responsive browser layout extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewportHint {
    /// Terminal width in cells.
    pub width_cells: u16,
    /// Terminal height in cells.
    pub height_cells: u16,
    /// For visual frames: the document row the client's view of the page starts at. The
    /// daemon then lays out and lists the root content the view shows, with a margin
    /// (`LayoutSnapshot::root_rows`), instead of the whole document; ask again (with the new
    /// row) before scrolling past it. `None`: the whole document.
    ///
    /// For navigations: where the client's view of the page that it leaves starts, to show it
    /// there again once it goes back.
    pub scroll_row: Option<u32>,
}

impl ViewportHint {
    /// Creates a terminal viewport hint from visible content cells.
    #[must_use]
    pub const fn from_terminal_cells(width_cells: u16, height_cells: u16) -> Self {
        Self {
            width_cells,
            height_cells,
            scroll_row: None,
        }
    }

    /// Converts this terminal viewport hint into CSS pixels.
    #[must_use]
    pub fn semantic_viewport(self) -> SemanticViewport {
        SemanticViewport::from_terminal_cells(self.width_cells, self.height_cells)
    }
}

/// IPC protocol capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "capability flags intentionally describe independent protocol features"
)]
pub struct ProtocolCapabilities {
    /// Server supports semantic page snapshots.
    pub semantic_snapshots: bool,
    /// Server supports tab listing.
    pub tabs: bool,
    /// Server supports navigation.
    pub navigation: bool,
    /// Server can extract browser media/embed elements.
    pub media_elements: bool,
    /// Server can attach captured PNG previews to image/media blocks.
    pub image_previews: bool,
    /// Server can host tabs on the native (`bmux_html`) backend.
    pub native_backend: bool,
    /// Server sends native tabs' cell layout as [`VisualFrame`]s and
    /// dispatches visual-mode input to their documents.
    pub visual_frames: bool,
}

/// Which browser backend a new tab should run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum BackendPreference {
    /// Chromium over CDP.
    #[default]
    Cdp,
    /// The native (`bmux_html`) backend.
    Native,
    /// Native unless the site is configured for CDP, with a CDP fallback
    /// when the native engine cannot load or render the page.
    Auto,
}

/// Client request sent to the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Protocol handshake.
    Hello(ClientHello),
    /// Returns daemon status.
    Status,
    /// Opens a new tab to a URL, on `backend` (`None`: the daemon's
    /// configured default).
    Open {
        url: String,
        viewport: Option<ViewportHint>,
        backend: Option<BackendPreference>,
    },
    /// Opens a new tab to a URL with a cancellable request id.
    Navigate {
        request_id: String,
        url: String,
        viewport: Option<ViewportHint>,
        backend: Option<BackendPreference>,
    },
    /// Cancels or marks stale a cancellable request.
    Cancel { request_id: String },
    /// Switches to a tab.
    SwitchTab { tab_id: TabId },
    /// Closes a tab.
    CloseTab { tab_id: TabId },
    /// Switches to the next tab.
    NextTab,
    /// Switches to the previous tab.
    PreviousTab,
    /// Returns a semantic snapshot for the active tab.
    ActiveSnapshot { viewport: Option<ViewportHint> },
    /// Reloads the active tab.
    Reload { viewport: Option<ViewportHint> },
    /// Navigates the active tab backward in browser history.
    Back { viewport: Option<ViewportHint> },
    /// Navigates the active tab forward in browser history.
    Forward { viewport: Option<ViewportHint> },
    /// Scrolls the active browser page to an absolute CSS-pixel offset and returns fresh semantics.
    ScrollTo {
        y_px: u32,
        viewport: Option<ViewportHint>,
    },
    /// Activates/clicks a stable DOM action in the active tab.
    ActivateAction {
        action_id: ActionId,
        viewport: Option<ViewportHint>,
    },
    /// Inputs text into a stable DOM action in the active tab.
    InputTextAction {
        action_id: ActionId,
        text: String,
        viewport: Option<ViewportHint>,
    },
    /// Activates/clicks a form control in the active tab.
    ClickControl { control_id: u32 },
    /// Inputs text into a form control in the active tab.
    InputText { control_id: u32, text: String },
    /// Lists known tabs.
    ListTabs,
    /// Saves the current session snapshot.
    SaveSession,
    /// Restores the persisted session snapshot.
    RestoreSession,
    /// Clears the persisted session snapshot.
    ClearSession,
    /// Follows a reader-mode link in the active tab.
    FollowLink {
        link_id: u32,
        viewport: Option<ViewportHint>,
    },
    /// Returns a semantic snapshot for a tab.
    Snapshot {
        tab_id: TabId,
        viewport: Option<ViewportHint>,
    },
    /// Requests graceful daemon shutdown.
    Shutdown,
    /// Lays the active (native) tab out on `viewport`'s cells and returns its
    /// visual frame, as a delta against frame `base` when the daemon still
    /// has it. With `find`, the frame carries the query's matches in it
    /// ([`VisualUpdate::matches`]). With `images`, it carries the pixels of
    /// the islands asked for ([`VisualUpdate::rasters`]).
    VisualSnapshot {
        viewport: ViewportHint,
        base: Option<u64>,
        find: Option<String>,
        images: Option<VisualImages>,
    },
    /// Dispatches `events` in order (in document cells of the visual layout)
    /// to the active native tab's document, follows what they activate
    /// (links, form submissions, script navigation; events after a
    /// navigation are dropped) and returns the new frame, with `find`'s
    /// matches and island pixels as in [`Request::VisualSnapshot`].
    VisualInput {
        events: Vec<InputEvent>,
        viewport: ViewportHint,
        base: Option<u64>,
        find: Option<String>,
        images: Option<VisualImages>,
    },
    /// Lays a native tab (the active one without `tab_id`) out for print and
    /// returns its pages ([`Response::Printed`]).
    Print {
        tab_id: Option<TabId>,
        settings: PrintSettings,
    },
    /// Scrolls the active native tab's scroll panes so the match of `find`
    /// in block `context` at byte range `source` (a [`VisualMatch`] marked
    /// `hidden`) shows, and returns the new frame like
    /// [`Request::VisualSnapshot`], with the match's cells to scroll the view
    /// to in [`VisualUpdate::reveal`].
    VisualRevealMatch {
        viewport: ViewportHint,
        base: Option<u64>,
        find: String,
        context: bmux_html_models::NodeId,
        source: std::ops::Range<u32>,
        images: Option<VisualImages>,
    },
    /// Navigates the active tab to a URL, adding a history entry (a new tab
    /// when none is active). Answered like [`Request::Open`].
    NavigateActive {
        url: String,
        viewport: Option<ViewportHint>,
    },
    /// Lets a tab (the active one without `tab_id`) do the work its page put
    /// off until after its load (timers, animation frames), so the next
    /// [`Request::Snapshot`] or [`Request::Print`] reads what that rendered.
    /// Waits about `max_wait_ms` at most (the daemon has a bound of its own),
    /// and not at all for a page with nothing due. Answered with
    /// [`Response::Settled`].
    Settle {
        tab_id: Option<TabId>,
        max_wait_ms: u32,
    },
    /// Waits until a client that shows `frame` (`VisualFrame::generation`) of a tab in visual
    /// mode should ask for the next one: the tab changed, its timers are due, or it is no longer
    /// the active one. Answered with [`Response::Ok`], after about `max_wait_ms` at the latest
    /// (the daemon has a bound of its own). A client asks this in place of waiting for
    /// [`VisualUpdate::wake_ms`]; it gives up by closing the connection.
    VisualWait {
        tab_id: TabId,
        frame: u64,
        max_wait_ms: u32,
    },
    /// Reads what the pages of a tab (the active one without `tab_id`) logged: the entries
    /// after `after`, or without it the newest ones, about `limit` at most (the daemon has a
    /// bound of its own). Answered with [`Response::Console`].
    Console {
        tab_id: Option<TabId>,
        after: Option<ConsoleCursor>,
        limit: u32,
    },
    /// Forgets what the pages of a tab (the active one without `tab_id`) logged. Answered with
    /// [`Response::Ok`].
    ClearConsole { tab_id: Option<TabId> },
}

/// Time the daemon gives a page to open.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(45);

/// Time the daemon gives its native engine to open a page before an automatic choice moves to
/// Chromium, which then has [`OPEN_TIMEOUT`] of its own.
pub const NATIVE_FALLBACK_TIMEOUT: Duration = Duration::from_secs(20);

/// Time a client gives the daemon to answer a request that loads nothing.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// Time a client gives the daemon to answer a request that may load a page: what the daemon
/// gives the page, and some to tell how it went.
const PAGE_ANSWER_TIMEOUT: Duration = OPEN_TIMEOUT
    .saturating_add(NATIVE_FALLBACK_TIMEOUT)
    .saturating_add(Duration::from_secs(10));

impl Request {
    /// How long a client waits for the answer before it takes the daemon for stuck. It is
    /// longer than the daemon takes at most, so a slow page is told about by the daemon.
    #[must_use]
    pub const fn answer_timeout(&self) -> Duration {
        match self {
            Self::Hello(_)
            | Self::Status
            | Self::Cancel { .. }
            | Self::ListTabs
            | Self::SaveSession
            | Self::VisualWait { .. }
            | Self::Console { .. }
            | Self::ClearConsole { .. } => ANSWER_TIMEOUT,
            // (A tab that sleeps loads its page again for any of the others.)
            _ => PAGE_ANSWER_TIMEOUT,
        }
    }
}

/// How [`Request::Settle`] left the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SettleState {
    /// It has nothing more to do now, or what it does changes nothing.
    Settled,
    /// Its time was up while it still had work.
    Running,
    /// The tab's backend cannot tell; nothing was waited for.
    Unsupported,
}

/// Server response sent to a client request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Response {
    /// Protocol handshake response.
    Hello(ServerHello),
    /// Daemon status response.
    Status(ServerStatus),
    /// Opened/navigated tab response.
    Opened { tab_id: TabId },
    /// Session tab listing response.
    Tabs(SessionSnapshot),
    /// Semantic page snapshot response.
    Snapshot { page: SemanticPage },
    /// Active tab semantic page snapshot response.
    ActiveSnapshot { tab_id: TabId, page: SemanticPage },
    /// Empty success response.
    Ok,
    /// Error response.
    Error { message: String },
    /// Visual page mode frame response.
    Visual(Box<VisualUpdate>),
    /// A tab laid out for print: its pages.
    Printed { pages: Vec<PrintedPage> },
    /// How a tab settled, and how long that took.
    Settled { state: SettleState, waited_ms: u32 },
    /// Entries of a tab's console. While [`ConsolePart::more`] is set, there are more after
    /// [`ConsolePart::next`].
    Console { tab_id: TabId, part: ConsolePart },
}

/// How to print a tab ([`Request::Print`]): the page box `@page` rules fall back to,
/// in CSS px, and the cells (and optionally pixels) pages are painted on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrintSettings {
    /// Page width for `@page` rules that leave it `auto`.
    pub page_width: u32,
    /// Page height for `@page` rules that leave it `auto`.
    pub page_height: u32,
    /// Page margins (top, right, bottom, left) for rules that leave them `auto`.
    pub margins: [u32; 4],
    /// Cell width in px.
    pub cell_width: u16,
    /// Cell height in px.
    pub cell_height: u16,
    /// Also draw each page's pixels, at this many device pixels per CSS px (in
    /// hundredths: 100 is 1:1).
    pub raster_percent: Option<u16>,
}

impl PrintSettings {
    /// A4 (210 x 297 mm) with 0.75in margins, on cells of the given size.
    #[must_use]
    pub const fn a4(cell_width: u16, cell_height: u16) -> Self {
        Self {
            page_width: 794,
            page_height: 1123,
            margins: [72; 4],
            cell_width,
            cell_height,
            raster_percent: None,
        }
    }

    /// US Letter (8.5 x 11 in) with 0.75in margins.
    #[must_use]
    pub const fn letter(cell_width: u16, cell_height: u16) -> Self {
        Self {
            page_width: 816,
            page_height: 1056,
            ..Self::a4(cell_width, cell_height)
        }
    }
}

/// One printed page ([`Response::Printed`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrintedPage {
    /// Its index (0 is the first page).
    pub index: u32,
    /// The named page (`page`) of its content.
    pub name: Option<String>,
    /// Whether it is a left page.
    pub left: bool,
    /// Whether it is blank (inserted by a forced `left` / `right` break).
    pub blank: bool,
    /// Its page box in CSS px (width, height).
    pub size: (f32, f32),
    /// Its margins in CSS px (top, right, bottom, left).
    pub margins: [f32; 4],
    /// The page painted to cells, page-controlled text sanitized.
    pub snapshot: bmux_html_models::LayoutSnapshot,
    /// Its pixels, when [`PrintSettings::raster_percent`] asked for them.
    pub raster: Option<bmux_html_models::RasterImage>,
}

/// Daemon status information.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerStatus {
    /// Daemon version string.
    pub version: String,
    /// Active runtime name.
    pub runtime_name: String,
}

/// Encodes a request using the shared bmux binary codec.
///
/// # Errors
///
/// Returns an error if serialization fails.
pub fn encode_request(request: &Request) -> Result<Vec<u8>, bmux_codec::Error> {
    bmux_codec::to_vec(request)
}

/// Decodes a request using the shared bmux binary codec.
///
/// # Errors
///
/// Returns an error if deserialization fails.
pub fn decode_request(bytes: &[u8]) -> Result<Request, bmux_codec::Error> {
    bmux_codec::from_bytes(bytes)
}

/// Encodes a response using the shared bmux binary codec.
///
/// # Errors
///
/// Returns an error if serialization fails.
pub fn encode_response(response: &Response) -> Result<Vec<u8>, bmux_codec::Error> {
    bmux_codec::to_vec(response)
}

/// Decodes a response using the shared bmux binary codec.
///
/// # Errors
///
/// Returns an error if deserialization fails.
pub fn decode_response(bytes: &[u8]) -> Result<Response, bmux_codec::Error> {
    bmux_codec::from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::{
        BackendPreference, ClientHello, ConsoleCursor, ConsoleLevel, ConsoleLog, ConsolePart,
        ProtocolCapabilities, Request, Response, ServerHello, ServerStatus, decode_request,
        decode_response, encode_request, encode_response,
    };

    /// The daemon tells about a page that takes too long before its client gives up on it.
    #[test]
    fn clients_wait_longer_than_a_page_may_take() {
        let longest = super::OPEN_TIMEOUT + super::NATIVE_FALLBACK_TIMEOUT;
        let viewport = None;
        for request in [
            Request::Open {
                url: String::new(),
                viewport,
                backend: None,
            },
            Request::Reload { viewport },
            Request::Settle {
                tab_id: None,
                max_wait_ms: 1000,
            },
        ] {
            assert!(request.answer_timeout() > longest, "{request:?}");
        }
        assert!(Request::Status.answer_timeout() < longest);
    }

    #[test]
    fn request_round_trips_with_bmux_codec() {
        for request in [
            Request::Hello(ClientHello::default()),
            Request::ScrollTo {
                y_px: 720,
                viewport: Some(super::ViewportHint::from_terminal_cells(100, 40)),
            },
            Request::NavigateActive {
                url: "https://example.com/next".to_string(),
                viewport: Some(super::ViewportHint::from_terminal_cells(80, 24)),
            },
            Request::Open {
                url: "file:///tmp/page.html".to_string(),
                viewport: None,
                backend: Some(BackendPreference::Native),
            },
            Request::Open {
                url: "https://example.com/".to_string(),
                viewport: Some(super::ViewportHint::from_terminal_cells(80, 24)),
                backend: None,
            },
            Request::Navigate {
                request_id: "r-1".to_string(),
                url: "https://example.com/".to_string(),
                viewport: None,
                backend: Some(BackendPreference::Auto),
            },
            Request::Navigate {
                request_id: "r-2".to_string(),
                url: "https://example.com/".to_string(),
                viewport: None,
                backend: Some(BackendPreference::Cdp),
            },
        ] {
            let encoded = encode_request(&request).expect("encode request");
            let decoded = decode_request(&encoded).expect("decode request");
            assert_eq!(decoded, request);
        }
    }

    #[test]
    fn response_round_trips_with_bmux_codec() {
        let response = Response::Status(ServerStatus {
            version: "0.0.1-alpha.0".to_string(),
            runtime_name: "default".to_string(),
        });
        let encoded = encode_response(&response).expect("encode response");
        let decoded = decode_response(&encoded).expect("decode response");
        assert_eq!(decoded, response);
    }

    #[test]
    fn visual_requests_round_trip_with_bmux_codec() {
        use bmux_html_models::{CellPoint, InputEvent, Modifiers, NodeId};
        let viewport = super::ViewportHint::from_terminal_cells(80, 22);
        for request in [
            Request::VisualWait {
                tab_id: trowser_session_models::TabId::new("tab-3"),
                frame: 9,
                max_wait_ms: 20_000,
            },
            Request::VisualSnapshot {
                viewport,
                base: None,
                find: None,
                images: None,
            },
            Request::VisualSnapshot {
                viewport,
                base: Some(7),
                find: Some("lovelace".to_string()),
                images: Some(crate::VisualImages {
                    want: vec![bmux_html_models::IslandId(3)],
                    held: vec![0xfeed],
                }),
            },
            Request::VisualInput {
                events: vec![InputEvent::Click {
                    point: CellPoint::new(3, 40),
                }],
                viewport,
                base: Some(8),
                find: None,
                images: None,
            },
            Request::VisualInput {
                events: vec![InputEvent::Key {
                    key: "Enter".to_string(),
                    modifiers: Modifiers::default(),
                }],
                viewport,
                base: None,
                find: None,
                images: None,
            },
            Request::VisualInput {
                events: vec![
                    InputEvent::Focus {
                        node: Some(NodeId(42)),
                    },
                    InputEvent::Text {
                        text: "typed".to_string(),
                    },
                ],
                viewport,
                base: None,
                find: Some("typed".to_string()),
                images: None,
            },
            Request::Print {
                tab_id: None,
                settings: crate::PrintSettings::letter(8, 16),
            },
            Request::VisualRevealMatch {
                viewport,
                base: Some(9),
                find: "pane".to_string(),
                context: NodeId(17),
                source: 4..8,
                images: None,
            },
        ] {
            let encoded = encode_request(&request).expect("encode request");
            assert_eq!(decode_request(&encoded).expect("decode request"), request);
        }
    }

    #[test]
    fn visual_responses_round_trip_with_bmux_codec() {
        use crate::visual::tests::snapshot;
        let base = snapshot("second band");
        let next = snapshot("edited band");
        for frame in [
            crate::VisualFrame::full(&base, 1),
            crate::VisualFrame::delta(&next, 2, Some((1, &base))),
        ] {
            let response = Response::Visual(Box::new(crate::VisualUpdate {
                tab_id: trowser_session_models::TabId::new("tab-0"),
                url: "file:///tmp/page.html".to_string(),
                title: "Visual".to_string(),
                frame,
                focus: Some(bmux_html_models::NodeId(2)),
                navigated: false,
                notice: Some("form posts are not supported yet".to_string()),
                reveal: None,
                matches: vec![crate::VisualMatch {
                    context: bmux_html_models::NodeId(3),
                    source: 0..6,
                    rects: vec![bmux_html_models::CellRect::new(0, 2, 6, 1)],
                    hidden: false,
                }],
                wake_ms: Some(250),
                rasters: vec![crate::IslandRaster {
                    island: bmux_html_models::IslandId(4),
                    hash: 0xfeed,
                    pixels: Some(bmux_html_models::RasterImage {
                        size: bmux_html_models::PixelSize::new(1, 1),
                        rgba: vec![255, 0, 0, 255].into(),
                    }),
                }],
                unconsumed_scroll: None,
            }));
            let encoded = encode_response(&response).expect("encode response");
            let decoded = decode_response(&encoded).expect("decode response");
            assert_eq!(decoded, response);
            let Response::Visual(update) = decoded else {
                unreachable!("decoded a visual response")
            };
            let rebuilt = update.frame.apply(Some(&base)).expect("apply");
            assert_eq!(
                rebuilt,
                if update.frame.base.is_some() {
                    next.clone()
                } else {
                    base.clone()
                }
            );
        }
    }

    #[test]
    fn settling_round_trips_with_bmux_codec() {
        for tab_id in [None, Some(trowser_session_models::TabId::new("tab-3"))] {
            let request = Request::Settle {
                tab_id,
                max_wait_ms: 1000,
            };
            let encoded = encode_request(&request).expect("encode request");
            assert_eq!(decode_request(&encoded).expect("decode request"), request);
        }
        for state in [
            crate::SettleState::Settled,
            crate::SettleState::Running,
            crate::SettleState::Unsupported,
        ] {
            let response = Response::Settled {
                state,
                waited_ms: 250,
            };
            let encoded = encode_response(&response).expect("encode response");
            assert_eq!(
                decode_response(&encoded).expect("decode response"),
                response
            );
        }
    }

    #[test]
    fn printed_pages_round_trip_with_bmux_codec() {
        let response = Response::Printed {
            pages: vec![crate::PrintedPage {
                index: 1,
                name: Some("wide".to_string()),
                left: true,
                blank: false,
                size: (320.0, 160.0),
                margins: [16.0, 0.0, 0.0, 0.0],
                snapshot: crate::visual::tests::snapshot("printed page"),
                raster: Some(bmux_html_models::RasterImage {
                    size: bmux_html_models::PixelSize::new(1, 1),
                    rgba: vec![0, 128, 0, 255].into(),
                }),
            }],
        };
        let encoded = encode_response(&response).expect("encode response");
        assert_eq!(
            decode_response(&encoded).expect("decode response"),
            response
        );
    }

    #[test]
    fn page_notices_round_trip_with_bmux_codec() {
        let response = Response::Snapshot {
            page: trowser_render::SemanticPage {
                failed: true,
                notice: Some(trowser_render::PageNotice {
                    title: "This page looks empty here".to_string(),
                    detail: "Chromium could not open it: timed out".to_string(),
                    retry: true,
                }),
                ..trowser_render::SemanticPage::default()
            },
        };
        let encoded = encode_response(&response).expect("encode response");
        assert_eq!(
            decode_response(&encoded).expect("decode response"),
            response
        );
    }

    #[test]
    fn tab_listings_with_backends_round_trip() {
        use trowser_session_models::{SessionSnapshot, TabBackend, TabHistory, TabId, TabSummary};
        let response = Response::Tabs(SessionSnapshot {
            tabs: vec![
                TabSummary {
                    id: TabId::new("tab-1"),
                    backend: Some(TabBackend::Native),
                    backend_fallback: true,
                    history: Some(TabHistory {
                        back: true,
                        forward: true,
                    }),
                    ..TabSummary::default()
                },
                TabSummary {
                    id: TabId::new("tab-2"),
                    backend: Some(TabBackend::Cdp),
                    ..TabSummary::default()
                },
            ],
            active_tab: Some(TabId::new("tab-1")),
        });
        let encoded = encode_response(&response).expect("encode response");
        assert_eq!(
            decode_response(&encoded).expect("decode response"),
            response
        );
    }

    #[test]
    fn hello_with_native_capability_round_trips() {
        let response = Response::Hello(ServerHello {
            protocol_version: super::PROTOCOL_VERSION,
            capabilities: ProtocolCapabilities {
                semantic_snapshots: true,
                native_backend: true,
                visual_frames: true,
                ..ProtocolCapabilities::default()
            },
        });
        let encoded = encode_response(&response).expect("encode response");
        assert_eq!(
            decode_response(&encoded).expect("decode response"),
            response
        );
    }

    #[test]
    fn console_requests_and_answers_round_trip() {
        use trowser_session_models::TabId;

        for request in [
            Request::Console {
                tab_id: Some(TabId::new("tab-1")),
                after: Some(ConsoleCursor {
                    seq: 7,
                    repeated: 2,
                }),
                limit: 100,
            },
            Request::Console {
                tab_id: None,
                after: None,
                limit: 0,
            },
            Request::ClearConsole { tab_id: None },
        ] {
            let encoded = encode_request(&request).expect("encode request");
            assert_eq!(decode_request(&encoded).expect("decode request"), request);
        }
        let mut log = ConsoleLog::new();
        log.navigated("https://a.test/");
        for level in [
            ConsoleLevel::Debug,
            ConsoleLevel::Info,
            ConsoleLevel::Warn,
            ConsoleLevel::Error,
            ConsoleLevel::Error,
        ] {
            log.log(level, "said\nmore", Some("https://a.test/:3"));
        }
        let part = log.read(None, 10, 1000);
        assert_eq!(part.entries.last().map(|entry| entry.repeated), Some(2));
        for part in [part, ConsolePart::default()] {
            let tab_id = TabId::new("tab-1");
            let response = Response::Console { tab_id, part };
            let encoded = encode_response(&response).expect("encode response");
            assert_eq!(
                decode_response(&encoded).expect("decode response"),
                response
            );
        }
    }
}
