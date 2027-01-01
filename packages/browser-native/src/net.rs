//! The native backend's network stack: `bmux_web_fetch` (WHATWG Fetch: CORS,
//! CSP, cookies, redirects, MIME sniffing) over trowser's `switchy_http`
//! client.
//!
//! * [`HttpTransport`] performs single HTTP exchanges (fetch follows
//!   redirects and keeps cookies itself, so its checks run at every hop) on
//!   one network thread shared by every document, under trowser's timeout,
//!   size limit and `User-Agent`. It serves both the daemon's async
//!   navigation fetches ([`Transport`]) and the engine's document workers
//!   ([`BlockingTransport`]), and hands scripts their responses while they
//!   come ([`StreamingTransport`]) and their sockets ([`SocketTransport`]).
//! * [`NativeFetchHost`] is the embedder side of fetch: the clock, `file:`
//!   URLs under trowser's local-file policy, and `blob:` storage.
//! * [`ProfileCookies`] is one browser profile's cookie jar, persisted as
//!   JSON in the profile's state directory and shared by top-level
//!   navigations and every page's subresource and script fetches.
//! * [`document_fetch_config`] and [`subresource_fetch_config`] map trowser's
//!   [`FetchLimits`] and [`SubresourcePolicy`] onto fetch's
//!   [`ResourcePolicy`].

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bmux_html::Spawn;
use bmux_html::fetch::body::BoxFuture;
use bmux_html::fetch::cookies::CookieStore;
use bmux_html::fetch::socket::{SocketAnswer, SocketRequest};
use bmux_html::fetch::{
    AddressKind, BlobEntry, BlockingTransport, Body, BodyStream, FetchConfig, FetchHost, FileData,
    HeaderList, HttpRequest, HttpResponse, MimeType, NetworkAccess, NetworkError, NetworkErrorKind,
    PrivateNetworkRule, ResourceBlocking, ResourcePolicy, SocketTransport, StreamingTransport,
    Transport, Url,
};
use bmux_web_fetch::switchy_socket;
use serde::{Deserialize, Serialize};
use switchy_async::socket::Keepalive;
use switchy_async::sync::mpsc::bounded;
use switchy_async::sync::oneshot;
use switchy_async::task::AbortHandle;
use switchy_http::native::{Client, Error, Response};
use switchy_http_cookie::{Context, Cookie, CookieJar};
use switchy_thread::sync::{Mutex, PoisonError};

use crate::assets::SubresourcePolicy;
use crate::fetch::{FetchLimits, file_url_to_path, read_bytes};

/// Network exchanges in flight at once per fetcher.
const MAX_CONCURRENT_EXCHANGES: usize = 16;

/// How many pieces of a streamed body wait for their reader. The network waits for the reader
/// after that.
const PIECES_AHEAD: usize = 2;

/// The largest piece of a streamed body.
const MAX_PIECE_BYTES: usize = 64 * 1024;

/// The network thread's runtime: tasks spawned on `handle` run until the
/// last transport clone drops `_stop`.
struct NetRuntime {
    handle: switchy_async::runtime::Handle,
    _stop: switchy_async::sync::oneshot::Sender<()>,
}

impl NetRuntime {
    fn start() -> Result<Self, String> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        switchy_thread::thread::Builder::new()
            .name("trowser-net".to_string())
            .spawn(move || {
                let runtime = match switchy_async::runtime::Builder::new().build() {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(format!("network runtime: {error}")));
                        return;
                    }
                };
                let (stop_tx, stop_rx) = switchy_async::sync::oneshot::channel::<()>();
                if ready_tx.send(Ok((runtime.handle(), stop_tx))).is_ok() {
                    // Drives every exchange until the transport is dropped.
                    let _ = runtime.block_on(stop_rx);
                }
            })
            .map_err(|error| format!("cannot start the network thread: {error}"))?;
        let (handle, stop) = ready_rx
            .recv()
            .map_err(|_| "the network thread exited".to_string())??;
        Ok(Self {
            handle,
            _stop: stop,
        })
    }
}

