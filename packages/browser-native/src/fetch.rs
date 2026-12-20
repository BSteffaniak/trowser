//! Fetching documents: `http(s)://` over `switchy_http`, `file://` URLs and
//! local paths from disk.
//!
//! Every fetch is bounded by [`FetchLimits`]: redirects are followed here (so
//! the final URL is known for resolving relative links), one deadline covers
//! the whole exchange, and bodies larger than the size limit are refused.

use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use switchy_http::native::Client;
use switchy_http_wire::{Url, redirect};

use crate::NativeError;
use crate::form::FormBody;

/// Bounds applied to every fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchLimits {
    /// Redirects followed per navigation.
    pub max_redirects: usize,
    /// Deadline for one navigation: connecting, every redirect and the body.
    pub timeout: Duration,
    /// Deadline for establishing one connection (TCP and TLS).
    pub connect_timeout: Duration,
    /// Largest document body accepted, in bytes.
    pub max_bytes: u64,
    /// `User-Agent` sent with HTTP requests.
    pub user_agent: String,
}

impl Default for FetchLimits {
    fn default() -> Self {
        Self {
            max_redirects: 10,
            timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            max_bytes: 16 * 1024 * 1024,
            user_agent: concat!("trowser/", env!("CARGO_PKG_VERSION")).to_string(),
        }
    }
}

/// What a fetched body is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentKind {
    /// An HTML document.
    Html,
    /// Plain text (shown preformatted).
    Text,
}

/// A fetched document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedDocument {
    /// The final URL, after redirects (relative references resolve against it).
    pub url: String,
    /// The HTTP status, or 200 for local files.
    pub status: u16,
    /// What the body is.
    pub kind: ContentKind,
    /// The decoded body.
    pub source: String,
}

impl FetchedDocument {
    /// The body as HTML: plain text is wrapped in an escaped `<pre>`.
    #[must_use]
    pub fn html(&self) -> String {
        match self.kind {
            ContentKind::Html => self.source.clone(),
            ContentKind::Text => format!(
                "<!doctype html><html><head><title>{}</title></head><body><pre>{}</pre></body></html>",
                escape_html(file_name(&self.url)),
                escape_html(&self.source)
            ),
        }
    }
}

/// Fetches documents under [`FetchLimits`]. Cloning shares the HTTP client
/// (and its idle connections).
#[derive(Debug, Clone)]
pub struct Fetcher {
    limits: FetchLimits,
    client: Option<Client>,
}

impl Fetcher {
    /// A fetcher with `limits`. The HTTP client is created now; when the
    /// platform's TLS setup fails, local files still work and HTTP fetches
    /// report the failure.
    #[must_use]
    pub fn new(limits: FetchLimits) -> Self {
        let client = Client::builder()
            // Redirects are followed here so the final URL is known.
            .redirect_limit(0)
            .connect_timeout(limits.connect_timeout)
            .user_agent(&limits.user_agent)
            .build()
            .ok();
        Self { limits, client }
    }

    /// The limits this fetcher applies.
    #[must_use]
    pub const fn limits(&self) -> &FetchLimits {
        &self.limits
    }

    /// Fetch `url`: an `http(s)://` URL, a `file://` URL, or a local path.
    ///
    /// # Errors
    ///
    /// * The URL is not one of those, or a local file cannot be read.
    /// * The HTTP exchange fails, times out, redirects too often, or the body
    ///   exceeds the size limit.
    /// * The response is not HTML or text.
    pub async fn fetch(&self, url: &str) -> Result<FetchedDocument, NativeError> {
        self.navigate(url, None).await
    }

    /// Submit a form: POST `body` to `url` and fetch the document it answers
    /// with, following redirects (303, and 301/302 after a POST, continue as
    /// a GET without the body; 307 and 308 repeat the POST). A local file
    /// cannot receive a POST: it is loaded instead, as browsers do for
    /// `file:` actions.
    ///
    /// # Errors
    ///
    /// * As [`Self::fetch`].
    pub async fn post(&self, url: &str, body: FormBody) -> Result<FetchedDocument, NativeError> {
        self.navigate(url, Some(body)).await
    }

    async fn navigate(
        &self,
        url: &str,
        body: Option<FormBody>,
    ) -> Result<FetchedDocument, NativeError> {
        match classify(url) {
            Location::Local(path) => read_local(&path, self.limits.max_bytes),
            Location::Http => {
                let response = self.fetch_http(url, body).await?;
                let kind = content_kind(&response.content_type).ok_or_else(|| {
                    NativeError::UnsupportedContent(response.content_type.clone())
                })?;
                if response.body.is_empty() && response.status >= 400 {
                    return Err(NativeError::Fetch(format!(
                        "HTTP status {}",
                        response.status
                    )));
                }
                Ok(FetchedDocument {
                    url: response.url,
                    status: response.status,
                    kind,
                    source: decode(&response.body, charset(&response.content_type)),
                })
            }
            Location::Unsupported => Err(NativeError::UnsupportedUrl(url.to_string())),
        }
    }

