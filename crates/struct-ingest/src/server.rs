//! Serving and stopping, for any admission: on SIGTERM stop accepting, drain the requests in
//! progress, flush what the queues hold, and log the stop line, inside the termination grace
//! period.

use std::{future::Future, time::Duration};

use axum::Router;
use tracing::{error, info, warn};

use crate::admission::Admission;
use crate::state::Ingest;
use crate::LOG_TARGET;

/// After SIGTERM, how long the drain waits for open requests before giving up on them. Requests
/// take milliseconds; the slowest the limits allow is about 16 s on the Redpanda sink (a 5 s key
/// lookup, 1 s for room in the producer's buffer, the 10 s default delivery timeout). Requests
/// still open at the deadline end with the process, unanswered, so their senders retry; records
/// they already handed to the producer are still flushed.
pub const DRAIN_DEADLINE: Duration = Duration::from_secs(15);
/// How long the producer then gets to deliver the records it still holds.
pub const FLUSH_TIMEOUT: Duration = Duration::from_secs(10);
/// The termination grace period the drain and flush fit inside: Container Apps' default, which
/// the ingest apps keep (they set no `terminationGracePeriodSeconds`). The platform kills the
/// process when it ends, so the margin covers starting the drain and exiting.
pub const TERMINATION_GRACE: Duration = Duration::from_secs(30);
const _: () =
    assert!(DRAIN_DEADLINE.as_secs() + FLUSH_TIMEOUT.as_secs() + 5 <= TERMINATION_GRACE.as_secs());

/// How a drain ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drain {
    /// Every open connection finished.
    Complete,
    /// The deadline passed with connections still open. They close when the process exits.
    DeadlinePassed,
}

/// Serve `app` until `shutdown` resolves. Then stop accepting connections, close idle ones,
/// and wait at most `deadline` for requests in progress to finish.
pub async fn serve_and_drain(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
    deadline: Duration,
) -> Drain {
    let (draining_tx, draining_rx) = tokio::sync::oneshot::channel();
    let signal = async move {
        shutdown.await;
        let _ = draining_tx.send(());
    };
    let server = std::future::IntoFuture::into_future(
        axum::serve(listener, app).with_graceful_shutdown(signal),
    );
    tokio::pin!(server);
    tokio::select! {
        served = &mut server => {
            served.expect("server failed");
            return Drain::Complete;
        }
        Ok(()) = draining_rx => {}
    }
    match tokio::time::timeout(deadline, server).await {
        Ok(served) => {
            served.expect("server failed");
            Drain::Complete
        }
        Err(_) => Drain::DeadlinePassed,
    }
}

/// After the drain: give the queue `FLUSH_TIMEOUT` to deliver what it still holds, then log
/// the stop line. Together with the drain this stays inside `TERMINATION_GRACE`.
pub async fn stop<A: Admission>(state: &Ingest<A>, drain: Drain) {
    if drain == Drain::DeadlinePassed {
        warn!(
            target: LOG_TARGET,
            deadline_secs = DRAIN_DEADLINE.as_secs(),
            "Drain deadline passed; requests still open end unanswered"
        );
    }
    // A queue the sink writes OTLP or batches to: the Redpanda producer for both, or the
    // in-process queue for batches alone.
    if let Some(queue) = state.sink.batch_queue() {
        let queue = queue.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || queue.flush(FLUSH_TIMEOUT)).await {
            error!(target: LOG_TARGET, error = %e, "Producer flush task failed");
        }
    }
    info!(target: LOG_TARGET, drained = drain == Drain::Complete, "struct-ingest stopped");
}

/// SIGTERM and Ctrl-C. On Unix they are listened for from the moment this is made; on other
/// platforms Ctrl-C is registered when [`Self::received`] is first polled.
///
/// Make it before the line that says ingest listens. A SIGTERM that arrives while no handler
/// exists ends the process at once, by the signal: no drain, no stop line. [`shutdown_signal`]
/// installs its handlers only when it is first polled, which is when the server starts serving,
/// after that line.
pub struct ShutdownSignals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
}

impl ShutdownSignals {
    /// On Unix, installs the handlers now. Call inside the runtime.
    /// On other platforms, Ctrl-C is registered when [`Self::received`] is first polled.
    pub fn listen() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            Self {
                terminate: signal(SignalKind::terminate()).expect("Failed to listen for SIGTERM"),
                interrupt: signal(SignalKind::interrupt()).expect("Failed to listen for Ctrl-C"),
            }
        }
        #[cfg(not(unix))]
        Self {}
    }

    /// Waits for the first of them and says the drain begins. On Unix that includes a signal
    /// received since [`Self::listen`].
    pub async fn received(mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = self.terminate.recv() => {},
            _ = self.interrupt.recv() => {},
        }
        #[cfg(not(unix))]
        {
            let _ = &mut self;
            tokio::signal::ctrl_c()
                .await
                .expect("Failed to listen for Ctrl-C");
        }
        info!(target: LOG_TARGET, "Shutting down: draining in-flight requests");
    }
}

/// [`ShutdownSignals::listen`] and [`ShutdownSignals::received`] in one, for a caller that says
/// nothing before it serves. On every platform the handlers exist only once this is first polled.
pub async fn shutdown_signal() {
    ShutdownSignals::listen().received().await
}
