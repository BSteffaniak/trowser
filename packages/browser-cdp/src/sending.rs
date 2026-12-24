//! Whether a Chromium sends requests at all.
//!
//! Chromium encrypts its cookies with a key from the desktop's keyring, and holds every
//! http(s) request back until it has that key. With a locked keyring it waits for ever, and a
//! page looks like one of a very slow site.
//!
//! The first navigation tells the two apart by asking for the cookies of a host that does not
//! exist, along with the navigation: a Chromium that has its key answers at once (measured:
//! 20 ms, 230 ms right after its start), one that waits for it never does. The network events
//! cannot tell: `requestWillBeSent` comes for a request that is held back too, and
//! `requestWillBeSentExtraInfo` only once a connection stands, so not for a site that is slow
//! to connect either.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;

use super::{CDP_CALL_TIMEOUT, CdpConnection, CdpError, CdpResult};

/// How long a Chromium that needs the keyring may take to say that it has its cookies. (One that
/// has just started on a busy machine can take more than 3 s.)
const LOCKED_AFTER: Duration = Duration::from_secs(6);

/// What is known about a browser's requests, shared by its pages.
#[derive(Debug, Clone)]
pub struct Sending {
    state: Arc<Mutex<State>>,
    uses_keyring: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum State {
    #[default]
    Unknown,
    /// It has its cookies: whatever a page waits for is on the network.
    Sends,
    /// It held back the last request.
    Stuck,
}

/// What helps a browser that sends no requests.
pub const fn keyring_advice(uses_keyring: bool) -> &'static str {
    if uses_keyring {
        "; the desktop's keyring may be locked. Unlock it, or use a new or a temporary profile \
         (`profile` under `[browser]`)"
    } else {
        ""
    }
}

impl Sending {
    /// Of a browser just started; `uses_keyring`: its profile needs the desktop's keyring.
    pub fn new(uses_keyring: bool) -> Self {
        Self {
            state: Arc::default(),
            uses_keyring,
        }
    }

    pub const fn error(&self) -> CdpError {
        CdpError::NotSending {
            uses_keyring: self.uses_keyring,
        }
    }

    fn get(&self) -> State {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, state: State) {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = state;
    }

    /// How long the browser may take to say that it has its cookies. Without the keyring there is
    /// nothing it is known to wait for: it gets as long as for anything else.
    const fn stuck_after(&self) -> Duration {
        if self.uses_keyring {
            LOCKED_AFTER
        } else {
            CDP_CALL_TIMEOUT
        }
    }

    pub fn is_stuck(&self) -> bool {
        self.get() == State::Stuck
    }
}

/// Whether loading `url` takes a request that can be held back.
fn needs_a_request(url: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| {
        url.trim_start()
            .get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    })
}