/// What a host does when something came for a page's scripts.
///
/// The next tick of the page is due then ([`crate::TabHost::next_wake`]). It is called on any
/// thread, also while pages work, so it must not call the backend.
///
/// Two of them are equal only when they are the same one.
#[derive(Clone)]
pub struct NetworkWake(Arc<dyn Fn() + Send + Sync>);

impl NetworkWake {
    /// Calls `wake` each time.
    #[must_use]
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(wake))
    }

    pub(crate) fn hook(&self) -> Arc<dyn Fn() + Send + Sync> {
        Arc::clone(&self.0)
    }
}

impl std::fmt::Debug for NetworkWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NetworkWake")
    }
}

impl PartialEq for NetworkWake {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for NetworkWake {}

struct TransportInner {
    client: Result<Client, String>,
    limits: FetchLimits,
    runtime: Mutex<Option<Arc<NetRuntime>>>,
    #[cfg(feature = "native-http3")]
    http3_servers: Option<Arc<crate::http3_servers::Http3Servers>>,
}

/// `switchy_http`'s native client as a fetch transport.
///
/// One exchange per call, no redirects or cookies (fetch does both), bounded
/// by trowser's [`FetchLimits`] (timeout and body size). Exchanges run on one network
/// thread, started on first use, so pooled connections stay on one runtime.
/// Cloning shares the client, its connections and the thread.
#[derive(Clone)]
pub struct HttpTransport {
    inner: Arc<TransportInner>,
}

impl std::fmt::Debug for HttpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpTransport")
            .field("limits", &self.inner.limits)
            .field("tls", &self.inner.client.is_ok())
            .finish_non_exhaustive()
    }
}

impl HttpTransport {
    /// A transport under `limits`. The HTTP client is created now; when the
    /// platform's TLS setup fails, every exchange reports that failure.
    #[must_use]
    pub fn new(limits: FetchLimits) -> Self {
        Self::with_http3_file(limits, None)
    }

    /// Like [`Self::new`], with the servers known to speak HTTP/3 in `file`, so that they are
    /// known at the next start (when built with `native-http3`). They tell what the user visited.
    #[must_use]
    pub fn with_http3_file(limits: FetchLimits, file: Option<PathBuf>) -> Self {
        let client = Client::builder()
            // Fetch follows redirects itself, checking every hop.
            .redirect_limit(0)
            .connect_timeout(limits.connect_timeout)
            // Finds servers that are gone without a word after about two minutes; responses
            // themselves may be silent for as long as they like.
            .tcp_keepalive(Keepalive {
                idle: Duration::from_secs(60),
                interval: Duration::from_secs(15),
                count: 4,
            })
            .http3(limits.http3)
            .user_agent(&limits.user_agent)
            .build()
            .map_err(|error| format!("TLS is unavailable on this platform: {error}"));
        #[cfg(feature = "native-http3")]
        let http3_servers = (client.as_ref().ok())
            .zip(file.filter(|_| limits.http3))
            .map(|(client, file)| crate::http3_servers::Http3Servers::open(client.clone(), file))
            .map(Arc::new);
        #[cfg(not(feature = "native-http3"))]
        drop(file);
        Self {
            inner: Arc::new(TransportInner {
                client,
                limits,
                runtime: Mutex::new(None),
                #[cfg(feature = "native-http3")]
                http3_servers,
            }),
        }
    }

    /// The limits this transport applies.
    #[must_use]
    pub fn limits(&self) -> &FetchLimits {
        &self.inner.limits
    }

    /// Runs futures on the network thread, for what a document loads beside its page. One that
    /// takes longer than the time limit of a whole exchange is dropped, which its document
    /// takes for a failed load. (The limits of the transport itself are for scripts, whose
    /// responses may last.)
    #[must_use]
    pub fn spawner(&self) -> Spawn {
        self.spawner_within(Some(self.inner.limits.timeout))
    }

