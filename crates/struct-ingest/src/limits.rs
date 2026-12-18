//! The limits that protect a replica, and how it refuses past them: the body sizes, the gzip
//! bodies and requests in flight at once, and the retryable `503`.

use axum::{
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use tokio::sync::Semaphore;

pub const MAX_BODY_SIZE: usize = 5 * 1024 * 1024; // 5MB
/// The largest body the router reads: axum's default limit (axum-core 0.5's `DEFAULT_LIMIT`),
/// which `router` keeps; its body extractor answers 413 past it. A request whose `Content-Length`
/// already declares more gets that 413 from `admit` instead, before it takes a permit or has its
/// body read. A test of the hosted ingest, `test_the_wire_limit_is_axums`, keeps the two the same.
pub const WIRE_BODY_LIMIT: usize = 2 * 1024 * 1024;
/// Largest body accepted after gzip decompression. The wire body is already
/// capped (axum's 2 MiB default), but gzip can expand ~1000x, so the
/// decompressed size is capped separately to keep a small request from
/// exhausting replica memory. Stays below the collector's 20 MiB
/// `max_request_body_size` default and the queue's 20 MiB record limit.
pub const MAX_DECOMPRESSED_BODY_SIZE: usize = 16 * 1024 * 1024; // 16 MiB
/// Gzip bodies decoded or forwarded at once per replica. While decoding, a
/// body holds up to 2 MiB compressed plus a buffer that doubles as it grows,
/// so up to 32 MiB for 16 MiB of output: 8 bodies peak near 272 MiB, which
/// fits a 0.5 GiB replica (the benchmark measured 375 MB there) and leaves room
/// on a 1 GiB one. Past it a gzip request gets 503 (retryable) instead of
/// queueing.
pub const MAX_CONCURRENT_GZIP_BODIES: usize = 8;
/// What one gzip permit stands for in that arithmetic: 2 MiB compressed plus up to 32 MiB of
/// buffer. A compact Observation batch takes `observations::REBUILD_PERMITS` of them, set from
/// what rebuilding one is measured to hold (there).
pub const GZIP_PERMIT_BYTES: usize = 34 * 1024 * 1024;
/// OTLP requests a replica serves at once where nothing sets `INGEST_MAX_IN_FLIGHT`: the floor,
/// so a new environment or a lost setting is never uncapped. A deployment sets the value measured
/// for its size (128 at 0.5 vCPU). Past the limit the next request gets 503 with
/// `Retry-After` before its body is read (`admit`), so a replica offered more than its CPU can
/// serve refuses the excess instead of holding bodies until it is killed for memory. 64 is what
/// the ingest benchmark measured on a 0.25 vCPU / 0.5 GiB replica with one Tokio
/// worker: about 25 requests are in flight at its capacity, and at twice its capacity a limit of
/// 64 served about 530 requests a second, refused the rest and held 60 MB, where no limit got
/// the replica killed for memory over and over. `/health` is never counted.
pub const MAX_IN_FLIGHT: usize = 64;

/// Bodies larger than this are checked on a blocking thread.
pub const INLINE_CHECK_MAX_BYTES: usize = 1024 * 1024;
/// Gzip bodies up to this size, compressed, are expanded on the request's own task first; larger
/// ones on a blocking thread. Expanding a small body takes less than handing it to a blocking
/// thread and waking the task again.
pub const INLINE_GUNZIP_MAX_BYTES: usize = 64 * 1024;
/// The most a body expands to on the request's own task. A small body can still expand far past
/// it, so one that would go further stops there, and one that fails its checksum or size trailer
/// fails there; either is then expanded again, whole, on a blocking thread, which gives the
/// answer. A body checked on the task reads at most this much output in each of its two passes (one
/// member at its stated size, then the streaming decoder), so a bomb or a bad trailer never keeps
/// the worker longer than that.
pub const INLINE_GUNZIP_OUTPUT_MAX_BYTES: usize = 256 * 1024;
/// How full the in-process queue of Observation batches may be, in percent, before `admit`
/// refuses the next batch request with 503 before its body is read, where the server sets the
/// queue ([`crate::state::Ingest::refuse_batches_while_queue_full`]). Past it, a native batch
/// admitted anyway would hold its permit and decoded body while it waits up to the queue's timeout
/// for room, and then get the same 503. Compact batches, which are rebuilt into OTLP and forwarded
/// without waiting on this queue, are refused too: the body, and so its format, is not read yet.
pub const QUEUE_ADMISSION_PERCENT: usize = 90;
/// What a 503 asks the sender to wait before retrying, in seconds.
pub const RETRY_AFTER_SECONDS: &str = "2";

/// The cap on OTLP requests in flight per replica: `INGEST_MAX_IN_FLIGHT` when it is set, else
/// `MAX_IN_FLIGHT`. Zero is refused rather than read as "no cap".
pub fn max_in_flight(setting: Result<String, std::env::VarError>) -> Result<usize, String> {
    let raw = match setting {
        Ok(raw) => raw,
        Err(std::env::VarError::NotPresent) => return Ok(MAX_IN_FLIGHT),
        Err(e) => return Err(format!("INGEST_MAX_IN_FLIGHT: {e}")),
    };
    match raw.trim().parse::<usize>() {
        Ok(cap) if (1..=Semaphore::MAX_PERMITS).contains(&cap) => Ok(cap),
        _ => Err(format!(
            "INGEST_MAX_IN_FLIGHT must be a whole number of requests, at least 1, not {raw:?}"
        )),
    }
}

/// The body length a request declares: its one `Content-Length`, as a plain number, when it has
/// no `Transfer-Encoding`, which overrides it (hyper keeps a `Content-Length` sent before a
/// `Transfer-Encoding: chunked` and reads the body as chunked). Anything else is undeclared: no
/// header, an empty, signed, non-numeric or out-of-range value, or more than one. Over HTTP/1.1
/// hyper answers 400 itself to a value it cannot parse or to two that differ, and keeps one of two
/// equal ones, so those reach here only from callers that are not hyper (the tests).
pub fn declared_length(headers: &HeaderMap) -> Option<u64> {
    if headers.contains_key(axum::http::header::TRANSFER_ENCODING) {
        return None;
    }
    let mut values = headers.get_all(axum::http::header::CONTENT_LENGTH).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return None;
    };
    let digits = value.to_str().ok()?.trim();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// The 413 axum's body extractor answers past `WIRE_BODY_LIMIT`, word for word, for a request whose
/// `Content-Length` says so before anything is read.
pub fn body_too_large() -> Response {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        "Failed to buffer the request body: length limit exceeded",
    )
        .into_response()
}

