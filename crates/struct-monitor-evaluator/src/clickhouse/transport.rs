//! One HTTP request to ClickHouse and its answer, behind [`Transport`]: reqwest's client ([`Http`]) in the
//! process, a scripted ClickHouse in the tests. Everything else is the reader's, around it: which
//! connection a request may use ([`super::connections`]), the client's 60 s, the retries, and every
//! failure's text and class.

use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::Duration;

use futures::future::BoxFuture;

use super::connections::CONNECTOR_LIMIT;
use super::CONNECT_TIMEOUT_SECONDS;

/// How long an idle connection is kept for the next request: aiohttp's `keepalive_timeout`, which
/// clickhouse-connect leaves at 30 s for the Python reader. A connection ClickHouse closes sooner is
/// dropped from the pool when its close arrives; a request that meets the close is asked again
/// ([`NoAnswer::closed`]), as clickhouse-connect asks it.
pub const KEEPALIVE_SECONDS: u64 = 30;

/// One request, as the reader sends it: `POST <url>?<query>` with Basic auth and the body.
#[derive(Clone, Copy, Debug)]
pub struct Outgoing<'a> {
    /// `scheme://host:port/`.
    pub url: &'a str,
    pub username: &'a str,
    pub password: &'a str,
    pub query: &'a [(String, String)],
    pub content_type: &'a str,
    /// Sent as `X-ClickHouse-Query-Id` too, when set.
    pub query_id: Option<&'a str>,
    pub body: &'a [u8],
}

/// An answer's status line and headers; the body is read when asked for, and never when the answer is
/// dropped first (a retried 503, say, as clickhouse-connect closes it unread).
pub trait Incoming: Send {
    fn status(&self) -> u16;
    fn header(&self, name: &str) -> Option<String>;
    fn body(self: Box<Self>) -> BoxFuture<'static, Result<Vec<u8>, NoAnswer>>;
}

/// A request that got no answer, or an answer cut off.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoAnswer {
    /// What failed, without the URL ([`super::describe`]).
    pub text: String,
    /// The server closed a kept-alive connection ([`super::server_closed_the_connection`]): asked again.
    pub closed: bool,
    /// A new connection wasn't made within the connect timeout (aiohttp's `ConnectionTimeoutError`).
    pub connect_timed_out: bool,
    /// Request construction or connection setup failed before the HTTP request started.
    pub before_send: bool,
}

/// Sends one request.
pub trait Transport: Send + Sync {
    fn send<'a>(
        &'a self,
        request: Outgoing<'a>,
    ) -> BoxFuture<'a, Result<Box<dyn Incoming>, NoAnswer>>;
}

// The reader can cancel a request before reqwest returns an error. Track DNS/TCP/TLS
// establishment for this poll only: if an idle connection wins the race, hyper continues
// the fresh connection in a separate task and our request is already on the pooled one.
tokio::task_local! {
    static CONNECTING: Cell<bool>;
}

async fn track_connection<F: Future>(connect: F) -> F::Output {
    let mut connect = pin!(connect);
    poll_fn(|cx| {
        let state = connect.as_mut().poll(cx);
        if state.is_pending() {
            let _ = CONNECTING.try_with(|flag| flag.set(true));
        }
        state
    })
    .await
}

/// Mark the first HTTP attempt past connection setup. No later failure can undo a send.
pub(super) async fn track_send<T>(
    request: impl Future<Output = Result<T, NoAnswer>>,
    sent: &AtomicBool,
) -> Result<T, NoAnswer> {
    let mut request = pin!(request);
    poll_fn(|cx| {
        CONNECTING.sync_scope(Cell::new(false), || {
            let response = request.as_mut().poll(cx);
            let started = match &response {
                Poll::Ready(Ok(_)) => true,
                Poll::Ready(Err(failure)) => !failure.before_send,
                Poll::Pending => !CONNECTING.with(Cell::get),
            };
            if started {
                sent.store(true, Ordering::Relaxed);
            }
            response
        })
    })
    .await
}

/// reqwest's client: a new connection is made within the connect timeout; nothing else bounds a request
/// here (the reader bounds it by the client's 60 s), and nothing is asked again (the reader decides).
pub struct Http {
    client: reqwest::Client,
}

impl Http {
    /// Trusting `SSL_CERT_FILE`'s certificates as well as the bundled web roots.
    pub fn new() -> Result<Http, String> {
        Http::trusting(&crate::tls::extra_roots()?)
    }

    /// Trusting `roots` as well as the bundled web roots, and not `SSL_CERT_FILE`'s: for a caller
    /// that names its own certificate authorities.
    pub fn trusting(roots: &[reqwest::Certificate]) -> Result<Http, String> {
        let client = crate::tls::trusting(reqwest::Client::builder(), roots)
            .connector_layer(tower::util::MapFutureLayer::new(track_connection))
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECONDS))
            // Python's: a read after a quiet spell uses a warm connection, where a new one would meet
            // whatever refuses new connections then.
            .pool_idle_timeout(Duration::from_secs(KEEPALIVE_SECONDS))
            .pool_max_idle_per_host(CONNECTOR_LIMIT)
            .user_agent(concat!(
                "struct-monitor-evaluator/",
                env!("CARGO_PKG_VERSION")
            ))
            // One send per attempt: this reader decides what is asked again.
            .retry(reqwest::retry::never())
            .build()
            .map_err(|error| format!("ClickHouse client: {error}"))?;
        Ok(Http { client })
    }
}