    /// Runs futures on the network thread for as long as they take: scripts' requests, which
    /// the transport itself limits ([`FetchLimits::script_request_timeout`]).
    #[must_use]
    pub fn lasting_spawner(&self) -> Spawn {
        self.spawner_within(None)
    }

    fn spawner_within(&self, limit: Option<Duration>) -> Spawn {
        let transport = self.clone();
        Arc::new(move |task| {
            // (Without a network thread the task is dropped, and the load fails.)
            let Ok(runtime) = transport.runtime() else {
                return;
            };
            drop(match limit {
                Some(limit) => runtime.handle.spawn(async move {
                    let _ = switchy_async::time::timeout(limit, task).await;
                }),
                None => runtime.handle.spawn(task),
            });
        })
    }

    fn runtime(&self) -> Result<Arc<NetRuntime>, NetworkError> {
        let mut runtime = self
            .inner
            .runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(runtime) = runtime.as_ref() {
            return Ok(Arc::clone(runtime));
        }
        let started = Arc::new(NetRuntime::start().map_err(transport_error)?);
        *runtime = Some(Arc::clone(&started));
        drop(runtime);
        Ok(started)
    }

    /// The exchange for `request`, ready to run on the network thread.
    fn exchange(
        &self,
        request: HttpRequest,
    ) -> Result<
        impl Future<Output = Result<HttpResponse, NetworkError>> + Send + 'static,
        NetworkError,
    > {
        let client = self.inner.client.clone().map_err(transport_error)?;
        let timeout = at_most(self.inner.limits.timeout, &request);
        let max_bytes = self.inner.limits.max_bytes;
        let exchange = within(timeout, send(client, request, max_bytes));
        #[cfg(feature = "native-http3")]
        let exchange = noting(self.inner.http3_servers.clone(), exchange);
        Ok(exchange)
    }
}

/// Waits for `exchange`, and then keeps what the client learned from it in `servers`.
#[cfg(feature = "native-http3")]
async fn noting<T>(
    servers: Option<Arc<crate::http3_servers::Http3Servers>>,
    exchange: impl Future<Output = T>,
) -> T {
    let result = Box::pin(exchange).await;
    if let Some(servers) = servers {
        servers.note();
    }
    result
}

/// `limit`, or the time `request` has if that is shorter.
fn at_most(limit: Duration, request: &HttpRequest) -> Duration {
    request.timeout.map_or(limit, |timeout| timeout.min(limit))
}

fn transport_error(message: String) -> NetworkError {
    NetworkError::new(NetworkErrorKind::Transport, message)
}

fn http_error(error: &Error) -> NetworkError {
    let kind = match error {
        Error::Timeout => NetworkErrorKind::Timeout,
        Error::Address(address) => NetworkErrorKind::Address(AddressKind::of(*address)),
        _ => NetworkErrorKind::Transport,
    };
    NetworkError::new(kind, error.to_string())
}

/// What `work` gives, unless it takes longer than `timeout`.
async fn within<T>(
    timeout: Duration,
    work: impl Future<Output = Result<T, NetworkError>>,
) -> Result<T, NetworkError> {
    switchy_async::time::timeout(timeout, Box::pin(work))
        .await
        .map_err(|_| {
            NetworkError::new(
                NetworkErrorKind::Timeout,
                format!("timed out after {timeout:?}"),
            )
        })?
}

/// Sends `request` and waits for the head of its response.
async fn open(client: &Client, request: HttpRequest) -> Result<Response, NetworkError> {
    let mut builder = client.request(&request.method, request.url.as_str());
    let nearest = request.nearest;
    if nearest > AddressKind::Loopback {
        builder = builder.connect_to(move |address| AddressKind::of(address) >= nearest);
    }
    for (name, value) in request.headers.iter() {
        builder = builder.header(name, &String::from_utf8_lossy(value));
    }
    if let Some(body) = request.body {
        builder = builder.body(body);
    }
    builder.send().await.map_err(|error| http_error(&error))
}

