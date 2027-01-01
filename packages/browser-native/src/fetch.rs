//! Fetching documents: `http(s)://` through the native network stack
//! (`bmux_web_fetch` over `switchy_http`, see [`crate::net`]), `file://` URLs
//! and local paths from disk.
//!
//! Every fetch is bounded by [`FetchLimits`]: fetch follows redirects (so
//! the final URL is known for resolving relative links), one deadline covers
//! the whole navigation, every exchange has its own deadline, and bodies
//! larger than the size limit are refused. Navigations and form submissions
//! send and store the profile's cookies, and the document's response headers
//! (CSP, `Referrer-Policy`) come back with it.

use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use bmux_html::fetch::transport::Streaming;
use bmux_html::fetch::{AddressKind, RedirectMode, Request, Response, Url};
use bmux_html::{EarlyLoads, OpenDocument};

use crate::NativeError;
use crate::form::FormBody;
use crate::net::{HttpTransport, ProfileCookies, document_fetch_config};

/// What navigations accept.
const DOCUMENT_ACCEPT: &str = "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.5";

/// Documents that are read at once while they come.
const MAX_STREAMED: usize = 16;

/// Bounds applied to every fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchLimits {
    /// Redirects followed per navigation.
    pub max_redirects: usize,
    /// Deadline for one navigation: connecting, every redirect and the body.
    pub timeout: Duration,
    /// Deadline for the head of a response that a script gets while it comes.
    pub script_request_timeout: Duration,
    /// Deadline for establishing one connection (TCP and TLS).
    pub connect_timeout: Duration,
    /// Largest document body accepted, in bytes.
    pub max_bytes: u64,
    /// `User-Agent` sent with HTTP requests.
    pub user_agent: String,
    /// Whether servers that say they speak HTTP/3 are asked over it (when built with
    /// `native-http3`).
    pub http3: bool,
}

impl Default for FetchLimits {
    fn default() -> Self {
        Self {
            max_redirects: 10,
            timeout: Duration::from_secs(30),
            script_request_timeout: Duration::from_secs(300),
            connect_timeout: Duration::from_secs(10),
            max_bytes: 16 * 1024 * 1024,
            user_agent: concat!("trowser/", env!("CARGO_PKG_VERSION")).to_string(),
            http3: true,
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
    /// The response's header fields (empty for local files). The engine
    /// applies its `Content-Security-Policy` and `Referrer-Policy`.
    pub headers: Vec<(String, String)>,
    /// Where it came from, if that is known (it is not behind a proxy).
    pub address: Option<AddressKind>,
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

    /// The value of response header `name` (ASCII case-insensitive), the
    /// first when there are several.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Fetches documents under [`FetchLimits`] through the native network stack,
/// with a profile's cookies. Cloning shares the transport (its connections
/// and network thread) and the cookie jar.
#[derive(Clone)]
pub struct Fetcher {
    limits: FetchLimits,
    transport: HttpTransport,
    cookies: Arc<ProfileCookies>,
    documents: bmux_html::fetch::Fetcher<HttpTransport>,
    /// The same, for documents that are read while they come.
    streamed: bmux_html::fetch::Fetcher<Streaming>,
}

impl std::fmt::Debug for Fetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fetcher")
            .field("limits", &self.limits)
            .field("cookies", &self.cookies.file())
            .finish_non_exhaustive()
    }
}

impl Fetcher {
    /// A fetcher with `limits` and an in-memory cookie jar.
    #[must_use]
    pub fn new(limits: FetchLimits) -> Self {
        Self::with_cookies(limits, Arc::new(ProfileCookies::in_memory()))
    }

    /// A fetcher with `limits` sending and storing `cookies`. The HTTP client
    /// is created now; when the platform's TLS setup fails, local files still
    /// work and HTTP fetches report the failure.
    #[must_use]
    pub fn with_cookies(limits: FetchLimits, cookies: Arc<ProfileCookies>) -> Self {
        Self::over(HttpTransport::new(limits), cookies)
    }

    /// A fetcher over `transport`, with its limits, sending and storing `cookies`.
    #[must_use]
    pub fn over(transport: HttpTransport, cookies: Arc<ProfileCookies>) -> Self {
        let limits = transport.limits().clone();
        let documents = bmux_html::fetch::Fetcher::new(
            transport.clone(),
            Arc::new(crate::net::NativeFetchHost::new(false, limits.max_bytes)),
            document_fetch_config(&limits, &cookies),
        );
        let streamed = documents.streaming(Streaming(Arc::new(transport.clone())), MAX_STREAMED);
        Self {
            limits,
            transport,
            cookies,
            documents,
            streamed,
        }
    }

