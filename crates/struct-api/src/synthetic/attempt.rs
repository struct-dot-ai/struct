//! One attempt of a synthetic monitor's request.
//!
//! Every hop goes through the installation's outbound guard for synthetic monitors
//! ([`JobHttp::send`]): public addresses only, or the networks `STRUCT_SYNTHETIC_ALLOWED_NETWORKS`
//! allows, checked again at each send and pinned for the connection. The guard follows no
//! redirect, so this does, one request per hop, so that:
//!
//! - every hop is checked by the guard, and a hop to an address that is not allowed is refused
//!   before any connection is made;
//! - the synthetic monitor's own headers, which can hold a secret, go only to the scheme, host and
//!   port of its stored URL, never to a redirect target on another origin;
//! - no cookie an endpoint sets is sent to a later hop;
//! - there are at most [`MAX_REDIRECTS`] hops, and a `Location` that is not an HTTP(S) URL is a
//!   failed attempt.
//!
//! One attempt has one time limit for everything: every lookup, every hop and the body. Errors
//! say what failed in words that are safe to store and show: never a header, a credential or a
//! response body.

use std::io::Read;
use std::time::Instant;

use chrono::Utc;
use http::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_ENCODING, LOCATION, USER_AGENT};
use http::{HeaderMap, HeaderName, HeaderValue};
use struct_notify::destination::Resolve;
use struct_notify::outbound::{JobError, JobHttp, Origin};

use super::{certificate, status_matches, Request, MAX_BODY_BYTES, MAX_REDIRECTS};

/// Why a run failed, as stored on its points (`error.type`).
pub const ERROR_TYPES: [&str; 8] = [
    "dns",
    "connect",
    "tls",
    "timeout",
    "status",
    "assertion",
    "redirect",
    "unsafe_url",
];

/// How one attempt went. `error` is safe to store and show.
///
/// `status_code` and `tls_days_remaining` are those of the last hop that answered, also when the
/// attempt then failed while its body was read.
#[derive(Debug, Clone, PartialEq)]
pub struct Attempt {
    pub passed: bool,
    pub duration_seconds: f64,
    pub status_code: Option<u16>,
    pub error_type: Option<&'static str>,
    pub error: Option<String>,
    pub tls_days_remaining: Option<f64>,
}

const REDIRECTS: [u16; 5] = [301, 302, 303, 307, 308];

/// Make one attempt. Every way the endpoint can fail ends as a failed [`Attempt`].
pub async fn send(http: &JobHttp, resolver: &dyn Resolve, request: &Request) -> Attempt {
    let started = Instant::now();
    let deadline = started + request.timeout;
    let home = Origin::of(&request.url).ok();
    let mut url = request.url.clone();
    let mut hops = 0;
    let mut status: Option<u16> = None;
    let mut tls: Option<f64> = None;
    let failed =
        |status: Option<u16>, tls: Option<f64>, kind: &'static str, error: String| Attempt {
            passed: false,
            duration_seconds: started.elapsed().as_secs_f64(),
            status_code: status,
            error_type: Some(kind),
            error: Some(error),
            tls_days_remaining: tls,
        };
    let timed_out = |status, tls| {
        failed(
            status,
            tls,
            "timeout",
            format!(
                "the endpoint did not answer within {} seconds",
                request.timeout.as_secs()
            ),
        )
    };
    loop {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(super::USER_AGENT));
        headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        if home.is_some() && Origin::of(&url).ok() == home {
            for (name, value) in &request.headers {
                if let (Ok(name), Ok(value)) = (
                    HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_str(value),
                ) {
                    headers.insert(name, value);
                }
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return timed_out(status, tls);
        }
        let response = match http
            .send(request.method.clone(), &url, headers, left, resolver)
            .await
        {
            Ok(response) => response,
            Err(error) => {
                let (kind, text) = match error {
                    JobError::Dns | JobError::NoAddresses => {
                        ("dns", "the endpoint's name could not be looked up")
                    }
                    JobError::Timeout => return timed_out(status, tls),
                    JobError::Tls => ("tls", "the TLS handshake with the endpoint failed"),
                    JobError::Connect | JobError::Transport => {
                        ("connect", "the endpoint could not be reached")
                    }
                    _ if hops > 0 => (
                        "unsafe_url",
                        "the endpoint redirected to an address that is not allowed",
                    ),
                    _ => (
                        "unsafe_url",
                        "the URL is not an HTTP(S) endpoint Struct may send to",
                    ),
                };
                return failed(status, tls, kind, text.to_owned());
            }
        };
        let code = response.status().as_u16();
        status = Some(code);
        tls = response
            .extensions()
            .get::<reqwest::tls::TlsInfo>()
            .and_then(|info| info.peer_certificate())
            .and_then(certificate::not_after)
            .map(|expires| {
                let seconds = (expires - Utc::now()).num_milliseconds() as f64 / 1000.0;
                (seconds / 86_400.0 * 100.0).round() / 100.0
            });
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let follow = REDIRECTS.contains(&code)
            && location.is_some()
            && !status_matches(code, &request.assertions.statuses);
        if !follow {
            return judge(response, request, started, deadline, code, tls).await;
        }
        drop(response);
        hops += 1;
        if hops > MAX_REDIRECTS {
            return failed(
                status,
                tls,
                "redirect",
                format!("the endpoint redirected more than {MAX_REDIRECTS} times"),
            );
        }
        match redirect_target(&url, location.as_deref().unwrap_or_default()) {
            Some(target) => url = target,
            None => {
                return failed(
                    status,
                    tls,
                    "redirect",
                    "the endpoint redirected to something that is not an HTTP(S) URL".to_owned(),
                )
            }
        }
    }
}