    /// [`Self::fetch`] from synchronous code: the fetch runs on its own
    /// thread with its own runtime, so this may be called from any thread,
    /// including one that is driving an async runtime.
    ///
    /// # Errors
    ///
    /// * As [`Self::fetch`], or the fetch thread cannot start.
    pub fn fetch_blocking(&self, url: &str) -> Result<FetchedDocument, NativeError> {
        if let Location::Local(path) = classify(url) {
            return read_local(&path, self.limits.max_bytes);
        }
        let fetcher = self.clone();
        let url = url.to_string();
        run_blocking(async move { fetcher.fetch(&url).await })
    }

    /// The body of an `http(s)://` subresource, whatever its type, from
    /// synchronous code (see [`Self::fetch_blocking`]).
    ///
    /// # Errors
    ///
    /// * The URL is not HTTP(S), the exchange fails, the status is an error,
    ///   or the body exceeds the size limit.
    pub fn fetch_bytes_blocking(&self, url: &str) -> Result<Vec<u8>, NativeError> {
        if classify(url) != Location::Http {
            return Err(NativeError::UnsupportedUrl(url.to_string()));
        }
        let fetcher = self.clone();
        let url = url.to_string();
        let response = run_blocking(async move { fetcher.fetch_http(&url, None).await })?;
        if response.status >= 400 {
            return Err(NativeError::Fetch(format!(
                "HTTP status {}",
                response.status
            )));
        }
        Ok(response.body)
    }

    /// One bounded HTTP exchange, following redirects, under the deadline.
    async fn fetch_http(
        &self,
        url: &str,
        body: Option<FormBody>,
    ) -> Result<HttpResponse, NativeError> {
        let deadline = self.limits.timeout;
        switchy_async::time::timeout(deadline, self.exchange(url, body))
            .await
            .map_err(|_| NativeError::Fetch(format!("timed out after {deadline:?}")))?
    }

    /// One request (a POST when `body` is given), then its redirects.
    async fn exchange(
        &self,
        url: &str,
        mut body: Option<FormBody>,
    ) -> Result<HttpResponse, NativeError> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| NativeError::Fetch("TLS is unavailable on this platform".to_string()))?;
        let mut current = Url::parse(url).map_err(|error| NativeError::Fetch(error.to_string()))?;
        let mut method = if body.is_some() { "POST" } else { "GET" }.to_string();
        let mut followed = 0;
        loop {
            let mut request = client.request_to(&method, current.clone()).header(
                "accept",
                "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.5",
            );
            if let Some(body) = &body {
                request = request
                    .header("content-type", &body.content_type)
                    .body(body.bytes.clone());
            }
            let response = request
                .send()
                .await
                .map_err(|error| NativeError::Fetch(error.to_string()))?;
            let status = response.status();
            let location = response.headers().get("location").map(str::to_owned);
            match redirect::next_hop(
                &current,
                &method,
                status,
                location.as_deref(),
                followed,
                self.limits.max_redirects,
                false,
            ) {
                Ok(Some(hop)) => {
                    drop(response);
                    if !hop.keep_body {
                        body = None;
                    }
                    method = hop.method;
                    current = hop.url;
                    followed += 1;
                    continue;
                }
                Ok(None) => {}
                Err(refusal) => {
                    return Err(NativeError::Fetch(format!("redirect refused: {refusal:?}")));
                }
            }
            let content_type = response
                .headers()
                .get("content-type")
                .unwrap_or("text/html")
                .to_ascii_lowercase();
            let body = response
                .bytes_limited(self.limits.max_bytes)
                .await
                .map_err(|error| NativeError::Fetch(error.to_string()))?;
            return Ok(HttpResponse {
                url: current.to_string(),
                status,
                content_type,
                body,
            });
        }
    }
}

/// A completed HTTP exchange.
struct HttpResponse {
    url: String,
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

/// Run `future` to completion on a new thread with its own runtime.
fn run_blocking<T: Send + 'static>(
    future: impl Future<Output = Result<T, NativeError>> + Send + 'static,
) -> Result<T, NativeError> {
    let worker = switchy_thread::thread::Builder::new()
        .name("trowser-native-fetch".to_string())
        .spawn(move || {
            let runtime = switchy_async::runtime::Builder::new()
                .build()
                .map_err(|error| NativeError::Fetch(format!("runtime: {error}")))?;
            runtime.block_on(future)
        })
        .map_err(|error| NativeError::Fetch(format!("cannot start fetch thread: {error}")))?;
    worker
        .join()
        .map_err(|_| NativeError::Fetch("the fetch thread panicked".to_string()))?
}

