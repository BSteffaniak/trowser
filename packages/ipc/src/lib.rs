#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! IPC protocol models for trowser.

use serde::{Deserialize, Serialize};
use trowser_render::{SemanticPage, SemanticViewport};
use trowser_session_models::{ActionId, SessionSnapshot, TabId};

/// Current trowser IPC protocol version.
///
/// Version 5 added [`BackendPreference`] to `Open` and `Navigate` and the
/// `native_backend` capability.
pub const PROTOCOL_VERSION: u16 = 5;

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
}

impl ViewportHint {
    /// Creates a terminal viewport hint from visible content cells.
    #[must_use]
    pub const fn from_terminal_cells(width_cells: u16, height_cells: u16) -> Self {
        Self {
            width_cells,
            height_cells,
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
}

/// Which browser backend a new tab should run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum BackendPreference {
    /// Chromium over CDP.
    #[default]
    Cdp,
    /// The native (`bmux_html`) backend.
    Native,
    /// Native for `file://` URLs and local paths, CDP otherwise.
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
        BackendPreference, ClientHello, ProtocolCapabilities, Request, Response, ServerHello,
        ServerStatus, decode_request, decode_response, encode_request, encode_response,
    };

    #[test]
    fn request_round_trips_with_bmux_codec() {
        for request in [
            Request::Hello(ClientHello::default()),
            Request::ScrollTo {
                y_px: 720,
                viewport: Some(super::ViewportHint::from_terminal_cells(100, 40)),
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
    fn hello_with_native_capability_round_trips() {
        let response = Response::Hello(ServerHello {
            protocol_version: super::PROTOCOL_VERSION,
            capabilities: ProtocolCapabilities {
                semantic_snapshots: true,
                native_backend: true,
                ..ProtocolCapabilities::default()
            },
        });
        let encoded = encode_response(&response).expect("encode response");
        assert_eq!(
            decode_response(&encoded).expect("decode response"),
            response
        );
    }
}
