#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Client API for talking to the trowser daemon.

use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use trowser_config::ConfigPaths;
use trowser_ipc::{ConsoleCursor, ConsolePart, Request, Response, SettleState};
use trowser_session_models::TabId;

/// Client-side errors.
#[derive(Debug, Error)]
pub enum ClientError {
    /// The daemon transport is not implemented on this platform.
    #[error("daemon transport is not implemented yet for endpoint {endpoint}")]
    TransportUnavailable {
        /// Endpoint that would have been used.
        endpoint: String,
    },
    /// Local daemon connection failed.
    #[error("failed to connect to trowser daemon at {endpoint}: {source}")]
    Connect {
        /// Endpoint that failed.
        endpoint: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Local daemon I/O failed.
    #[error("daemon I/O failed: {0}")]
    Io(#[from] std::io::Error),
    /// A daemon request exceeded its deadline.
    #[error("timed out waiting for trowser daemon response after {0:?}")]
    Timeout(std::time::Duration),
    /// Request encoding failed.
    #[error("failed to encode daemon request: {0}")]
    Encode(#[from] bmux_codec::Error),
    /// Server returned an error response.
    #[error("daemon returned an error: {0}")]
    Server(String),
}

/// Result alias for client operations.
pub type ClientResult<T> = Result<T, ClientError>;

/// The process that listens at the daemon's socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listener {
    /// Its process id, where the system tells it.
    pub pid: Option<u32>,
    /// The user it runs as.
    pub user: u32,
}

/// Client handle configured for a local trowser daemon.
#[derive(Debug, Clone)]
pub struct TrowserClient {
    paths: ConfigPaths,
}

/// How often to ask again who listens at the daemon's socket.
#[cfg(unix)]
const MAX_ASKED: u32 = 20;

impl TrowserClient {
    /// Creates a client handle using resolved config paths.
    #[must_use]
    pub const fn new(paths: ConfigPaths) -> Self {
        Self { paths }
    }

    /// Returns the resolved config paths used by this client.
    #[must_use]
    pub const fn paths(&self) -> &ConfigPaths {
        &self.paths
    }

    /// Connects to the daemon's socket, however long its path is: the system takes about a
    /// hundred bytes, and a runtime directory can be longer.
    #[cfg(unix)]
    async fn connect(&self) -> std::io::Result<tokio::net::UnixStream> {
        let address = bmux_socket_path::address(&self.paths.server_socket_path())?;
        tokio::net::UnixStream::connect(address).await
    }

    /// [`Self::connect`] to ask who is there. macOS no longer tells once the other side
    /// closed the connection, which a daemon in a bad way may do at once, so nothing is
    /// waited for there: connecting to a local socket is done, or refused, at once.
    #[cfg(target_os = "macos")]
    fn connect_at_once(&self) -> std::future::Ready<std::io::Result<tokio::net::UnixStream>> {
        let connected = bmux_socket_path::address(&self.paths.server_socket_path())
            .and_then(std::os::unix::net::UnixStream::connect)
            .and_then(|stream| {
                stream.set_nonblocking(true)?;
                tokio::net::UnixStream::from_std(stream)
            });
        std::future::ready(connected)
    }

    /// [`Self::connect`] to ask who is there.
    #[cfg(all(unix, not(target_os = "macos")))]
    async fn connect_at_once(&self) -> std::io::Result<tokio::net::UnixStream> {
        self.connect().await
    }

    /// Who listens at the daemon's socket, answering or not; `None` when nobody does.
    pub async fn listener(&self) -> Option<Listener> {
        #[cfg(unix)]
        {
            let mut asked = 0;
            let peer = loop {
                match self.connect_at_once().await.ok()?.peer_cred() {
                    Ok(peer) => break peer,
                    Err(_) if asked < MAX_ASKED => asked += 1,
                    Err(_) => return None,
                }
            };
            Some(Listener {
                pid: peer
                    .pid()
                    .and_then(|pid| u32::try_from(pid).ok())
                    .filter(|pid| *pid > 0),
                user: peer.uid(),
            })
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Sends a request to the daemon.
    ///
    /// # Errors
    ///
    /// Returns an error when connecting, encoding, writing, reading, or decoding fails.
    pub async fn send(&self, request: &Request) -> ClientResult<Response> {
        let limit = request.answer_timeout();
        tokio::time::timeout(limit, self.send_inner(request))
            .await
            .map_err(|_| ClientError::Timeout(limit))?
    }

    /// Lets a tab (the active one without `tab_id`) settle for about `max_wait_ms` at most
    /// ([`Request::Settle`]). `None`: the daemon dropped the connection without a word of an
    /// answer, as one older than the request does; the page can be read as it is.
    ///
    /// # Errors
    ///
    /// Returns an error when connecting, encoding, writing, reading, or decoding fails.
    pub async fn settle(
        &self,
        tab_id: Option<TabId>,
        max_wait_ms: u32,
    ) -> ClientResult<Option<SettleState>> {
        let request = Request::Settle {
            tab_id,
            max_wait_ms,
        };
        let limit = request.answer_timeout();
        let answer = tokio::time::timeout(limit, self.exchange(&request))
            .await
            .map_err(|_| ClientError::Timeout(limit))??;
        match answer {
            None => Ok(None),
            Some(Response::Settled { state, .. }) => Ok(Some(state)),
            Some(Response::Error { message }) => Err(ClientError::Server(message)),
            Some(unexpected) => Err(ClientError::Server(format!(
                "unexpected settle response: {unexpected:?}"
            ))),
        }
    }

    /// Waits until the client that shows `frame` of `tab_id` should ask for the next one, about
    /// `max_wait_ms` at most ([`Request::VisualWait`]). `false`: the daemon dropped the
    /// connection without a word of an answer, as one older than the request does.
    ///
    /// # Errors
    ///
    /// Returns an error when connecting, encoding, writing, reading, or decoding fails.
    pub async fn visual_wait(
        &self,
        tab_id: TabId,
        frame: u64,
        max_wait_ms: u32,
    ) -> ClientResult<bool> {
        let request = Request::VisualWait {
            tab_id,
            frame,
            max_wait_ms,
        };
        let limit = request.answer_timeout();
        let answer = tokio::time::timeout(limit, self.exchange(&request))
            .await
            .map_err(|_| ClientError::Timeout(limit))??;
        match answer {
            None => Ok(false),
            Some(Response::Ok) => Ok(true),
            Some(Response::Error { message }) => Err(ClientError::Server(message)),
            Some(unexpected) => Err(ClientError::Server(format!(
                "unexpected answer to a wait: {unexpected:?}"
            ))),
        }
    }

    /// Reads what the pages of a tab (the active one without `tab_id`) logged after `after`, or
    /// the newest entries without it ([`Request::Console`]). `None`: the daemon dropped the
    /// connection without a word of an answer, as one older than the request does.
    ///
    /// # Errors
    ///
    /// Returns an error when connecting, encoding, writing, reading, or decoding fails.
    pub async fn console(
        &self,
        tab_id: Option<TabId>,
        after: Option<ConsoleCursor>,
        limit: u32,
    ) -> ClientResult<Option<(TabId, ConsolePart)>> {
        let request = Request::Console {
            tab_id,
            after,
            limit,
        };
        let limit = request.answer_timeout();
        let answer = tokio::time::timeout(limit, self.exchange(&request))
            .await
            .map_err(|_| ClientError::Timeout(limit))??;
        match answer {
            None => Ok(None),
            Some(Response::Console { tab_id, part }) => Ok(Some((tab_id, part))),
            Some(Response::Error { message }) => Err(ClientError::Server(message)),
            Some(unexpected) => Err(ClientError::Server(format!(
                "unexpected answer for a console: {unexpected:?}"
            ))),
        }
    }

    /// Forgets what the pages of a tab (the active one without `tab_id`) logged
    /// ([`Request::ClearConsole`]). `false`: the daemon is older than the request, as with
    /// [`Self::console`].
    ///
    /// # Errors
    ///
    /// Returns an error when connecting, encoding, writing, reading, or decoding fails.
    pub async fn clear_console(&self, tab_id: Option<TabId>) -> ClientResult<bool> {
        let request = Request::ClearConsole { tab_id };
        let limit = request.answer_timeout();
        let answer = tokio::time::timeout(limit, self.exchange(&request))
            .await
            .map_err(|_| ClientError::Timeout(limit))??;
        match answer {
            None => Ok(false),
            Some(Response::Ok) => Ok(true),
            Some(Response::Error { message }) => Err(ClientError::Server(message)),
            Some(unexpected) => Err(ClientError::Server(format!(
                "unexpected answer for a console: {unexpected:?}"
            ))),
        }
    }

    async fn send_inner(&self, request: &Request) -> ClientResult<Response> {
        match self.exchange(request).await? {
            Some(Response::Error { message }) => Err(ClientError::Server(message)),
            Some(response) => Ok(response),
            None => Err(ClientError::Io(std::io::ErrorKind::UnexpectedEof.into())),
        }
    }

    /// Sends `request` and returns the answer; `None` when the daemon closed the connection
    /// before the first byte of one.
    async fn exchange(&self, request: &Request) -> ClientResult<Option<Response>> {
        let endpoint = self
            .paths
            .server_socket_path()
            .to_string_lossy()
            .into_owned();
        #[cfg(unix)]
        {
            let mut stream = self
                .connect()
                .await
                .map_err(|source| ClientError::Connect {
                    endpoint: endpoint.clone(),
                    source,
                })?;
            write_message(&mut stream, request).await?;
            read_message(&mut stream).await
        }
        #[cfg(not(unix))]
        {
            let _ = request;
            Err(ClientError::TransportUnavailable { endpoint })
        }
    }
}

#[cfg(unix)]
async fn write_message<T>(stream: &mut tokio::net::UnixStream, value: &T) -> ClientResult<()>
where
    T: serde::Serialize + Sync,
{
    let bytes = bmux_codec::to_vec(value)?;
    let len = u32::try_from(bytes.len()).map_err(|_| {
        ClientError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "message too large",
        ))
    })?;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    Ok(())
}

/// Reads a message; `None` when the stream ends before its first byte.
#[cfg(unix)]
async fn read_message<T>(stream: &mut tokio::net::UnixStream) -> ClientResult<Option<T>>
where
    T: serde::de::DeserializeOwned,
{
    let mut len = [0_u8; 4];
    let read = stream.read(&mut len).await?;
    if read == 0 {
        return Ok(None);
    }
    stream.read_exact(&mut len[read..]).await?;
    let len = u32::from_be_bytes(len) as usize;
    let mut bytes = vec![0_u8; len];
    stream.read_exact(&mut bytes).await?;
    bmux_codec::from_bytes(&bytes)
        .map(Some)
        .map_err(ClientError::from)
}

#[cfg(all(test, unix))]
mod tests {
    use super::{TabId, TrowserClient};
    use trowser_config::ConfigPaths;

    /// A daemon from before a request drops the connection that brings it.
    #[tokio::test]
    async fn older_daemons_cannot_wait() {
        let root = std::env::temp_dir().join(format!("trowser-old-{}", std::process::id()));
        let paths = ConfigPaths::rooted(&root);
        let socket = paths.server_socket_path();
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let client = TrowserClient::new(paths);
        let (answer, ()) =
            tokio::join!(client.visual_wait(TabId::new("tab-0"), 1, 20_000), async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let length = tokio::io::AsyncReadExt::read_u32(&mut stream)
                    .await
                    .unwrap();
                let mut request = vec![0; length as usize];
                tokio::io::AsyncReadExt::read_exact(&mut stream, &mut request)
                    .await
                    .unwrap();
            });
        assert!(!answer.unwrap());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