/// Where a URL points.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Location {
    Local(PathBuf),
    Http,
    Unsupported,
}

fn classify(url: &str) -> Location {
    let lower = url.trim_start().to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Location::Http;
    }
    if lower.starts_with("file:") {
        return file_url_to_path(url).map_or(Location::Unsupported, Location::Local);
    }
    if !url.contains("://") && !url.is_empty() {
        return Location::Local(PathBuf::from(url));
    }
    Location::Unsupported
}

/// Whether `url` names a local document (`file://` or a filesystem path).
#[must_use]
pub fn is_local_url(url: &str) -> bool {
    matches!(classify(url), Location::Local(_))
}

/// The filesystem path of a `file:` URL (percent-decoded; the host must be
/// empty or `localhost`).
#[must_use]
pub fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let rest = url
        .get(..5)?
        .eq_ignore_ascii_case("file:")
        .then(|| &url[5..])?;
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let path = if let Some(authority_path) = rest.strip_prefix("//") {
        let slash = authority_path.find('/').unwrap_or(authority_path.len());
        let host = &authority_path[..slash];
        if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
            return None;
        }
        &authority_path[slash..]
    } else {
        rest
    };
    if !path.starts_with('/') {
        return None;
    }
    let bytes = percent_decode(path);
    Some(PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()))
}

/// The `file://` URL of an absolute path, percent-encoding what a URL path
/// cannot hold.
#[must_use]
pub fn path_to_file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    for byte in path.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@".contains(&byte) {
            url.push(char::from(byte));
        } else {
            let _ = write!(url, "%{byte:02X}");
        }
    }
    url
}

fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = input.get(index + 1..index + 3)
            && let Ok(value) = u8::from_str_radix(hex, 16)
        {
            out.push(value);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    out
}

fn read_local(path: &Path, max_bytes: u64) -> Result<FetchedDocument, NativeError> {
    let path = std::fs::canonicalize(path)
        .map_err(|error| NativeError::Fetch(format!("{}: {error}", path.display())))?;
    if path.is_dir() {
        return Ok(directory_listing(&path));
    }
    let bytes = read_bytes(&path, max_bytes)?;
    let extension = path
        .extension()
        .map_or_default(|extension| extension.to_string_lossy().to_ascii_lowercase());
    let kind = match extension.as_str() {
        "html" | "htm" | "xhtml" | "svg" => ContentKind::Html,
        _ if std::str::from_utf8(&bytes).is_ok() => ContentKind::Text,
        _ => {
            return Err(NativeError::UnsupportedContent(format!(
                ".{extension} file"
            )));
        }
    };
    Ok(FetchedDocument {
        url: path_to_file_url(&path),
        status: 200,
        kind,
        source: decode(&bytes, None),
    })
}

/// The bytes of a local file, refusing files larger than `max_bytes`.
///
/// # Errors
///
/// * The file cannot be read or is too large.
pub fn read_bytes(path: &Path, max_bytes: u64) -> Result<Vec<u8>, NativeError> {
    let file = std::fs::File::open(path)
        .map_err(|error| NativeError::Fetch(format!("{}: {error}", path.display())))?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| NativeError::Fetch(format!("{}: {error}", path.display())))?;
    if bytes.len() as u64 > max_bytes {
        return Err(NativeError::Fetch(format!(
            "{} is larger than {max_bytes} bytes",
            path.display()
        )));
    }
    Ok(bytes)
}

/// A directory shown as a page of links to its entries.
fn directory_listing(path: &Path) -> FetchedDocument {
    let mut entries = std::fs::read_dir(path).map_or_default(|entries| {
        entries
            .filter_map(Result::ok)
            .map(|entry| {
                let mut name = entry.file_name().to_string_lossy().into_owned();
                if entry.path().is_dir() {
                    name.push('/');
                }
                name
            })
            .collect::<Vec<_>>()
    });
    entries.sort();
    let title = escape_html(&path.to_string_lossy());
    let mut html = format!(
        "<!doctype html><html><head><title>Index of {title}</title></head><body><main><h1>Index of {title}</h1><ul>"
    );
    if path.parent().is_some() {
        html.push_str("<li><a href=\"../\">../</a></li>");
    }
    for name in entries {
        let href = path_to_file_url(Path::new(&name));
        let href = href.trim_start_matches("file://");
        let _ = write!(
            html,
            "<li><a href=\"{}\">{}</a></li>",
            escape_html(href),
            escape_html(&name)
        );
    }
    html.push_str("</ul></main></body></html>");
    let mut url = path_to_file_url(path);
    if !url.ends_with('/') {
        url.push('/');
    }
    FetchedDocument {
        url,
        status: 200,
        kind: ContentKind::Html,
        source: html,
    }
}