/// `response` as fetch gets it, with `body`.
fn with_body(response: &Response, body: Body) -> HttpResponse {
    HttpResponse {
        status: response.status(),
        status_message: Vec::new(),
        headers: HeaderList::from_wire(response.headers()),
        body,
        address: response
            .remote_addr()
            .map(|address| AddressKind::of(address.ip())),
    }
}

/// One HTTP exchange; the whole body is read (within `max_bytes`) so the
/// response no longer needs the network thread.
async fn send(
    client: Client,
    request: HttpRequest,
    max_bytes: u64,
) -> Result<HttpResponse, NetworkError> {
    let is_head = request.method == "HEAD";
    let response = open(&client, request).await?;
    let mut answer = with_body(&response, Body::Bytes(Vec::new()));
    if !is_head {
        let body = response.bytes_limited(max_bytes).await;
        answer.body = Body::Bytes(body.map_err(|error| http_error(&error))?);
    }
    Ok(answer)
}

/// A piece of a streamed body, `None` for its end.
type Piece = Result<Option<Vec<u8>>, NetworkError>;

/// One HTTP exchange whose body goes to `pieces` as it comes, once `head` has its head. Only
/// the head has to come within `timeout`: a body may last.
async fn stream(
    client: Client,
    request: HttpRequest,
    timeout: Duration,
    head: oneshot::Sender<Result<HttpResponse, NetworkError>>,
    pieces: bounded::Sender<Piece>,
) {
    let is_head = request.method == "HEAD";
    let response = match within(timeout, open(&client, request)).await {
        Ok(response) => response,
        Err(error) => {
            let _ = head.send(Err(error));
            return;
        }
    };
    let answer = with_body(&response, Body::Bytes(Vec::new()));
    // (Whoever no longer listens has aborted this task, or does so soon.)
    if head.send(Ok(answer)).is_err() {
        return;
    }
    let end = if is_head {
        Ok(None)
    } else {
        pass_on(response, &pieces).await
    };
    let _ = pieces.send(end).await;
}

/// Sends the body of `response` to `pieces` while somebody listens, and gives its end.
async fn pass_on(mut response: Response, pieces: &bounded::Sender<Piece>) -> Piece {
    while let Some(chunk) = response.chunk().await.map_err(|error| http_error(&error))? {
        for piece in chunk.chunks(MAX_PIECE_BYTES) {
            if pieces.send(Ok(Some(piece.to_vec()))).await.is_err() {
                return Ok(None);
            }
        }
    }
    Ok(None)
}

/// The body of a streamed exchange, which ends with it.
struct Pieces {
    pieces: bounded::Receiver<Piece>,
    _exchange: Exchange,
}

impl BodyStream for Pieces {
    fn next_chunk(&mut self) -> BoxFuture<'_, Piece> {
        Box::pin(async move {
            self.pieces
                .recv()
                .await
                .unwrap_or_else(|| Err(transport_error("the network thread stopped".to_string())))
        })
    }
}

/// A task on the network thread that stops when this is dropped, and closes its connection.
struct Exchange(AbortHandle);

