//! Structured logs: one JSON object per line on stdout.
//!
//! The library only emits events; the binary installs the writer, once, with [`init`]. Every
//! request writes one `struct_api::request` event (method, route template, status, duration, request
//! id, the kind and id of the key that called, and `via`: `mcp` for an MCP tool's call, else `-`)
//! and every change to keys, monitors and notification groups one `struct_api::audit` event (with
//! its `channel`, `api` or `mcp`, where a route has it). Neither ever holds a key, a query string or
//! a request body.

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

/// How log lines are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// One JSON object per line: for log collectors.
    Json,
    /// Text for a person at a terminal.
    Text,
}

/// Install the log writer, filtered by `RUST_LOG` (default `info`). Does nothing if one is set.
pub fn init(format: Format) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let registry = tracing_subscriber::registry().with(filter);
    let _ = match format {
        Format::Json => registry
            .with(
                tracing_subscriber::fmt::layer()
                    .json()
                    .flatten_event(true)
                    .with_current_span(false),
            )
            .try_init(),
        Format::Text => registry.with(tracing_subscriber::fmt::layer()).try_init(),
    };
}

/// Run `work` on a blocking thread inside the caller's span and log writer. Tokio carries neither
/// to that thread, so without this what the work logs, and a panic in it, would belong to no request.
pub fn spawn_blocking_in_span<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    let span = tracing::Span::current();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    tokio::task::spawn_blocking(move || {
        tracing::dispatcher::with_default(&dispatch, || span.in_scope(work))
    })
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn blocking_work_runs_inside_the_callers_span_and_log_writer() {
        let _writer = tracing::subscriber::set_default(tracing_subscriber::registry());
        let span = tracing::info_span!("request");
        assert!(span.id().is_some());
        let inside = span
            .in_scope(|| super::spawn_blocking_in_span(|| tracing::Span::current().id()))
            .await
            .unwrap();
        assert_eq!(inside, span.id());
        // Outside any span, the work is in none.
        let outside = super::spawn_blocking_in_span(|| tracing::Span::current().id())
            .await
            .unwrap();
        assert_eq!(outside, None);
    }
}