/// The absolute URL a redirect points at, without a fragment, or none when no HTTP(S) request
/// can be made of it.
fn redirect_target(base: &str, location: &str) -> Option<String> {
    let base = reqwest::Url::parse(base).ok()?;
    let mut target = base.join(location).ok()?;
    target.set_fragment(None);
    if !matches!(target.scheme(), "http" | "https") || target.host_str().is_none() {
        return None;
    }
    Some(target.to_string())
}

/// Read the body, within the attempt's time and [`MAX_BODY_BYTES`], and judge the answer.
async fn judge(
    mut response: reqwest::Response,
    request: &Request,
    started: Instant,
    deadline: Instant,
    code: u16,
    tls: Option<f64>,
) -> super::attempt::Attempt {
    let failed = |kind: &'static str, error: String| Attempt {
        passed: false,
        duration_seconds: started.elapsed().as_secs_f64(),
        status_code: Some(code),
        error_type: Some(kind),
        error: Some(error),
        tls_days_remaining: tls,
    };
    let mut body: Vec<u8> = Vec::new();
    if request.method == http::Method::GET {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, response.chunk()).await {
                Err(_) | Ok(Err(_)) if Instant::now() >= deadline => {
                    return failed(
                        "timeout",
                        format!(
                            "the endpoint did not answer within {} seconds",
                            request.timeout.as_secs()
                        ),
                    )
                }
                Err(_) => continue,
                Ok(Err(_)) => {
                    return failed(
                        "connect",
                        "the endpoint could not be reached while its body was read".to_owned(),
                    )
                }
                Ok(Ok(None)) => break,
                Ok(Ok(Some(chunk))) => {
                    let room = MAX_BODY_BYTES - body.len();
                    body.extend_from_slice(&chunk[..chunk.len().min(room)]);
                    if body.len() >= MAX_BODY_BYTES {
                        break;
                    }
                }
            }
        }
    }
    let duration = started.elapsed().as_secs_f64();
    let assertions = &request.assertions;
    if !status_matches(code, &assertions.statuses) {
        return failed("status", format!("the endpoint answered HTTP {code}"));
    }
    if let Some(limit) = assertions.max_duration_ms {
        let took = (duration * 1000.0) as i64;
        if took > limit {
            return failed(
                "assertion",
                format!("the answer took {took} ms, longer than {limit} ms"),
            );
        }
    }
    if let Some(expected) = &assertions.body_contains {
        let encoding = response
            .headers()
            .get(CONTENT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let found = text(&body, &encoding).is_some_and(|text| text.contains(expected.as_str()));
        if !found {
            return failed(
                "assertion",
                "the body does not contain the expected text".to_owned(),
            );
        }
    }
    Attempt {
        passed: true,
        duration_seconds: duration,
        status_code: Some(code),
        error_type: None,
        error: None,
        tls_days_remaining: tls,
    }
}

/// The first [`MAX_BODY_BYTES`] of the body as text, or none when it was sent in an encoding this
/// does not read. A gzip body is read up to that much of what it inflates to, and may end
/// mid-stream: only its start is looked at.
fn text(raw: &[u8], encoding: &str) -> Option<String> {
    let bytes = match encoding {
        "" | "identity" => raw.to_vec(),
        "gzip" | "x-gzip" => {
            let mut inflated = Vec::new();
            let mut reader = flate2::read::MultiGzDecoder::new(raw).take(MAX_BODY_BYTES as u64);
            match reader.read_to_end(&mut inflated) {
                Ok(_) => inflated,
                Err(_) if !inflated.is_empty() => inflated,
                Err(_) => return None,
            }
        }
        _ => return None,
    };
    Some(String::from_utf8_lossy(&bytes).into_owned())
}
