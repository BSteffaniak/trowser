//! Loading pages through both backends and comparing them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use thiserror::Error;
use trowser_browser::{InspectRequest, PageInspection};
use trowser_browser_cdp::{
    CdpBackendConfig, CdpBrowser, CdpResourcePolicy, discover_browser_binary,
};
use trowser_browser_native::{NativeBackendConfig, NativeBrowser, path_to_file_url};
use trowser_session_models::TabId;

use crate::compare::{CompareOptions, compare};
use crate::report::{DiffReport, PageFailure};

/// Differential run errors that stop the whole run.
#[derive(Debug, Error)]
pub enum DiffError {
    /// No Chromium-compatible browser was found to act as the oracle.
    #[error(
        "no Chromium-compatible browser found (checked {0}); install one or run inside `nix shell nixpkgs#chromium`"
    )]
    ChromiumNotFound(String),
    /// Chromium could not be started.
    #[error("cannot start Chromium: {0}")]
    Chromium(String),
    /// The native backend could not be created.
    #[error("cannot start the native backend: {0}")]
    Native(String),
    /// A target is neither a URL nor an existing file.
    #[error("{0}: not a URL or an existing file")]
    Target(String),
}

/// How a differential run loads and compares pages.
#[derive(Debug, Clone, PartialEq)]
pub struct RunConfig {
    /// The Chromium binary; discovered on `PATH` when unset.
    pub chromium: Option<PathBuf>,
    /// What both backends collect.
    pub request: InspectRequest,
    /// Comparison tolerances.
    pub options: CompareOptions,
    /// Whether the native backend runs page scripts (Chromium always does).
    pub native_scripts: bool,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            chromium: None,
            request: InspectRequest::default(),
            options: CompareOptions::default(),
            native_scripts: true,
        }
    }
}

/// The Chromium binary a run would use, if one can be found.
#[must_use]
pub fn find_chromium(configured: Option<&PathBuf>) -> Option<PathBuf> {
    discover_browser_binary(configured).binary
}

/// The URL for a target: `http(s)://`, `file://` and `about:` URLs pass
/// through; anything else must be an existing file and becomes a `file://`
/// URL of its absolute path.
///
/// # Errors
///
/// * The target is not a URL and no such file exists.
pub fn target_url(target: &str) -> Result<String, DiffError> {
    let lower = target.to_ascii_lowercase();
    if ["http://", "https://", "file://", "about:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
    {
        return Ok(target.to_string());
    }
    let path = Path::new(target);
    let path = std::fs::canonicalize(path).map_err(|_| DiffError::Target(target.to_string()))?;
    if !path.is_file() {
        return Err(DiffError::Target(target.to_string()));
    }
    Ok(path_to_file_url(&path))
}

/// Load every target through Chromium (the oracle) and the native backend
/// (the subject) and compare them.
///
/// Pages that fail on either backend are reported as failures; the run
/// itself fails only when a backend cannot start or a target cannot be
/// resolved.
///
/// Chromium starts headless with a temporary profile and no resource
/// blocking, so both backends see the same subresources; it is shut down
/// before this returns.
///
/// # Errors
///
/// * No Chromium is found, Chromium or the native backend cannot start, or a
///   target is neither a URL nor an existing file.
pub async fn run(config: &RunConfig, targets: &[String]) -> Result<DiffReport, DiffError> {
    let urls = targets
        .iter()
        .map(|target| target_url(target))
        .collect::<Result<Vec<_>, _>>()?;
    let discovery = discover_browser_binary(config.chromium.as_ref());
    let Some(binary) = discovery.binary else {
        return Err(DiffError::ChromiumNotFound(discovery.candidates.join(", ")));
    };
    let native = Arc::new(
        NativeBrowser::new(&NativeBackendConfig {
            scripts: config.native_scripts,
            ..NativeBackendConfig::default()
        })
        .map_err(|error| DiffError::Native(error.to_string()))?,
    );
    let mut chromium = CdpBrowser::launch(&CdpBackendConfig {
        browser_binary: Some(binary),
        headless: true,
        resource_policy: CdpResourcePolicy {
            block_images: false,
            block_media: false,
            block_fonts: false,
            block_ads: false,
            block_trackers: false,
        },
        profile_dir: None,
        ..CdpBackendConfig::default()
    })
    .await
    .map_err(|error| DiffError::Chromium(error.to_string()))?;

    let mut pages = Vec::new();
    let mut failures = Vec::new();
    for (index, url) in urls.iter().enumerate() {
        profiling::scope!("differential_page");
        let tab = TabId::new(format!("diff-{index}"));
        let oracle = chromium
            .inspect_tab(tab.clone(), url, &config.request)
            .await
            .map_err(|error| error.to_string());
        let _ = chromium.close_tab(&tab).await;
        let subject = inspect_native(Arc::clone(&native), tab, url, &config.request).await;
        match (oracle, subject) {
            (Ok(oracle), Ok(subject)) => pages.push(compare(&oracle, &subject, &config.options)),
            (oracle, subject) => {
                for (backend, result) in [("chromium", oracle.err()), ("native", subject.err())] {
                    if let Some(error) = result {
                        failures.push(PageFailure {
                            url: trowser_render::sanitize_terminal_text(url),
                            backend: backend.to_string(),
                            error: trowser_render::sanitize_terminal_text(&error),
                        });
                    }
                }
            }
        }
    }
    let _ = chromium.shutdown().await;
    Ok(DiffReport::new(config.options.clone(), pages, failures))
}

/// Load and inspect `url` on the native backend, off the async runtime (the
/// native document worker blocks).
async fn inspect_native(
    native: Arc<NativeBrowser>,
    tab: TabId,
    url: &str,
    request: &InspectRequest,
) -> Result<PageInspection, String> {
    let url = url.to_string();
    let request = request.clone();
    tokio::task::spawn_blocking(move || {
        native.load_blocking(&tab, &url)?;
        let inspection = native.inspect(&tab, &request);
        native.close_tab(&tab);
        let mut inspection = inspection?;
        inspection.url = url;
        Ok::<_, trowser_browser_native::NativeError>(inspection)
    })
    .await
    .map_err(|error| format!("native worker: {error}"))?
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{DiffError, target_url};

    #[test]
    fn targets_resolve_to_urls() {
        assert_eq!(
            target_url("https://example.com/").unwrap(),
            "https://example.com/"
        );
        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        let url = target_url(manifest).unwrap();
        assert!(url.starts_with("file:///"));
        assert!(url.ends_with("/differential/Cargo.toml"));
        assert!(matches!(
            target_url("/definitely/not/here.html"),
            Err(DiffError::Target(_))
        ));
    }
}
