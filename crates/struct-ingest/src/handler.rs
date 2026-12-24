//! One request through ingest, for any admission: checked, admitted, gzip undone, an
//! Observation batch rebuilt or checked, measured, and handed to the sink.

use axum::{
    extract::{OriginalUri, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use std::sync::Arc;
use tracing::error;

use crate::admission::{ingest_key, missing_key, Admission, Admitted};
#[cfg(feature = "bench")]
use crate::bench;
use crate::body::{
    gunzip_limited, parse_content_encoding, validate_content_type, ContentEncoding, GunzipError,
};
use crate::events::Event;
use crate::limits::service_unavailable;
#[cfg_attr(feature = "bench", allow(unused_imports))]
use crate::limits::{INLINE_CHECK_MAX_BYTES, MAX_BODY_SIZE, MAX_DECOMPRESSED_BODY_SIZE};
use crate::otlp_check::{self, Encoding, Signal};
use crate::queue::{self, Measures, QueueError};
use crate::sink::forward_to_collector;
use crate::state::Ingest;
use crate::{native_batches, observations, otlp_response, LOG_TARGET};

/// Main ingestion handler. Checks, admits, measures, and hands the body to the sink.
pub async fn ingest_handler<A: Admission>(
    State(state): State<Arc<Ingest<A>>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    // Reject oversized payloads.
    if body.len() > limit!(MAX_BODY_SIZE, max_body_size) {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            limit_message!(
                "Request body exceeds 5MB limit",
                "Request body exceeds the benchmark limit of {} bytes",
                limit!(MAX_BODY_SIZE, max_body_size)
            ),
        )
            .into_response();
    }

    // Validate Content-Type.
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    // A compact Observation batch is not OTLP until it is rebuilt, below.
    let observation_batch = uri.path() == observations::BATCHES_PATH;
    if observation_batch {
        if !observations::is_batch_content_type(content_type) {
            return (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content-Type must be application/octet-stream",
            )
                .into_response();
        }
    } else if let Err(msg) = validate_content_type(content_type) {
        return (StatusCode::UNSUPPORTED_MEDIA_TYPE, msg).into_response();
    }

    // Validate Content-Encoding (absent, identity or gzip).
    let content_encoding = match parse_content_encoding(&headers) {
        Ok(encoding) => encoding,
        Err(msg) => return (StatusCode::UNSUPPORTED_MEDIA_TYPE, msg).into_response(),
    };

    // Admission: who sent this key, or the answer that refuses it, before anything is decoded.
    let Some(key) = ingest_key(&headers) else {
        return missing_key();
    };
    let sender = match state.admission.admit(key).await {
        Ok(sender) => sender,
        Err(refusal) => return refusal,
    };

    // The body as received on the wire, compressed for a gzip sender: what `Telemetry totals`
    // reports as `body_bytes` and the queued record carries as `x-struct-wire-bytes`.
    let byte_count = body.len() as u64;

    // Undo gzip transport compression only after authentication, so
    // unauthenticated callers cannot make the proxy spend CPU on it. The
    // permit bounds decoded bodies in memory: it goes with the decoding, on
    // this task for a small body (`limits::on_task_or_blocking`) or on a
    // blocking thread, so a cancelled request cannot free it while decoding
    // still runs, and then lives until this handler returns, after the
    // forward; an all-native Observation batch gives it back as soon as it is
    // decompressed.
    let mut _gzip_permit = None;
    let body = match content_encoding {
        ContentEncoding::Identity => body,
        ContentEncoding::Gzip => {
            // A compact batch takes what its rebuild needs here, at once, so it never holds
            // part of it while waiting for the rest.
            let permits = if observation_batch {
                observations::REBUILD_PERMITS
            } else {
                1
            };
            let Ok(permit) = state.gzip_permits.clone().try_acquire_many_owned(permits) else {
                #[cfg(feature = "bench")]
                bench::refused(bench::Refusal::GzipBusy);
                sender.log(Event::GzipRefused {
                    path: uri.path(),
                    reason: "busy",
                });
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [("retry-after", "1")],
                    "Too many compressed requests in progress; retry",
                )
                    .into_response();
            };
            #[cfg(feature = "bench")]
            let gunzip_started = std::time::Instant::now();
            // A batch is at most 1 MiB before compression; anything larger is refused by
            // the codec anyway, so it is not expanded further than that.
            let gunzip_limit = if observation_batch {
                struct_observation_codec::MAX_BATCH_BYTES
            } else {
                limit!(MAX_DECOMPRESSED_BODY_SIZE, max_decompressed_body_size)
            };
            let on_task_limit = gunzip_limit.min(crate::limits::INLINE_GUNZIP_OUTPUT_MAX_BYTES);
            let len = body.len();
            let decoded = crate::limits::on_task_or_blocking(
                body,
                len,
                crate::limits::INLINE_GUNZIP_MAX_BYTES,
                permit,
                |body| crate::body::one_member(body, on_task_limit).map(Ok),
                move |body, permit| (gunzip_limited(&body, gunzip_limit), permit),
            )
            .await;
            #[cfg(feature = "bench")]
            bench::stage(bench::Stage::Gunzip, gunzip_started);
            match decoded {
                Ok((Ok(plain), permit)) => {
                    _gzip_permit = Some(permit);
                    Bytes::from(plain)
                }
                Ok((Err(GunzipError::TooLarge), _)) => {
                    sender.log(Event::GzipRefused {
                        path: uri.path(),
                        reason: "too_large",
                    });
                    if observation_batch {
                        let limit = struct_observation_codec::Limit::BatchBytes;
                        return observations::Refusal::TooLarge(limit).into_response();
                    }
                    return (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        limit_message!(
                            "Decompressed request body exceeds 16 MiB limit",
                            "Decompressed request body exceeds the benchmark limit of {} bytes",
                            limit!(MAX_DECOMPRESSED_BODY_SIZE, max_decompressed_body_size)
                        ),
                    )
                        .into_response();
                }
                Ok((Err(GunzipError::Invalid), _)) => {
                    sender.log(Event::GzipRefused {
                        path: uri.path(),
                        reason: "invalid",
                    });
                    return (StatusCode::BAD_REQUEST, "Request body is not valid gzip")
                        .into_response();
                }
                Err(e) => {
                    error!(target: LOG_TARGET, error = %e, "Gzip decompression task failed");
                    return (StatusCode::INTERNAL_SERVER_ERROR, "Decompression failed")
                        .into_response();
                }
            }
        }
    };

    // An all-native batch is checked by its frames and queued as it is, with no definitions
    // and no rebuild. Its gzip permit bounded gunzip; once that is done the batch is at most
    // 1 MiB, less than a plain body, so the permit is given back before the send and a slow
    // broker never holds it. Today's compact batch goes on to its rebuild below; any other
    // format version is refused for good.
    if observation_batch {
        match native_batches::format_of(&body) {
            native_batches::Format::Native => {
                drop(_gzip_permit.take());
                if !state.native_batches {
                    // Counted and reported once per totals tick, never logged per request.
                    return state
                        .native_waiting
                        .answer(native_batches::Wait::NotEnabled);
                }
                return accept_native_batch(&state, &sender, byte_count, body).await;
            }
            native_batches::Format::Unsupported => {
                sender.log(Event::UnsupportedBatchFormat);
                return native_batches::Refusal::UnsupportedFormatVersion.into_response();
            }
            native_batches::Format::Compact => {}
        }
    }

    // What the sender sent, uncompressed (`Measures::plain_bytes`): the body with gzip undone,
    // taken here, before a compact Observation batch is rebuilt into the larger OTLP the sink gets.
    let plain_bytes = body.len() as u64;

    // From here `path` and the content type are what the sink gets. An OTLP
    // request keeps its own. A compact Observation batch is rebuilt into
    // protobuf OTLP logs and then handled exactly as a `/v1/logs` request:
    // checked, measured, sent and answered the same way. Rebuilding expands the
    // body a second time, after gzip, so it needs the same admission as gzip
    // for compressed and uncompressed batches alike. `rebuild` gives the permit
    // back while it fetches definitions and takes one again to decode; the one
    // it returns is held until this handler returns, after the forward.
    let (body, path, content_type_header, batch_records) = if observation_batch {
        let permit = match _gzip_permit.take() {
            Some(permit) => permit,
            None => {
                let Ok(permit) = state
                    .gzip_permits
                    .clone()
                    .try_acquire_many_owned(observations::REBUILD_PERMITS)
                else {
                    #[cfg(feature = "bench")]
                    bench::refused(bench::Refusal::GzipBusy);
                    sender.log(Event::BatchBusy { path: uri.path() });
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [("retry-after", "1")],
                        observations::BUSY,
                    )
                        .into_response();
                };
                permit
            }
        };
        let (rebuilt, permit) = state
            .observations
            .rebuild(
                &sender,
                body,
                limit!(MAX_DECOMPRESSED_BODY_SIZE, max_decompressed_body_size),
                permit,
                &state.gzip_permits,
            )
            .await;
        _gzip_permit = permit;
        match rebuilt {
            Ok(batch) => {
                // The codec's own count of the batch's records, one log record each.
                let records = batch.record_count as u64;
                (
                    Bytes::from(batch.otlp),
                    Signal::Logs.path(),
                    HeaderValue::from_static("application/x-protobuf"),
                    Some(records),
                )
            }
            Err(refusal) => return refusal.into_response(),
        }
    } else {
        let content_type = headers.get("content-type").expect("validated above");
        (body, uri.path(), content_type.clone(), None)
    };
    let content_type = if observation_batch {
        "application/x-protobuf"
    } else {
        content_type
    };

    // The queue acknowledges before the collector has read the body, so a
    // body the collector cannot decode is refused here instead of being
    // accepted and then dropped. The collector path keeps the collector's own
    // answer.
    let queue_target = match state.sink.otlp_queue() {
        Some(_) => {
            let (Some(signal), Some(encoding)) = (
                Signal::from_path(path),
                Encoding::from_content_type(content_type),
            ) else {
                return (StatusCode::NOT_FOUND, "Unknown OTLP path").into_response();
            };
            #[cfg(feature = "bench")]
            let check_started = std::time::Instant::now();
            let inline = body.len() <= limit!(INLINE_CHECK_MAX_BYTES, inline_check_max_bytes);
            let checked = if inline {
                otlp_check::check(signal, encoding, &body)
            } else {
                // The task holds the body, so it also holds the gzip permit,
                // as gunzip does: a cancelled request cannot free the permit
                // while the check still has the decoded body in memory.
                let body = body.clone();
                let permit = _gzip_permit.take();
                match tokio::task::spawn_blocking(move || {
                    (otlp_check::check(signal, encoding, &body), permit)
                })
                .await
                {
                    Ok((result, permit)) => {
                        _gzip_permit = permit;
                        result
                    }
                    Err(e) => {
                        error!(target: LOG_TARGET, error = %e, "OTLP check task failed");
                        return (StatusCode::INTERNAL_SERVER_ERROR, "Body check failed")
                            .into_response();
                    }
                }
            };
            #[cfg(feature = "bench")]
            bench::stage(
                if inline {
                    bench::Stage::CheckInline
                } else {
                    bench::Stage::CheckBlocking
                },
                check_started,
            );
            let checked_records = match checked {
                Ok(records) => records,
                Err(otlp_check::Malformed(reason)) => {
                    sender.log(Event::MalformedOtlp {
                        path,
                        encoding: encoding.as_str(),
                    });
                    return (StatusCode::BAD_REQUEST, reason).into_response();
                }
            };
            // What the record says about this request, for admission's record headers. A compact
            // batch is measured as what the sender sent, `observations` in `compact`, though it
            // is queued as OTLP logs; its record count is the codec's, which the check's count of
            // the rebuilt log records equals.
            let measures = Measures {
                plain_bytes,
                wire_bytes: byte_count,
                record_count: batch_records.or(checked_records),
                signal: if observation_batch {
                    observations::MEASURED_SIGNAL
                } else {
                    signal.as_str()
                },
                encoding: if observation_batch {
                    observations::TOTALS_ENCODING
                } else {
                    encoding.as_str()
                },
            };
            Some((queue::topic(signal, encoding), measures))
        }
        // Forwarded to the collector: no record, so nothing for a record's headers.
        None => None,
    };

    // One line per request at DEBUG; the INFO record is the `Telemetry totals` line.
    sender.log(Event::Ingesting {
        path: uri.path(),
        body_bytes: byte_count,
        decoded_bytes: body.len(),
    });
    // The router and the content-type check let only the three signals and two encodings
    // through. An Observation batch counts under its own path, with the rebuilt size as decoded.
    let counted = if observation_batch {
        Some((observations::BATCHES_PATH, observations::TOTALS_ENCODING))
    } else {
        Signal::from_path(path)
            .zip(Encoding::from_content_type(content_type))
            .map(|(signal, encoding)| (signal.path(), encoding.as_str()))
    };
    if let Some((path, encoding)) = counted {
        state.count_received(&sender, path, encoding, byte_count, body.len());
    }
    #[cfg(feature = "bench")]
    bench::decoded(body.len());

    let response = match state.sink.otlp_queue() {
        Some(queue) => {
            let (topic, measures) = queue_target.expect("set for the queue sink above");
            let record_headers = sender.record_headers(&measures);
            #[cfg(feature = "bench")]
            let produce_started = std::time::Instant::now();
            let sent = queue.send(&topic, &record_headers, &body).await;
            #[cfg(feature = "bench")]
            bench::stage(bench::Stage::Produce, produce_started);
            match sent {
                Ok(()) => {
                    sender.log(Event::Queued { topic: &topic });
                    otlp_response::full_success(path, &content_type_header)
                }
                Err(QueueError::TooLarge) => {
                    sender.log(Event::RecordTooLarge {
                        topic: &topic,
                        decoded_bytes: body.len(),
                    });
                    (StatusCode::PAYLOAD_TOO_LARGE, "Request body is too large").into_response()
                }
                Err(QueueError::Unavailable(e)) => {
                    #[cfg(feature = "bench")]
                    bench::refused(bench::Refusal::QueueUnavailable);
                    sender.log(Event::QueueFailed {
                        topic: &topic,
                        error: &e,
                    });
                    service_unavailable("Telemetry queue unavailable; retry")
                }
            }
        }
        None => {
            let (http_client, collector_url) = state
                .sink
                .collector()
                .expect("a sink without an OTLP queue forwards to the collector");
            forward_to_collector(
                http_client,
                collector_url,
                path,
                &content_type_header,
                &sender,
                body,
                state.sink.passes_on_refusals(),
            )
            .await
        }
    };
    if response.status() == StatusCode::OK {
        if let Some((path, encoding)) = counted {
            state.count_accepted(&sender, path, encoding);
        }
    }
    response
}

