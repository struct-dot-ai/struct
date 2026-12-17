//! One scrape's request: a GET of the endpoint's URL through the outbound guard for scrapes
//! ([`JobHttp`]), with one time limit for the whole answer and a size limit enforced while a gzip
//! body is decoded, so a small compressed answer can't grow past it in memory.
//!
//! Errors say what failed in words that are safe to store and show: never a URL, a header, a
//! credential or a response body.

use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use flate2::write::MultiGzDecoder;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, USER_AGENT};
use reqwest::Method;
use struct_notify::outbound::{JobError, JobHttp};
use struct_notify::Resolve;

use crate::presets::Auth;

/// One scrape's time limit, connecting and reading together.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// The largest body a scrape reads, after decompression.
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Prometheus text first; OpenMetrics text is read too.
pub const ACCEPT_FORMATS: &str =
    "text/plain;version=0.0.4;q=1,application/openmetrics-text;version=1.0.0;q=0.8,*/*;q=0.1";
pub const AGENT: &str = "Struct-Metric-Scrape/1";

/// A scrape that returned no body. The text is safe to store and show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchError(pub String);

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FetchError {}

/// What a scrape read: the body, the `Content-Type` it came under (`""` when none) and how long
/// the fetch took.
#[derive(Debug, Clone, PartialEq)]
pub struct Fetched {
    pub text: String,
    pub content_type: String,
    pub seconds: f64,
}

/// How scrapes go out: the guard, its resolver and the limits.
#[derive(Clone)]
pub struct Fetcher {
    http: JobHttp,
    resolver: Arc<dyn Resolve>,
    timeout: Duration,
    max_bytes: usize,
}

impl Fetcher {
    pub fn new(http: JobHttp, resolver: Arc<dyn Resolve>) -> Fetcher {
        Fetcher {
            http,
            resolver,
            timeout: TIMEOUT,
            max_bytes: MAX_BODY_BYTES,
        }
    }

    /// The same, with other limits (tests).
    pub fn with_limits(mut self, timeout: Duration, max_bytes: usize) -> Fetcher {
        self.timeout = timeout;
        self.max_bytes = max_bytes;
        self
    }

    /// GET the scrape body.
    pub async fn fetch(&self, url: &str, auth: &Auth) -> Result<Fetched, FetchError> {
        let started = Instant::now();
        let seconds = self.timeout.as_secs();
        match tokio::time::timeout(self.timeout, self.read(url, auth)).await {
            Ok(Ok((text, content_type))) => Ok(Fetched {
                text,
                content_type,
                seconds: started.elapsed().as_secs_f64(),
            }),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(FetchError(format!(
                "the endpoint did not answer within {seconds} seconds"
            ))),
        }
    }

    async fn read(&self, url: &str, auth: &Auth) -> Result<(String, String), FetchError> {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static(ACCEPT_FORMATS));
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        headers.insert(USER_AGENT, HeaderValue::from_static(AGENT));
        let authorization = match auth {
            Auth::None => None,
            Auth::Basic { username, password } => Some(format!(
                "Basic {}",
                STANDARD.encode(format!("{username}:{password}"))
            )),
            Auth::Bearer { token } => Some(format!("Bearer {token}")),
        };
        if let Some(value) = authorization {
            let mut value = HeaderValue::from_str(&value)
                .map_err(|_| FetchError("the sign-in can't be sent in a header".into()))?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        let mut response = self
            .http
            .send(
                Method::GET,
                url,
                headers,
                self.timeout,
                self.resolver.as_ref(),
            )
            .await
            .map_err(refused)?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(FetchError(format!("the endpoint answered HTTP {status}")));
        }
        let too_large = || {
            FetchError(format!(
                "the answer is larger than {} MiB",
                self.max_bytes / (1024 * 1024)
            ))
        };
        let header = |name: reqwest::header::HeaderName| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .trim()
                .to_owned()
        };
        if header(reqwest::header::CONTENT_LENGTH)
            .parse::<u64>()
            .is_ok_and(|length| length > self.max_bytes as u64)
        {
            return Err(too_large());
        }
        let content_type = header(reqwest::header::CONTENT_TYPE);
        let encoding = header(reqwest::header::CONTENT_ENCODING).to_ascii_lowercase();
        let gzip = match encoding.as_str() {
            "" | "identity" => false,
            "gzip" | "x-gzip" => true,
            _ => {
                return Err(FetchError(
                    "the endpoint compressed its answer in a way the scrape does not read".into(),
                ))
            }
        };
        let mut body = Bounded {
            bytes: Vec::new(),
            max: self.max_bytes,
            over: false,
        };
        let unreadable = || FetchError("the endpoint's compressed answer could not be read".into());
        let cut_short =
            || FetchError("the endpoint's compressed answer ended before it was complete".into());
        let mut decoder = gzip.then(|| {
            MultiGzDecoder::new(Bounded {
                bytes: Vec::new(),
                max: self.max_bytes,
                over: false,
            })
        });
        let mut fed = false;
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(_) => return Err(FetchError("the endpoint's answer could not be read".into())),
            };
            match decoder.as_mut() {
                None => body.write_all(&chunk).map_err(|_| too_large())?,
                Some(decoder) => {
                    fed |= !chunk.is_empty();
                    decoder.write_all(&chunk).map_err(|_| {
                        if decoder.get_ref().over {
                            too_large()
                        } else {
                            unreadable()
                        }
                    })?
                }
            }
        }
        if let Some(decoder) = decoder {
            // A stream that stopped inside a member, or held none, is refused: a body cut short is
            // never read as a shorter body.
            if !fed {
                return Err(cut_short());
            }
            body = decoder.finish().map_err(|_| cut_short())?;
            if body.over {
                return Err(too_large());
            }
        }
        let text = String::from_utf8(body.bytes)
            .map_err(|_| FetchError("the endpoint's answer is not valid UTF-8".into()))?;
        Ok((text, content_type))
    }
}

/// The body so far, refused once it would pass its limit: a write past it fails and marks it.
struct Bounded {
    bytes: Vec<u8>,
    max: usize,
    over: bool,
}

impl Write for Bounded {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len() + chunk.len() > self.max {
            self.over = true;
            return Err(std::io::Error::other("too large"));
        }
        self.bytes.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn refused(error: JobError) -> FetchError {
    match error {
        JobError::Timeout => FetchError("the endpoint did not answer in time".into()),
        JobError::Url | JobError::UserInfo | JobError::Blocked | JobError::Disallowed => {
            FetchError(format!("the endpoint was not fetched: {error}"))
        }
        _ => FetchError(format!("the endpoint could not be reached: {error}")),
    }
}