fn content_kind(content_type: &str) -> Option<ContentKind> {
    let mime = content_type.split(';').next().unwrap_or_default().trim();
    match mime {
        "text/html" | "application/xhtml+xml" | "image/svg+xml" | "" => Some(ContentKind::Html),
        _ if mime.starts_with("text/") => Some(ContentKind::Text),
        "application/json" | "application/xml" | "application/javascript" => {
            Some(ContentKind::Text)
        }
        _ => None,
    }
}

fn charset(content_type: &str) -> Option<&str> {
    content_type.split(';').skip(1).find_map(|parameter| {
        let (name, value) = parameter.split_once('=')?;
        (name.trim() == "charset").then(|| value.trim().trim_matches('"'))
    })
}

/// Decode a body. UTF-8 is the default; single-byte Latin encodings map each
/// byte to its code point (exact for ISO-8859-1, close for windows-1252).
fn decode(bytes: &[u8], charset: Option<&str>) -> String {
    if matches!(
        charset,
        Some("iso-8859-1" | "latin1" | "windows-1252" | "us-ascii" | "ascii")
    ) {
        return bytes.iter().map(|&byte| char::from(byte)).collect();
    }
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

fn file_name(url: &str) -> &str {
    url.trim_end_matches('/').rsplit('/').next().unwrap_or(url)
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{
        ContentKind, FetchLimits, Fetcher, charset, content_kind, decode, file_url_to_path,
        is_local_url, path_to_file_url,
    };

    #[test]
    fn file_urls_round_trip_paths() {
        let path = Path::new("/tmp/a dir/ü#1.html");
        let url = path_to_file_url(path);
        assert_eq!(url, "file:///tmp/a%20dir/%C3%BC%231.html");
        assert_eq!(file_url_to_path(&url), Some(path.to_path_buf()));
        assert_eq!(
            file_url_to_path("file://localhost/x/y.html#top"),
            Some(PathBuf::from("/x/y.html"))
        );
        assert_eq!(file_url_to_path("file://remote/x"), None);
    }

    #[test]
    fn classifies_local_and_remote_urls() {
        assert!(is_local_url("file:///tmp/x.html"));
        assert!(is_local_url("./page.html"));
        assert!(!is_local_url("https://example.com/"));
        assert!(!is_local_url("ftp://example.com/"));
    }

    #[test]
    fn content_types_and_charsets() {
        assert_eq!(
            content_kind("text/html; charset=utf-8"),
            Some(ContentKind::Html)
        );
        assert_eq!(content_kind("text/markdown"), Some(ContentKind::Text));
        assert_eq!(content_kind("image/png"), None);
        assert_eq!(
            charset(
                "text/html; charset=\"ISO-8859-1\""
                    .to_ascii_lowercase()
                    .as_str()
            ),
            Some("iso-8859-1")
        );
        assert_eq!(decode(b"caf\xe9", Some("iso-8859-1")), "café");
        assert_eq!(decode(b"\xEF\xBB\xBFhi", None), "hi");
    }

    #[test]
    fn reads_local_files_within_the_size_limit() {
        let dir = std::env::temp_dir().join(format!("trowser-native-fetch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("page.html");
        std::fs::write(&file, "<p>hello</p>").unwrap();
        let fetcher = Fetcher::new(FetchLimits::default());
        let document = fetcher.fetch_blocking(&path_to_file_url(&file)).unwrap();
        assert_eq!(document.kind, ContentKind::Html);
        assert_eq!(document.source, "<p>hello</p>");
        assert!(document.url.starts_with("file:///"));

        let small = Fetcher::new(FetchLimits {
            max_bytes: 4,
            ..FetchLimits::default()
        });
        assert!(small.fetch_blocking(file.to_str().unwrap()).is_err());

        let listing = fetcher.fetch_blocking(dir.to_str().unwrap()).unwrap();
        assert!(listing.source.contains("page.html"), "{}", listing.source);
        assert!(listing.url.ends_with('/'));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn text_is_wrapped_in_escaped_pre() {
        let fetched = super::FetchedDocument {
            url: "file:///notes.txt".to_string(),
            status: 200,
            kind: ContentKind::Text,
            source: "<b>not bold</b>".to_string(),
        };
        let html = fetched.html();
        assert!(
            html.contains("<pre>&lt;b&gt;not bold&lt;/b&gt;</pre>"),
            "{html}"
        );
        assert!(html.contains("<title>notes.txt</title>"));
    }
}