impl Drop for Exchange {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl StreamingTransport for HttpTransport {
    fn open(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpResponse, NetworkError>> {
        let opened = self.runtime().and_then(|runtime| {
            let client = self.inner.client.clone().map_err(transport_error)?;
            let timeout = at_most(self.inner.limits.script_request_timeout, &request);
            let (head_tx, head) = oneshot::channel();
            let (pieces_tx, pieces) = bounded::channel(PIECES_AHEAD);
            let exchange = stream(client, request, timeout, head_tx, pieces_tx);
            #[cfg(feature = "native-http3")]
            let exchange = noting(self.inner.http3_servers.clone(), exchange);
            let task = (runtime.handle).spawn(exchange);
            Ok((head, pieces, Exchange(task.abort_handle())))
        });
        Box::pin(async move {
            let (head, pieces, exchange) = opened?;
            let mut response = head
                .await
                .map_err(|_| transport_error("the network thread stopped".to_string()))??;
            response.body = Body::Stream(Box::new(Pieces {
                pieces,
                _exchange: exchange,
            }));
            Ok(response)
        })
    }

    fn preconnect(&self, url: &Url) {
        let (Ok(runtime), Ok(client)) = (self.runtime(), self.inner.client.clone()) else {
            return;
        };
        let url = url.as_str().to_owned();
        let limit = self.inner.limits.timeout;
        // (A request that comes later tells what is wrong with the server.)
        drop(runtime.handle.spawn(async move {
            let _ = switchy_async::time::timeout(limit, client.preconnect(&url, |_| true)).await;
        }));
    }
}

/// A task on the network thread that opens a socket, and stops when this is dropped before that.
struct Opening(Option<AbortHandle>);

impl Drop for Opening {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

impl SocketTransport for HttpTransport {
    fn connect(
        &self,
        mut request: SocketRequest,
    ) -> BoxFuture<'static, Result<SocketAnswer, NetworkError>> {
        let started = self.runtime().and_then(|runtime| {
            let client = self.inner.client.clone().map_err(transport_error)?;
            let limit = self.inner.limits.script_request_timeout;
            request.request.timeout = Some(at_most(limit, &request.request));
            let (sender, answer) = oneshot::channel();
            let task = runtime.handle.spawn(async move {
                let answer = |answer| sender.send(answer).is_ok();
                switchy_socket::serve(&client, request, answer, switchy_async::time::sleep).await;
            });
            Ok((answer, Opening(Some(task.abort_handle()))))
        });
        Box::pin(async move {
            let (answer, mut opening) = started?;
            let answer = answer
                .await
                .map_err(|_| transport_error("the network thread stopped".to_string()))?;
            // (An open socket ends with the page's end of it, after a goodbye.)
            opening.0 = None;
            answer
        })
    }
}

impl Transport for HttpTransport {
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl Future<Output = Result<HttpResponse, NetworkError>> + Send {
        let job = self.runtime().and_then(|runtime| {
            let exchange = self.exchange(request)?;
            Ok(runtime.handle.spawn(exchange))
        });
        async move {
            job?.await
                .map_err(|error| transport_error(format!("the network task failed: {error}")))?
        }
    }
}

impl BlockingTransport for HttpTransport {
    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, NetworkError> {
        let runtime = self.runtime()?;
        let exchange = self.exchange(request)?;
        let (tx, rx) = std::sync::mpsc::channel();
        runtime.handle.spawn(async move {
            let _ = tx.send(exchange.await);
        });
        rx.recv()
            .map_err(|_| transport_error("the network thread stopped".to_string()))?
    }
}

/// The embedder side of fetch for native documents: the system clock,
/// `file:` URLs (read only when the local-file policy allows them, within
/// the size limit) and a `blob:` URL store shared by every document.
#[derive(Debug)]
pub struct NativeFetchHost {
    local: bool,
    max_bytes: u64,
    blobs: Mutex<BTreeMap<String, BlobEntry>>,
}

impl NativeFetchHost {
    /// A host reading `file:` URLs when `local` is set, refusing files larger
    /// than `max_bytes`.
    #[must_use]
    pub const fn new(local: bool, max_bytes: u64) -> Self {
        Self {
            local,
            max_bytes,
            blobs: Mutex::new(BTreeMap::new()),
        }
    }

    /// Make `url` (a `blob:` URL) answer with `bytes` of `content_type`.
    pub fn register_blob(&self, url: &str, bytes: Vec<u8>, content_type: &str) {
        self.blobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                blob_key(url).to_string(),
                BlobEntry {
                    bytes,
                    content_type: content_type.to_string(),
                },
            );
    }