/// An all-native Observation batch (`SOC2`), authenticated and with gzip undone: check its
/// frames and limits without definitions, and queue the bytes exactly as they are, with their
/// metering as the record's headers, for the Observation consumer. `202` once the queue has
/// acknowledged the record. The caller has already given back the gzip permit that bounded
/// gunzip.
pub async fn accept_native_batch<A: Admission>(
    state: &Ingest<A>,
    sender: &A::Admitted,
    body_bytes: u64,
    batch: Bytes,
) -> Response {
    let path = observations::BATCHES_PATH;
    let encoding = native_batches::TOTALS_ENCODING;
    #[cfg(feature = "bench")]
    let check_started = std::time::Instant::now();
    // Framing costs about 5 µs per 1,000 ordinary records and a crafted header at most about
    // 0.14 ms (`native_batches::INLINE_CHECK_MAX_BYTES`). Small batches are checked inline,
    // larger ones on the blocking pool, a margin so no batch can stall a worker.
    let inline = batch.len() <= native_batches::INLINE_CHECK_MAX_BYTES
        || batch.len() > struct_observation_codec::MAX_BATCH_BYTES;
    let checked = if inline {
        native_batches::check(&batch)
    } else {
        // The task owns a permit until it ends, so senders that hang up cannot pile up checks.
        let Ok(permit) = state.native_check_permits.clone().try_acquire_owned() else {
            return state.native_waiting.answer(native_batches::Wait::CheckBusy);
        };
        let owned = batch.clone();
        let gate = state.native_check_gate.clone();
        match tokio::task::spawn_blocking(move || {
            if let Some(gate) = gate {
                gate.wait();
            }
            let checked = native_batches::check(&owned);
            drop(permit);
            checked
        })
        .await
        {
            Ok(checked) => checked,
            // Not the sender's fault: retryable, so the SDK does not abandon the batch for good.
            Err(e) => {
                sender.log(Event::BatchCheckFailed {
                    error: &e.to_string(),
                });
                return service_unavailable("Batch check failed; retry");
            }
        }
    };
    #[cfg(feature = "bench")]
    bench::stage(
        if inline {
            bench::Stage::CheckInline
        } else {
            bench::Stage::CheckBlocking
        },
        check_started,
    );
    let native_batches::Checked { records, seed } = match checked {
        Ok(checked) => checked,
        Err(refusal) => {
            sender.log(Event::BatchRefused {
                reason: refusal.reason(),
                detail: &refusal.detail(),
                decoded_bytes: batch.len(),
            });
            return refusal.into_response();
        }
    };
    // Only a sink with a queue for these batches has a consumer to read them. The collector sink
    // alone is the rollback path for OTLP; a batch there waits for the queue, as for a queue
    // outage.
    let Some(queue) = state.sink.batch_queue() else {
        // Counted, not logged per request: on a rollback every batch and retry lands here.
        return state.native_waiting.answer(native_batches::Wait::NoQueue);
    };
    if !state
        .native_topic_ready
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return state
            .native_waiting
            .answer(native_batches::Wait::TopicUnavailable);
    }
    sender.log(Event::IngestingBatch {
        path,
        body_bytes,
        decoded_bytes: batch.len(),
        records,
    });
    state.count_received(sender, path, encoding, body_bytes, batch.len());
    #[cfg(feature = "bench")]
    bench::decoded(batch.len());
    // Measured as what the sender sent, as a compact batch is: the batch with gzip undone, which
    // is also exactly what is queued, its records as the framing check counted them, under its
    // own encoding. The OTLP the Observation consumer later rebuilds from it is not measured.
    let measures = Measures {
        plain_bytes: batch.len() as u64,
        wire_bytes: body_bytes,
        record_count: Some(records as u64),
        signal: observations::MEASURED_SIGNAL,
        encoding,
    };
    let record_headers = sender.record_headers(&measures);
    #[cfg(feature = "bench")]
    let produce_started = std::time::Instant::now();
    // Keyed by its seed: a batch sent again goes to the partition, and so the consumer, that
    // read it first, which recognises it.
    let sent = queue
        .send_keyed(native_batches::TOPIC, &seed, &record_headers, &batch)
        .await;
    #[cfg(feature = "bench")]
    bench::stage(bench::Stage::Produce, produce_started);
    match sent {
        Ok(()) => {
            sender.log(Event::Queued {
                topic: native_batches::TOPIC,
            });
            state.count_accepted(sender, path, encoding);
            native_batches::accepted()
        }
        // The topic takes 2 MiB and a batch is at most 1 MiB, so only a topic set up wrongly
        // refuses one for its size. That is Struct's fault, not the sender's: answer it as an
        // outage, so the SDK retries rather than abandoning the batch for good.
        Err(QueueError::TooLarge) => {
            sender.log(Event::BatchTooLargeForQueue {
                topic: native_batches::TOPIC,
                decoded_bytes: batch.len(),
            });
            service_unavailable("Telemetry queue refused the batch's size; retry")
        }
        Err(QueueError::Unavailable(e)) => {
            #[cfg(feature = "bench")]
            bench::refused(bench::Refusal::QueueUnavailable);
            sender.log(Event::QueueFailed {
                topic: native_batches::TOPIC,
                error: &e,
            });
            service_unavailable("Telemetry queue unavailable; retry")
        }
    }
}