/// `work(cap, owned)` for an input of `len` bytes whose output may reach `limit`. Up to
/// `inline_max` bytes of input it runs on this task with its output capped at `inline_cap`; if it
/// did not succeed there (`failed`), for one because that cap, below `limit`, stopped it, it runs
/// again on a blocking thread with the whole `limit`, as larger inputs do at once. `owned`
/// goes with the work and comes back with its result, so whatever it holds is held until the
/// work ends.
pub async fn on_task_or_blocking<O, T, W>(
    len: usize,
    inline_max: usize,
    inline_cap: usize,
    limit: usize,
    owned: O,
    work: W,
    failed: impl Fn(&T) -> bool,
) -> Result<(T, O), tokio::task::JoinError>
where
    O: Send + 'static,
    T: Send + 'static,
    W: Fn(usize, O) -> (T, O) + Send + 'static,
{
    let mut owned = owned;
    if len <= inline_max {
        let cap = limit.min(inline_cap);
        let (output, back) = work(cap, owned);
        if cap == limit || !failed(&output) {
            return Ok((output, back));
        }
        owned = back;
    }
    tokio::task::spawn_blocking(move || work(limit, owned)).await
}

pub fn service_unavailable(message: &'static str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [("retry-after", RETRY_AFTER_SECONDS)],
        message,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::thread::{self, ThreadId};

    use super::{on_task_or_blocking, INLINE_GUNZIP_MAX_BYTES, INLINE_GUNZIP_OUTPUT_MAX_BYTES};

    const MAX: usize = INLINE_GUNZIP_MAX_BYTES;
    const CAP: usize = INLINE_GUNZIP_OUTPUT_MAX_BYTES;
    const LIMIT: usize = 16 << 20;

    /// What a work making `output` bytes made (`None` past its cap), and where each run of it ran
    /// with what cap.
    async fn run_work(
        len: usize,
        limit: usize,
        output: usize,
    ) -> (Option<usize>, Vec<(ThreadId, usize)>) {
        on_task_or_blocking(
            len,
            MAX,
            CAP,
            limit,
            Vec::new(),
            move |cap, mut runs: Vec<(ThreadId, usize)>| {
                runs.push((thread::current().id(), cap));
                ((output <= cap).then_some(output), runs)
            },
            Option::is_none,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn small_inputs_run_on_the_task_and_large_ones_on_a_blocking_thread() {
        let here = thread::current().id();
        for len in [0, MAX] {
            assert_eq!(
                run_work(len, LIMIT, CAP).await,
                (Some(CAP), vec![(here, CAP)])
            );
        }
        let (made, runs) = run_work(MAX + 1, LIMIT, 1_000).await;
        assert_eq!(made, Some(1_000));
        assert_eq!(runs.len(), 1);
        assert_ne!(runs[0].0, here);
        assert_eq!(runs[0].1, LIMIT);
    }

    #[tokio::test]
    async fn a_small_input_that_expands_past_the_cap_runs_again_on_a_blocking_thread() {
        let here = thread::current().id();
        // Past the cap, within the limit: stopped here, then made whole elsewhere.
        let (made, runs) = run_work(MAX, LIMIT, CAP + 1).await;
        assert_eq!(made, Some(CAP + 1));
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0], (here, CAP));
        assert_ne!(runs[1].0, here);
        assert_eq!(runs[1].1, LIMIT);
        // Past the limit too: refused on the blocking thread, with the whole limit.
        let (made, runs) = run_work(MAX, LIMIT, LIMIT + 1).await;
        assert_eq!(made, None);
        assert_eq!(runs.len(), 2);
        // A limit no larger than the cap: its answer here is final.
        assert_eq!(run_work(MAX, CAP, CAP + 1).await, (None, vec![(here, CAP)]));
    }
}