    /// Forget `url`. Returns whether it was registered.
    pub fn revoke_blob(&self, url: &str) -> bool {
        self.blobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(blob_key(url))
            .is_some()
    }
}

/// A blob URL without its fragment (the store's key).
fn blob_key(url: &str) -> &str {
    url.split_once('#').map_or(url, |(key, _)| key)
}

impl FetchHost for NativeFetchHost {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    fn blob(&self, url: &Url) -> Option<BlobEntry> {
        self.blobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(blob_key(url.as_str()))
            .cloned()
    }

    fn read_file(&self, url: &Url) -> Result<FileData, String> {
        if !self.local {
            return Err(format!("{url}: local files are not permitted"));
        }
        let path = file_url_to_path(url.as_str()).ok_or_else(|| format!("{url}: not a path"))?;
        let bytes = read_bytes(&path, self.max_bytes).map_err(|error| error.to_string())?;
        Ok(FileData {
            bytes,
            mime_type: extension_type(&path).and_then(MimeType::parse),
        })
    }
}

/// The MIME type of a local file from its extension, as browsers serve
/// `file:` URLs.
fn extension_type(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_string_lossy().to_ascii_lowercase();
    Some(match extension.as_str() {
        "html" | "htm" => "text/html",
        "xhtml" => "application/xhtml+xml",
        "css" => "text/css",
        "js" | "mjs" | "cjs" => "text/javascript",
        "json" | "map" => "application/json",
        "txt" => "text/plain",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        _ => return None,
    })
}

/// The cookie file of a profile: its persistent cookies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct CookieFile {
    /// The format version.
    version: u32,
    /// Persistent, unexpired cookies.
    cookies: Vec<Cookie>,
}

impl Default for CookieFile {
    fn default() -> Self {
        Self {
            version: 1,
            cookies: Vec::new(),
        }
    }
}

/// One browser profile's cookie jar (RFC 6265bis, `switchy_http_cookie`).
///
/// The daemon owns it and hands it to the native backend, which shares it
/// between top-level navigations (and form submissions) and every
/// document's subresource and script fetches. With a file, persistent
/// cookies are loaded from it and written back whenever a response stores
/// cookies; session cookies live only as long as the jar. The file is a
/// hint: an unreadable or malformed file starts an empty jar.
///
/// Two jars compare equal only when they are the same jar.
#[derive(Debug, Default)]
pub struct ProfileCookies {
    jar: Mutex<CookieJar>,
    file: Option<PathBuf>,
    /// Serializes writes so an older snapshot never overwrites a newer one.
    saving: Mutex<()>,
}

impl PartialEq for ProfileCookies {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for ProfileCookies {}

impl ProfileCookies {
    /// A jar kept only in memory (temporary and private profiles).
    #[must_use]
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// A jar persisted at `file`, loaded from it now when it exists.
    #[must_use]
    pub fn open(file: PathBuf) -> Self {
        let mut jar = CookieJar::new();
        if let Some(saved) = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<CookieFile>(&bytes).ok())
        {
            jar.load(saved.cookies, SystemTime::now());
        }
        Self {
            jar: Mutex::new(jar),
            file: Some(file),
            saving: Mutex::new(()),
        }
    }

    /// Where the jar is persisted, if anywhere.
    #[must_use]
    pub fn file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    /// Cookies in the jar (session and persistent).
    #[must_use]
    pub fn len(&self) -> usize {
        self.jar
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Whether the jar holds no cookies.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The `name=value` pairs of every cookie in the jar, for diagnostics.
    #[must_use]
    pub fn pairs(&self) -> Vec<(String, String)> {
        self.jar
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|cookie| (cookie.name.clone(), cookie.value.clone()))
            .collect()
    }