impl Transport for Http {
    fn send<'a>(
        &'a self,
        request: Outgoing<'a>,
    ) -> BoxFuture<'a, Result<Box<dyn Incoming>, NoAnswer>> {
        let mut builder = self
            .client
            .post(request.url)
            .basic_auth(request.username, Some(request.password))
            .query(request.query)
            .header(reqwest::header::CONTENT_TYPE, request.content_type);
        if let Some(query_id) = request.query_id {
            builder = builder.header("X-ClickHouse-Query-Id", query_id);
        }
        let builder = builder.body(request.body.to_vec());
        Box::pin(async move {
            match builder.send().await {
                Ok(response) => Ok(Box::new(Answer(response)) as Box<dyn Incoming>),
                Err(error) => Err(no_answer(error)),
            }
        })
    }
}

struct Answer(reqwest::Response);

impl Incoming for Answer {
    fn status(&self) -> u16 {
        self.0.status().as_u16()
    }

    fn header(&self, name: &str) -> Option<String> {
        self.0
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    }

    /// Each chunk is appended as it arrives and let go, so the answer is held once. reqwest's `bytes()`
    /// keeps every chunk until it copies them into one buffer, which `to_vec` copied again: 16 answers of
    /// 32.7 MiB at once peaked at 845 MiB that way and at 631 MiB this way.
    fn body(self: Box<Self>) -> BoxFuture<'static, Result<Vec<u8>, NoAnswer>> {
        Box::pin(async move {
            let mut response = self.0;
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(no_answer)? {
                body.extend_from_slice(&chunk);
            }
            Ok(body)
        })
    }
}

/// reqwest's error as the reader reads it.
pub fn no_answer(error: reqwest::Error) -> NoAnswer {
    let closed = super::server_closed_the_connection(&error);
    let connect_timed_out = error.is_connect() && error.is_timeout();
    NoAnswer {
        before_send: error.is_connect() || error.is_builder(),
        text: super::describe(error),
        closed,
        connect_timed_out,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// A server that answers each request on a kept-alive connection with an empty 200, counting the
    /// connections it accepts; with `idle_close`, it closes a connection that long after an answer, as
    /// ClickHouse's `keep_alive_timeout` does.
    async fn server(idle_close: Option<Duration>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let accepted = Arc::new(AtomicUsize::new(0));
        let counted = accepted.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let read = match idle_close {
                            Some(after) => {
                                match tokio::time::timeout(after, socket.read(&mut chunk)).await {
                                    Ok(read) => read,
                                    Err(_) => return,
                                }
                            }
                            None => socket.read(&mut chunk).await,
                        };
                        let Ok(n) = read else { return };
                        if n == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..n]);
                        let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
                            continue;
                        };
                        let head = String::from_utf8_lossy(&buffer[..end]).to_lowercase();
                        let length: usize = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length: "))
                            .map(|value| value.trim().parse().unwrap())
                            .unwrap_or(0);
                        if buffer.len() < end + 4 + length {
                            continue;
                        }
                        buffer.drain(..end + 4 + length);
                        let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                        if socket.write_all(answer).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (url, accepted)
    }

    async fn status(http: &Http, url: &str) -> u16 {
        let outgoing = Outgoing {
            url,
            username: "telemetry_monitor",
            password: "secret",
            query: &[],
            content_type: "text/plain; charset=utf-8",
            query_id: None,
            body: b"SELECT 1",
        };
        let answer = http.send(outgoing).await.unwrap();
        let status = answer.status();
        answer.body().await.unwrap();
        status
    }

    /// A read after a quiet spell shorter than aiohttp's `keepalive_timeout` goes out on the
    /// connection the last read used, as the Python reader's does, not on a new one: a fault that
    /// refuses new connections then leaves both readers their reads.
    #[tokio::test]
    async fn a_read_after_a_quiet_spell_goes_out_on_the_kept_connection() {
        let (url, accepted) = server(None).await;
        let http = Http::new().unwrap();
        assert_eq!(status(&http, &url).await, 200);
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(status(&http, &url).await, 200);
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }

    /// A kept connection ClickHouse closed while it was idle isn't used again: the next read gets a new
    /// one and its answer.
    #[tokio::test]
    async fn a_connection_the_server_closed_while_idle_is_not_used_again() {
        let (url, accepted) = server(Some(Duration::from_millis(300))).await;
        let http = Http::new().unwrap();
        assert_eq!(status(&http, &url).await, 200);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(status(&http, &url).await, 200);
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
    }
}