impl CdpConnection {
    /// Navigates to `url`; returns once the page's response is there.
    ///
    /// # Errors
    ///
    /// * [`CdpError::NotSending`]: the browser holds its requests back.
    /// * The navigation failed or took too long.
    pub async fn navigate(&mut self, url: &str, sending: &Sending) -> CdpResult<()> {
        let params = json!({ "url": url });
        if sending.get() == State::Sends || !needs_a_request(url) {
            return self.call("Page.navigate", params).await.map(drop);
        }
        let started = Instant::now();
        let asked = json!({ "urls": ["http://trowser.invalid/"] });
        let cookies = self.send("Network.getCookies", asked).await?;
        let navigation = self.send("Page.navigate", params).await?;
        let mut sends = false;
        loop {
            let limit = if sends {
                CDP_CALL_TIMEOUT
            } else {
                sending.stuck_after()
            };
            let message = match tokio::time::timeout_at(started + limit, self.receive()).await {
                Ok(message) => message?,
                Err(_) if !sends => {
                    sending.set(State::Stuck);
                    return Err(sending.error());
                }
                Err(_) => return Err(CdpError::OperationTimeout("Page.navigate".to_string())),
            };
            if message.id == Some(cookies) {
                // (An error is an answer as well.)
                sending.set(State::Sends);
                sends = true;
            } else if message.id == Some(navigation) {
                // (From the cache, perhaps: that says nothing about requests.)
                return message.into_result("Page.navigate").map(|_: Value| ());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use futures_util::{SinkExt as _, StreamExt as _};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    use super::super::{CDP_CALL_TIMEOUT, CdpConnection, CdpError};
    use super::{LOCKED_AFTER, Sending, needs_a_request};

    /// How a stand-in for Chromium answers, in milliseconds after the question (`None`: never).
    #[derive(Clone, Copy)]
    struct Browser {
        cookies: Option<u64>,
        navigation: Option<u64>,
    }

    async fn connect(browser: Browser) -> CdpConnection {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let (mut answers, mut questions) = socket.split();
            let (sender, mut due) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                while let Some(answer) = due.recv().await {
                    let answer: Value = answer;
                    if answers
                        .send(Message::Text(answer.to_string().into()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
            while let Some(Ok(Message::Text(question))) = questions.next().await {
                let question: Value = serde_json::from_str(&question).unwrap();
                // As Chromium does for a request that it holds back, too.
                let _ = sender.send(json!({ "method": "Network.requestWillBeSent" }));
                let after = match question["method"].as_str() {
                    Some("Network.getCookies") => browser.cookies,
                    _ => browser.navigation,
                };
                if let Some(after) = after {
                    let sender = sender.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(after)).await;
                        let _ = sender.send(json!({ "id": question["id"], "result": {} }));
                    });
                }
            }
        });
        CdpConnection::connect(&url).await.unwrap()
    }

    #[tokio::test]
    async fn a_browser_that_holds_requests_back_is_told_from_a_slow_site() {
        let sending = Sending::new(true);
        let started = Instant::now();
        let mut stuck = connect(Browser {
            cookies: None,
            navigation: None,
        })
        .await;
        let error = stuck.navigate("http://a.test/", &sending).await;
        assert!(
            matches!(error, Err(CdpError::NotSending { .. })),
            "{error:?}"
        );
        assert!(sending.is_stuck());
        let took = started.elapsed();
        assert!(took >= LOCKED_AFTER && took < CDP_CALL_TIMEOUT, "{took:?}");

        // Slower than the bound, but the browser says that it is not to blame. That it was
        // stuck before does not matter.
        let mut slow = connect(Browser {
            cookies: Some(10),
            navigation: Some(7000),
        })
        .await;
        slow.navigate("https://slow.test/", &sending).await.unwrap();
        assert!(!sending.is_stuck());

        // Known to send: nothing more is asked.
        let mut silent = connect(Browser {
            cookies: None,
            navigation: Some(4000),
        })
        .await;
        silent.navigate("http://a.test/", &sending).await.unwrap();
        assert!(!sending.is_stuck());
    }

    #[tokio::test]
    async fn a_busy_browser_is_not_taken_for_stuck() {
        // (Longer than one that needs the keyring may take.)
        let sending = Sending::new(false);
        let mut busy = connect(Browser {
            cookies: Some(7000),
            navigation: Some(7100),
        })
        .await;
        busy.navigate("http://a.test/", &sending).await.unwrap();
        assert!(!sending.is_stuck());
    }

    #[tokio::test]
    async fn pages_that_need_no_request_are_never_taken_for_stuck() {
        // Without cookies: a cached response, and pages that are not on the network.
        let browser = Browser {
            cookies: None,
            navigation: Some(10),
        };
        let sending = Sending::new(true);
        connect(browser)
            .await
            .navigate("http://cached.test/", &sending)
            .await
            .unwrap();
        assert!(!sending.is_stuck());
        let slow = Browser {
            navigation: Some(6500),
            ..browser
        };
        for url in ["about:blank", "data:text/html,x", "file:///x.html"] {
            assert!(!needs_a_request(url), "{url}");
        }
        connect(slow)
            .await
            .navigate("file:///slow/disk.html", &sending)
            .await
            .unwrap();
        assert!(!sending.is_stuck());
        assert!(needs_a_request("HTTPS://a.test"));
    }
}