    /// Write the persistent cookies to the jar's file (nothing for an
    /// in-memory jar).
    ///
    /// # Errors
    ///
    /// * The file or its directory cannot be written.
    pub fn save(&self) -> std::io::Result<()> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        let saving = self.saving.lock().unwrap_or_else(PoisonError::into_inner);
        let cookies = self
            .jar
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .persistent(SystemTime::now());
        let json = serde_json::to_vec_pretty(&CookieFile {
            cookies,
            ..CookieFile::default()
        })
        .map_err(std::io::Error::other)?;
        trowser_private_files::write(file, &json)?;
        drop(saving);
        Ok(())
    }
}

impl CookieStore for ProfileCookies {
    fn cookie_header(&self, url: &Url, context: Context, now: SystemTime) -> Option<String> {
        self.jar
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .header(url, context, now)
    }

    fn store(&self, url: &Url, set_cookie: &[String], context: Context, now: SystemTime) {
        if set_cookie.is_empty() {
            return;
        }
        self.jar
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_all(url, set_cookie.iter().map(String::as_str), context, now);
        // The file is a hint; a failed write leaves the cookies in memory.
        let _ = self.save();
    }
}

fn fetch_limits(limits: &FetchLimits) -> bmux_html::fetch::FetchLimits {
    bmux_html::fetch::FetchLimits {
        max_body_bytes: Some(limits.max_bytes),
        // (The transport knows which of the two is for a request.)
        timeout: Some(limits.timeout.max(limits.script_request_timeout)),
        max_concurrent: MAX_CONCURRENT_EXCHANGES,
        max_redirects: u32::try_from(limits.max_redirects).unwrap_or(u32::MAX),
    }
}

/// The fetch configuration for top-level navigations and form submissions:
/// any host, nothing blocked, trowser's limits and `User-Agent`, and the
/// profile's cookies.
#[must_use]
pub fn document_fetch_config(limits: &FetchLimits, cookies: &Arc<ProfileCookies>) -> FetchConfig {
    FetchConfig {
        policy: ResourcePolicy {
            network: NetworkAccess::Any,
            allow_file: false,
            limits: fetch_limits(limits),
            ..ResourcePolicy::default()
        },
        user_agent: Some(limits.user_agent.clone()),
        cookies: Some(Arc::clone(cookies) as Arc<dyn CookieStore>),
        ..FetchConfig::default()
    }
}

/// The fetch configuration for a document's subresources and script
/// fetches.
///
/// `policy` is mapped onto fetch's resource policy (network access,
/// `file:` access, blocked images and fonts), trowser's limits and
/// `User-Agent`, and the profile's cookies. Scripts are kept from nearer addresses by
/// `private_networks`. The engine replaces the network
/// rule, `file:` access and body limit with the page policy's, which the
/// backend derives from the same [`SubresourcePolicy`].
#[must_use]
pub fn subresource_fetch_config(
    policy: SubresourcePolicy,
    private_networks: Option<Arc<PrivateNetworkRule>>,
    limits: &FetchLimits,
    cookies: &Arc<ProfileCookies>,
) -> FetchConfig {
    FetchConfig {
        policy: ResourcePolicy {
            private_networks,
            ..subresource_policy(policy, limits)
        },
        user_agent: Some(limits.user_agent.clone()),
        cookies: Some(Arc::clone(cookies) as Arc<dyn CookieStore>),
        ..FetchConfig::default()
    }
}

