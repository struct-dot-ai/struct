//! JSON logs on stdout through a lossy background writer, for the binaries that link this crate:
//! logging never blocks the thread that logs or the exit.

use std::time::Duration;

use tracing_appender::non_blocking::{ErrorCounter, NonBlocking, NonBlockingBuilder, WorkerGuard};

/// Log lines the background writer holds while stdout is slow, about 4 MiB. Past it, new lines
/// are dropped and counted instead of blocking the thread that logs.
pub const LOG_BUFFER_LINES: usize = 16_384;
/// At exit, how long the log writer gets to write the lines it still holds. If stdout is stalled
/// the process exits without them rather than wait (`LogGuard`).
pub const LOG_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// JSON logs on stdout, written by a background thread that holds up to `LOG_BUFFER_LINES`.
/// When stdout cannot keep up (its reader stalled), new lines are dropped and counted rather than
/// blocking the request thread that logs. Keep the guard until the process ends.
pub fn init_logging(default_filter: &str) -> (LogGuard, ErrorCounter) {
    let (writer, guard) = log_writer(std::io::stdout(), LOG_BUFFER_LINES);
    let dropped_lines = writer.error_counter();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| default_filter.into()),
        )
        .with_writer(writer)
        .json()
        .init();
    (LogGuard(Some(guard)), dropped_lines)
}

/// Keeps the log writer running; when dropped, gives it at most `LOG_FLUSH_TIMEOUT` to write what
/// it holds. tracing-appender's own guard can block in its drop: when its shutdown message does
/// not fit in a full buffer it prints an error to stdout, which blocks while stdout is stalled.
/// So the guard is dropped on a thread of its own, and the process does not wait past the limit.
pub struct LogGuard(pub Option<WorkerGuard>);

impl Drop for LogGuard {
    fn drop(&mut self) {
        if let Some(guard) = self.0.take() {
            drop_within(guard, LOG_FLUSH_TIMEOUT);
        }
    }
}

/// Drops `value` on a new thread and waits at most `limit` for that drop; true if it finished.
/// The thread is never joined, so a drop that blocks cannot hold up the caller. If the thread
/// cannot start, `value` is leaked rather than dropped here.
pub fn drop_within<T: Send + 'static>(value: T, limit: Duration) -> bool {
    let value = std::mem::ManuallyDrop::new(value);
    let (done, finished) = std::sync::mpsc::sync_channel(1);
    let started = std::thread::Builder::new()
        .name("struct-ingest-log-stop".into())
        .spawn(move || {
            drop(std::mem::ManuallyDrop::into_inner(value));
            let _ = done.send(());
        });
    started.is_ok() && finished.recv_timeout(limit).is_ok()
}

/// A writer that hands each line to a background thread writing `out`, holding at most `lines`;
/// a line that does not fit is dropped and counted (`lossy`), never waited for.
pub fn log_writer<W: std::io::Write + Send + 'static>(
    out: W,
    lines: usize,
) -> (NonBlocking, WorkerGuard) {
    NonBlockingBuilder::default()
        .lossy(true)
        .buffered_lines_limit(lines)
        .thread_name("struct-ingest-log")
        .finish(out)
}
