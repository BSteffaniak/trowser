//! Subresources (stylesheets, images, fonts) a hosted document asks for.
//!
//! The engine never opens files itself: page assets under a local document's
//! directory come from this resolver, which applies the daemon's local-file
//! policy, blocked resource classes and size limit. Network requests go
//! through the network stack instead (see [`crate::net`]).

use bmux_html::{AssetRequest, AssetResolver};

use crate::fetch::file_url_to_path;

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "avif", "bmp", "ico", "svg",
];
const FONT_EXTENSIONS: &[&str] = &["woff", "woff2", "ttf", "otf", "eot"];

/// Which subresources documents may load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent resource classes, as in the daemon's resource policy"
)]
pub struct SubresourcePolicy {
    /// Load subresources from disk for local documents.
    pub local: bool,
    /// Load subresources over HTTP(S).
    pub network: bool,
    /// Refuse images.
    pub block_images: bool,
    /// Refuse web fonts.
    pub block_fonts: bool,
}

impl Default for SubresourcePolicy {
    fn default() -> Self {
        Self {
            local: true,
            network: true,
            block_images: false,
            block_fonts: false,
        }
    }
}

/// Answers a document's local subresource requests under a
/// [`SubresourcePolicy`].
#[derive(Debug, Clone)]
pub struct NativeAssets {
    max_bytes: u64,
    policy: SubresourcePolicy,
}

impl NativeAssets {
    /// A resolver reading files of at most `max_bytes` under `policy`.
    #[must_use]
    pub const fn new(max_bytes: u64, policy: SubresourcePolicy) -> Self {
        Self { max_bytes, policy }
    }

    fn blocked(&self, url: &str) -> bool {
        let path = url.split(['?', '#']).next().unwrap_or_default();
        let extension = path
            .rsplit_once('.')
            .map_or_default(|(_, extension)| extension.to_ascii_lowercase());
        (self.policy.block_images && IMAGE_EXTENSIONS.contains(&extension.as_str()))
            || (self.policy.block_fonts && FONT_EXTENSIONS.contains(&extension.as_str()))
    }
}

impl AssetResolver for NativeAssets {
    fn resolve(&self, request: &AssetRequest) -> Option<Vec<u8>> {
        if self.blocked(&request.url) {
            return None;
        }
        if !self.policy.local || !request.url.get(..5)?.eq_ignore_ascii_case("file:") {
            return None;
        }
        let path = file_url_to_path(&request.url)?;
        crate::fetch::read_bytes(&path, self.max_bytes).ok()
    }
}

#[cfg(test)]
mod tests {
    use bmux_html::{AssetRequest, AssetResolver as _};

    use super::{NativeAssets, SubresourcePolicy};
    use crate::fetch::path_to_file_url;

    #[test]
    fn local_assets_resolve_and_blocked_classes_do_not() {
        let dir =
            std::env::temp_dir().join(format!("trowser-native-assets-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("site.css"), "p { color: red }").unwrap();
        std::fs::write(dir.join("logo.png"), [1, 2, 3]).unwrap();
        let assets = NativeAssets::new(
            1024,
            SubresourcePolicy {
                block_images: true,
                ..SubresourcePolicy::default()
            },
        );
        let request = |name: &str| AssetRequest {
            url: path_to_file_url(&dir.join(name)),
            relative_path: Some(name.to_string()),
            network: false,
        };
        assert_eq!(
            assets.resolve(&request("site.css")).as_deref(),
            Some(&b"p { color: red }"[..])
        );
        assert_eq!(assets.resolve(&request("logo.png")), None);
        assert_eq!(assets.resolve(&request("missing.css")), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