/// `policy` as fetch's [`ResourcePolicy`].
#[must_use]
pub fn subresource_policy(policy: SubresourcePolicy, limits: &FetchLimits) -> ResourcePolicy {
    ResourcePolicy {
        network: if policy.network {
            NetworkAccess::Any
        } else {
            NetworkAccess::Deny
        },
        blocking: ResourceBlocking {
            images: policy.block_images,
            fonts: policy.block_fonts,
            ..ResourceBlocking::default()
        },
        allow_file: policy.local,
        limits: fetch_limits(limits),
        filter: None,
        private_networks: None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use bmux_html::fetch::cookies::CookieStore as _;
    use bmux_html::fetch::policy::PolicyDecision;
    use bmux_html::fetch::{Destination, FetchClient, FetchHost as _, Request, Url};
    use switchy_http_cookie::{Api, Context};

    use super::{NativeFetchHost, ProfileCookies, subresource_policy};
    use crate::assets::SubresourcePolicy;
    use crate::fetch::{FetchLimits, path_to_file_url};

    fn context() -> Context {
        Context {
            api: Api::Http,
            same_site: true,
            top_level_navigation: true,
            safe_method: true,
        }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("trowser-native-net-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn persistent_cookies_survive_reopening_the_profile() {
        let dir = temp_dir("cookies");
        let file = dir.join("profile").join("cookies.json");
        let url = Url::parse("https://site.test/").unwrap();
        let now = SystemTime::now();
        let jar = ProfileCookies::open(file.clone());
        jar.store(
            &url,
            &["kept=1; Max-Age=3600".to_string(), "session=2".to_string()],
            context(),
            now,
        );
        assert_eq!(jar.len(), 2);
        assert!(file.exists());

        let reopened = ProfileCookies::open(file);
        assert_eq!(reopened.pairs(), [("kept".to_string(), "1".to_string())]);
        assert_eq!(
            reopened.cookie_header(&url, context(), now + Duration::from_secs(1)),
            Some("kept=1".to_string())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn malformed_cookie_files_start_an_empty_jar() {
        let dir = temp_dir("malformed");
        let file = dir.join("cookies.json");
        std::fs::write(&file, "not json").unwrap();
        assert!(ProfileCookies::open(file).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn jars_are_equal_only_to_themselves() {
        let a = Arc::new(ProfileCookies::in_memory());
        let b = Arc::new(ProfileCookies::in_memory());
        assert_eq!(a, Arc::clone(&a));
        assert_ne!(a, b);
    }

    #[test]
    fn the_subresource_policy_maps_onto_fetch() {
        let policy = subresource_policy(
            SubresourcePolicy {
                local: false,
                network: true,
                block_images: true,
                block_fonts: false,
            },
            &FetchLimits::default(),
        );
        assert!(!policy.allow_file);
        let client = FetchClient::new(Url::parse("https://site.test/").unwrap());
        let request = |path: &str, destination| {
            Request::new(Url::parse(&format!("https://site.test/{path}")).unwrap())
                .with_destination(destination)
                .with_client(client.clone())
        };
        assert!(matches!(
            policy.decide(&request("a.png", Destination::Image)),
            PolicyDecision::Block(_)
        ));
        assert_eq!(
            policy.decide(&request("a.woff2", Destination::Font)),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn the_host_reads_files_only_under_the_local_policy_and_stores_blobs() {
        let dir = temp_dir("host");
        let file = dir.join("data.json");
        std::fs::write(&file, "{}").unwrap();
        let url = Url::parse(&path_to_file_url(&file)).unwrap();
        let host = NativeFetchHost::new(true, 1024);
        let data = host.read_file(&url).unwrap();
        assert_eq!(data.bytes, b"{}");
        assert_eq!(
            data.mime_type.map(|mime| mime.essence()),
            Some("application/json".to_string())
        );
        assert!(NativeFetchHost::new(false, 1024).read_file(&url).is_err());
        assert!(NativeFetchHost::new(true, 1).read_file(&url).is_err());

        host.register_blob("blob:https://site.test/1", b"hi".to_vec(), "text/plain");
        let blob = Url::parse("blob:https://site.test/1#frag").unwrap();
        assert_eq!(
            host.blob(&blob).map(|entry| entry.bytes),
            Some(b"hi".to_vec())
        );
        assert!(host.revoke_blob("blob:https://site.test/1"));
        assert_eq!(host.blob(&blob), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