    /// The limits this fetcher applies.
    #[must_use]
    pub const fn limits(&self) -> &FetchLimits {
        &self.limits
    }

    /// The transport (shared with the engine's subresource fetches).
    #[must_use]
    pub const fn transport(&self) -> &HttpTransport {
        &self.transport
    }

    /// The cookie jar.
    #[must_use]
    pub const fn cookies(&self) -> &Arc<ProfileCookies> {
        &self.cookies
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
        self.navigate_within_deadline(url, None).await
    }

    /// [`Self::fetch`], which loads what an HTML document asks for while the rest of it comes,
    /// and returns as soon as there is something of it to show: then the document has no
    /// source, which [`EarlyPage::Open`] gets as it comes. `begin` makes the loads when the
    /// document has begun (it gets it without its source); `failed` is told what cut an open
    /// document off.
    ///
    /// # Errors
    ///
    /// * As [`Self::fetch`], until the document is open.
    pub async fn fetch_early(
        &self,
        url: &str,
        begin: impl Fn(&FetchedDocument) -> Option<EarlyLoads> + Send + 'static,
        failed: impl FnOnce(&NativeError) + Send + 'static,
    ) -> Result<(FetchedDocument, Option<EarlyPage>), NativeError> {
        if classify(url) != Location::Http {
            return Ok((self.fetch(url).await?, None));
        }
        let opened = Arc::new(Mutex::new(None));
        let mut early = Early {
            begin,
            loads: None,
            head: None,
            has_begun: false,
            cut: Vec::new(),
            opened: Arc::clone(&opened),
        };
        let (fetcher, url) = (self.streamed.clone(), url.to_string());
        let mut fetching: Pin<Box<dyn Future<Output = _> + Send>> = Box::pin(async move {
            let request = navigation_request(&url, None)?;
            let came = |response: &Response, piece: &[u8]| early.came(&url, response, piece);
            let (response, body) = (fetcher.fetch_pieces(request, came).await)
                .map_err(|error| NativeError::Fetch(error.message))?;
            let document = http_response(&url, &response, body).document()?;
            Ok((
                document,
                early.loads.map(|loads| EarlyPage::Whole(Box::new(loads))),
            ))
        });
        let deadline = self.limits.timeout;
        let shown = std::future::poll_fn(|cx| {
            if let Poll::Ready(fetched) = fetching.as_mut().poll(cx) {
                return Poll::Ready(fetched.map(|whole| (whole, false)));
            }
            let opened = opened.lock().unwrap_or_else(PoisonError::into_inner).take();
            opened.map_or(Poll::Pending, |(document, page)| {
                Poll::Ready(Ok((
                    (document, Some(EarlyPage::Open(Box::new(page)))),
                    true,
                )))
            })
        });
        let (page, is_open) = switchy_async::time::timeout(deadline, shown)
            .await
            .map_err(|_| NativeError::Fetch(format!("timed out after {deadline:?}")))??;
        if is_open {
            // (Its own time limit applies to the rest.)
            (self.transport.spawner())(Box::pin(async move {
                if let Err(error) = fetching.await {
                    failed(&error);
                }
            }));
        }
        Ok(page)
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
        self.navigate_within_deadline(url, Some(body)).await
    }

    async fn navigate_within_deadline(
        &self,
        url: &str,
        body: Option<FormBody>,
    ) -> Result<FetchedDocument, NativeError> {
        let deadline = self.limits.timeout;
        switchy_async::time::timeout(deadline, self.navigate(url, body))
            .await
            .map_err(|_| NativeError::Fetch(format!("timed out after {deadline:?}")))?
    }

    async fn navigate(
        &self,
        url: &str,
        body: Option<FormBody>,
    ) -> Result<FetchedDocument, NativeError> {
        match classify(url) {
            Location::Local(path) => read_local(&path, self.limits.max_bytes),
            Location::Http => {
                let request = navigation_request(url, body)?;
                let (response, body) = (self.documents.fetch_bytes(request).await)
                    .map_err(|error| NativeError::Fetch(error.message))?;
                http_response(url, &response, body).document()
            }
            Location::Unsupported => Err(NativeError::UnsupportedUrl(url.to_string())),
        }
    }

    /// [`Self::fetch`] from synchronous code, which it blocks (on any thread,
    /// including one driving an async runtime: the exchanges run on the
    /// transport's network thread). Every exchange keeps its own deadline.
    ///
    /// # Errors
    ///
    /// * As [`Self::fetch`].
    pub fn fetch_blocking(&self, url: &str) -> Result<FetchedDocument, NativeError> {
        bmux_html::fetch::block_on(self.navigate(url, None))
    }
}

/// One navigation request (a POST when `body` is given), which follows redirects.
fn navigation_request(url: &str, body: Option<FormBody>) -> Result<Request, NativeError> {
    let parsed = Url::parse(url)
        .map_err(|error| NativeError::Fetch(format!("invalid URL {url}: {error:?}")))?;
    let mut request = Request::navigation(parsed, None).with_header("accept", DOCUMENT_ACCEPT);
    request.redirect_mode = RedirectMode::Follow;
    if let Some(body) = body {
        request = request
            .with_method("POST")
            .with_header("content-type", &body.content_type)
            .with_body(body.bytes);
        request.form_submission = true;
    }
    Ok(request)
}

/// What answered a navigation to `url`, with `body`.
fn http_response(url: &str, response: &Response, body: Vec<u8>) -> HttpResponse {
    let headers = response
        .header_list
        .iter()
        .map(|(name, value)| {
            (
                name.to_string(),
                String::from_utf8_lossy(value).into_owned(),
            )
        })
        .collect::<Vec<_>>();
    let content_type = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map_or_else(
            || "text/html".to_string(),
            |(_, value)| value.to_ascii_lowercase(),
        );
    HttpResponse {
        url: response
            .url()
            .map_or_else(|| url.to_string(), ToString::to_string),
        status: response.status,
        address: response.address,
        content_type,
        headers,
        body,
    }
}

/// A completed HTTP navigation.
struct HttpResponse {
    url: String,
    status: u16,
    address: Option<AddressKind>,
    content_type: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn document(self) -> Result<FetchedDocument, NativeError> {
        let kind = content_kind(&self.content_type)
            .ok_or_else(|| NativeError::UnsupportedContent(self.content_type.clone()))?;
        if self.body.is_empty() && self.status >= 400 {
            return Err(NativeError::Fetch(format!("HTTP status {}", self.status)));
        }
        Ok(FetchedDocument {
            url: self.url,
            status: self.status,
            kind,
            source: decode(&self.body, charset(&self.content_type)),
            headers: self.headers,
            address: self.address,
        })
    }
}

/// A page whose loads began before all of it was there ([`Fetcher::fetch_early`]).
#[derive(Debug)]
pub enum EarlyPage {
    /// All of it came.
    Whole(Box<EarlyLoads>),
    /// The rest of it still comes.
    Open(Box<OpenDocument>),
}

/// Loads what a document asks for while its source comes, and opens it once it has something
/// to show.
struct Early<F> {
    begin: F,
    loads: Option<EarlyLoads>,
    /// The document without its source, until it is open.
    head: Option<FetchedDocument>,
    has_begun: bool,
    /// The start of a character whose rest did not come yet.
    cut: Vec<u8>,
    opened: Arc<Mutex<Option<(FetchedDocument, OpenDocument)>>>,
}

impl<F: Fn(&FetchedDocument) -> Option<EarlyLoads>> Early<F> {
    /// The next `piece` of the body of `response` to a navigation to `url` is there.
    fn came(&mut self, url: &str, response: &Response, mut piece: &[u8]) {
        if !std::mem::replace(&mut self.has_begun, true) {
            let head = http_response(url, response, Vec::new());
            // (Others are looked at once they are decoded.)
            let is_utf8 = charset(&head.content_type).is_none_or(|charset| charset == "utf-8");
            if is_utf8
                && head.status < 400
                && let Ok(document) = head.document()
                && document.kind == ContentKind::Html
            {
                self.loads = (self.begin)(&document);
                self.head = Some(document);
            }
            piece = piece.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(piece);
        }
        let Some(loads) = &mut self.loads else {
            return;
        };
        self.cut.extend_from_slice(piece);
        let bytes = std::mem::take(&mut self.cut);
        let whole = match std::str::from_utf8(&bytes) {
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            _ => bytes.len(),
        };
        loads.source_came(&String::from_utf8_lossy(&bytes[..whole]));
        self.cut = bytes[whole..].to_vec();
        if loads.has_content()
            && let Some(document) = self.head.take()
            && let Some(page) = loads.open()
        {
            let mut opened = self.opened.lock().unwrap_or_else(PoisonError::into_inner);
            *opened = Some((document, page));
        }
    }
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
        headers: Vec::new(),
        address: Some(AddressKind::Loopback),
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
        headers: Vec::new(),
        address: Some(AddressKind::Loopback),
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
            headers: Vec::new(),
            address: None,
        };
        let html = fetched.html();
        assert!(
            html.contains("<pre>&lt;b&gt;not bold&lt;/b&gt;</pre>"),
            "{html}"
        );
        assert!(html.contains("<title>notes.txt</title>"));
    }
}
