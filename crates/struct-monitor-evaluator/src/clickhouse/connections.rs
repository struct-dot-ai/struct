//! The reader matches clickhouse-connect's pool settings of `connector_limit=12`,
//! `connector_limit_per_host=12` and `connect_timeout=10`. These correspond to aiohttp's
//! `TCPConnector(limit=12, limit_per_host=12)` and `ClientTimeout(connect=10)`.
//!
//! At most [`CONNECTOR_LIMIT`] requests have a connection at once, from the moment a request is given one
//! until its answer has been read or it failed. A request that finds none free waits in line, until the
//! connect deadline aiohttp's `connect` sets: `ceil_timeout(10, ceil_threshold=5)`, so the wait ends on the
//! first whole second of the reader's clock at least 10 s away (10 to 11 s). Past it the read fails as
//! clickhouse-connect raises aiohttp's `ConnectionTimeoutError` (`OperationalError("Network Error:
//! Connection timeout to host <the request's URL>")`, never retried: [`super::failure::connection_timeout_text`]).
//!
//! The line is aiohttp's (`_wait_for_available_connection`, `_release_waiter`): a connection given back wakes
//! the request first in line, which takes one only if one is still free when it runs; a request arriving
//! meanwhile takes a free one without waiting, and the woken request then waits again at the head of the
//! line, under its first deadline. A request looks for a free connection and, finding none, takes its
//! place in line (or back at its head) in one step under the lock, as asyncio runs the two without a
//! pause, so a connection given back is never missed. A woken request that leaves without the connection
//! (its deadline came at the same moment, or its check's budget ended) wakes the next, as asyncio's order
//! gives it: a timer that falls due cancels its request before a connection given back at that moment
//! wakes it.
//!
//! aiohttp's deadline also bounds making a new connection (DNS, TCP and TLS) once one is free; here that is
//! reqwest's own connect timeout, 10 s from when it starts.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::Instant;

/// `_CONNECTOR_LIMIT`: clickhouse-connect's `connector_limit` and `connector_limit_per_host`.
pub const CONNECTOR_LIMIT: usize = 12;
/// aiohttp's `ClientTimeout.ceil_threshold`: a timeout longer than this ends on a whole second.
pub const CEIL_THRESHOLD_SECONDS: f64 = 5.0;

/// The reader's connections; clone the `Arc` to share them.
pub struct Connections {
    limit: usize,
    timeout_seconds: f64,
    /// The clock whose whole seconds a deadline is rounded up to (asyncio's loop clock for Python).
    origin: Instant,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    in_use: usize,
    /// Requests waiting for a connection, first in line first: each one's number and its wake-up, which
    /// carries the moment it was sent.
    waiting: VecDeque<(u64, oneshot::Sender<Instant>)>,
    next: u64,
}

/// A connection in use; given back when dropped.
pub struct Connection {
    connections: Arc<Connections>,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection").finish_non_exhaustive()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.connections.release();
    }
}

/// No connection came before the connect deadline (aiohttp's `ConnectionTimeoutError`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectTimedOut;

/// A request's place in line: leaving it, the request gives up its place, or, when it was woken and
/// leaves without the connection, wakes the next one.
struct Waiting<'a> {
    connections: &'a Connections,
    number: u64,
    /// It took a connection, or goes back into line: nothing to hand on.
    settled: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut state = self.connections.state();
        match state.waiting.iter().position(|(n, _)| *n == self.number) {
            Some(position) => {
                state.waiting.remove(position);
            }
            None => self.connections.wake_next(&mut state, Instant::now()),
        }
    }
}

impl Connections {
    /// `limit` connections, each request waiting at most `timeout_seconds` (rounded as aiohttp rounds it)
    /// for one, on a clock starting now.
    pub fn new(limit: usize, timeout_seconds: f64) -> Arc<Connections> {
        Connections::with_origin(limit, timeout_seconds, Instant::now())
    }

    /// The same on a clock whose zero is `origin`.
    pub fn with_origin(limit: usize, timeout_seconds: f64, origin: Instant) -> Arc<Connections> {
        Arc::new(Connections {
            limit: limit.max(1),
            timeout_seconds: if timeout_seconds.is_finite() {
                timeout_seconds.max(0.0)
            } else {
                0.0
            },
            origin,
            state: Mutex::new(State::default()),
        })
    }

    /// The Python reader's: 12 connections, a 10 s connect deadline.
    pub fn python_defaults() -> Arc<Connections> {
        Connections::new(CONNECTOR_LIMIT, super::CONNECT_TIMEOUT_SECONDS as f64)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Connections in use now.
    pub fn in_use(&self) -> usize {
        self.state().in_use
    }

    /// Requests waiting for one.
    pub fn waiting(&self) -> usize {
        self.state().waiting.len()
    }

    /// aiohttp's `ceil_timeout(timeout, ceil_threshold)` from `now`: `now + timeout`, rounded up to a whole
    /// second of the clock when the timeout is past the threshold.
    pub fn deadline(&self, now: Instant) -> Instant {
        let since = now.saturating_duration_since(self.origin).as_secs_f64();
        let mut when = since + self.timeout_seconds;
        if self.timeout_seconds > CEIL_THRESHOLD_SECONDS {
            when = when.ceil();
        }
        self.origin + Duration::try_from_secs_f64(when).unwrap_or(Duration::MAX)
    }

    /// A connection: at once while one is free, else the first given back before the deadline.
    pub async fn acquire(self: &Arc<Self>) -> Result<Connection, ConnectTimedOut> {
        // Set by the first look that finds none free.
        let mut connect_deadline: Option<Instant> = None;
        let mut first_in_line = false;
        loop {
            let (sender, receiver) = oneshot::channel();
            // The look for a free connection and, failing it, the place in line are one step under the
            // lock, as on asyncio's loop (`connect`'s `_available_connections` and the waiter
            // `_wait_for_available_connection` registers, with nothing awaited between): a connection
            // given back between the two would find nobody to wake.
            let (number, deadline) = {
                let mut state = self.state();
                if state.in_use < self.limit {
                    state.in_use += 1;
                    drop(state);
                    return Ok(self.connection());
                }
                let deadline =
                    *connect_deadline.get_or_insert_with(|| self.deadline(Instant::now()));
                let number = state.next;
                state.next += 1;
                if first_in_line {
                    state.waiting.push_front((number, sender));
                } else {
                    state.waiting.push_back((number, sender));
                }
                (number, deadline)
            };
            let mut waiting = Waiting {
                connections: self,
                number,
                settled: false,
            };
            let woken_at = match tokio::time::timeout_at(deadline, receiver).await {
                Err(_) => return Err(ConnectTimedOut),
                Ok(Ok(at)) => at,
                // Never sent and never dropped while this request waits; read as woken now.
                Ok(Err(_)) => Instant::now(),
            };
            if woken_at >= deadline {
                // The deadline fell due when the connection was given back: it wins (and the waiting place,
                // dropped, wakes the next request).
                return Err(ConnectTimedOut);
            }
            // Woken: look again. A request that arrived meanwhile may have taken it; then this one waits
            // again, first in line, under the same deadline.
            waiting.settled = true;
            first_in_line = true;
        }
    }

    fn connection(self: &Arc<Self>) -> Connection {
        Connection {
            connections: Arc::clone(self),
        }
    }

    fn release(&self) {
        let mut state = self.state();
        state.in_use = state.in_use.saturating_sub(1);
        self.wake_next(&mut state, Instant::now());
    }

    /// `_release_waiter`: while a connection is free, wake the first request still waiting.
    fn wake_next(&self, state: &mut State, now: Instant) {
        if state.in_use >= self.limit {
            return;
        }
        while let Some((_, sender)) = state.waiting.pop_front() {
            if sender.send(now).is_ok() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn later(origin: Instant, seconds: f64) -> Instant {
        origin + Duration::from_secs_f64(seconds)
    }

    #[tokio::test(start_paused = true)]
    async fn twelve_requests_have_connections_and_the_next_waits_to_a_whole_second_10_to_11_s_away()
    {
        let origin = Instant::now();
        let connections = Connections::with_origin(CONNECTOR_LIMIT, 10.0, origin);
        let held: Vec<Connection> =
            futures::future::join_all((0..CONNECTOR_LIMIT).map(|_| connections.acquire()))
                .await
                .into_iter()
                .map(Result::unwrap)
                .collect();
        assert_eq!(connections.in_use(), 12);
        tokio::time::sleep_until(later(origin, 0.3)).await;
        assert_eq!(connections.acquire().await.unwrap_err(), ConnectTimedOut);
        // ceil(0.3 + 10): 10.7 s of waiting, not 10.
        assert_eq!(Instant::now(), later(origin, 11.0));
        assert_eq!(connections.waiting(), 0);
        // Exactly on a whole second, the deadline is 10 s away.
        assert_eq!(
            connections.deadline(later(origin, 16.0)),
            later(origin, 26.0)
        );
        drop(held);
        assert_eq!(connections.in_use(), 0);
        // A free connection is taken without a deadline.
        let one = connections.acquire().await.unwrap();
        assert_eq!(Instant::now(), later(origin, 11.0));
        drop(one);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_given_back_wakes_the_first_in_line_and_a_request_arriving_meanwhile_takes_it(
    ) {
        let origin = Instant::now();
        let connections = Connections::with_origin(1, 10.0, origin);
        let held = connections.acquire().await.unwrap();
        let first = tokio::spawn({
            let connections = Arc::clone(&connections);
            async move { connections.acquire().await.map(|c| (Instant::now(), c)) }
        });
        tokio::task::yield_now().await;
        let second = tokio::spawn({
            let connections = Arc::clone(&connections);
            async move { connections.acquire().await.map(|c| (Instant::now(), c)) }
        });
        tokio::task::yield_now().await;
        assert_eq!(connections.waiting(), 2);
        tokio::time::sleep_until(later(origin, 2.0)).await;
        // Given back, then asked for again before the woken request runs: the asker takes it (aiohttp's
        // `_available_connections` before any wait), and the woken one waits again, still first in line.
        drop(held);
        let barged = connections.acquire().await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(connections.waiting(), 2);
        tokio::time::sleep_until(later(origin, 3.0)).await;
        drop(barged);
        let (when, from_first) = first.await.unwrap().unwrap();
        assert_eq!(when, later(origin, 3.0));
        drop(from_first);
        let (when, from_second) = second.await.unwrap().unwrap();
        assert_eq!(when, later(origin, 3.0));
        drop(from_second);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_whose_deadline_falls_due_as_a_connection_comes_back_gives_up_and_the_next_gets_it(
    ) {
        let origin = Instant::now();
        let connections = Connections::with_origin(1, 10.0, origin);
        let held = connections.acquire().await.unwrap();
        tokio::time::sleep_until(later(origin, 0.5)).await;
        // Deadline 11 s.
        let first = tokio::spawn({
            let connections = Arc::clone(&connections);
            async move { connections.acquire().await.map(drop) }
        });
        tokio::task::yield_now().await;
        tokio::time::sleep_until(later(origin, 4.5)).await;
        // Deadline 15 s.
        let second = tokio::spawn({
            let connections = Arc::clone(&connections);
            async move { connections.acquire().await.map(|_| Instant::now()) }
        });
        tokio::task::yield_now().await;
        // Given back at 11 s, the first request's deadline: as in asyncio, its timer comes first.
        tokio::time::sleep_until(later(origin, 11.0)).await;
        drop(held);
        assert_eq!(first.await.unwrap(), Err(ConnectTimedOut));
        assert_eq!(second.await.unwrap().unwrap(), later(origin, 11.0));
    }

    /// Polls `future` once, with a waker that does nothing: the stress test below polls again itself.
    fn poll_now<F: std::future::Future>(
        future: std::pin::Pin<&mut F>,
    ) -> std::task::Poll<F::Output> {
        future.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    }

    /// Spins until `ready`, yielding now and then so that one free CPU still makes progress.
    fn spin_until(ready: impl Fn() -> bool) {
        let mut spins = 0u32;
        while !ready() {
            spins = spins.wrapping_add(1);
            if spins.is_multiple_of(256) {
                std::thread::yield_now();
            } else {
                std::hint::spin_loop();
            }
        }
    }

    /// Busy for about `nanos` ns.
    fn pause(nanos: u64) {
        let until = std::time::Instant::now() + Duration::from_nanos(nanos);
        while std::time::Instant::now() < until {
            std::hint::spin_loop();
        }
    }

    /// A connection given back while a request finds none free and joins the line, or while a woken
    /// request finds that a newcomer took it and goes back to the head of the line, reaches that request:
    /// it has the connection as soon as it is free, with no other give-back and long before its deadline.
    /// Two threads against a multi-threaded runtime, many rounds: the asker polls its request without
    /// pause, and the giver gives the only connection back a few nanoseconds later each round, sweeping
    /// the asker's steps. Needs two free CPUs to find a missed give-back (on one it passes either way).
    #[test]
    fn a_connection_given_back_as_a_request_joins_the_line_is_never_missed() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::task::Poll;

        const ROUNDS: u64 = 20_000;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_time()
            .build()
            .unwrap();
        // One connection, and a deadline no round reaches.
        let connections = Connections::new(1, 5.0);
        // Each round's steps, counted on from the last round's: the giver holds the connection (1) and has
        // given it back (2); the asker is in line (1, the requeue rounds) and has finished (3, the next
        // round's 0). Each side waits for the other to reach a step, never for an exact one.
        let giver = AtomicU64::new(0);
        let asker = AtomicU64::new(0);
        // Either side stops both when it finds something wrong.
        let stop = AtomicBool::new(false);
        let stopped = || stop.load(Ordering::Acquire);
        let (given, asked) = std::thread::scope(|scope| {
            let giving = scope.spawn(|| -> Option<String> {
                let _runtime = runtime.enter();
                for round in 0..ROUNDS {
                    let base = round * 3;
                    spin_until(|| stopped() || asker.load(Ordering::Acquire) >= base);
                    if stopped() {
                        return None;
                    }
                    let Poll::Ready(Ok(held)) = poll_now(std::pin::pin!(connections.acquire()))
                    else {
                        stop.store(true, Ordering::Release);
                        return Some(format!("round {round}: the connection was not free"));
                    };
                    giver.store(base + 1, Ordering::Release);
                    let delay = (round / 2 % 61) * 10;
                    if round % 2 == 0 {
                        // Given back while the asker looks for a free one and joins the line.
                        pause(delay);
                        drop(held);
                    } else {
                        // Given back once the asker is in line, taken by a newcomer before the woken asker
                        // looks again, and given back while the asker returns to the head of the line.
                        spin_until(|| stopped() || asker.load(Ordering::Acquire) > base);
                        drop(held);
                        let mut newcomer = std::pin::pin!(connections.acquire());
                        if let Poll::Ready(Ok(taken)) = poll_now(newcomer.as_mut()) {
                            pause(delay);
                            drop(taken);
                        }
                    }
                    giver.store(base + 2, Ordering::Release);
                }
                None
            });
            let asked = (|| -> Result<[Vec<u64>; 2], String> {
                let _runtime = runtime.enter();
                // The rounds whose request was still in line with the connection free: joining the line,
                // and going back to its head.
                let mut missed: [Vec<u64>; 2] = [Vec::new(), Vec::new()];
                for round in 0..ROUNDS {
                    let base = round * 3;
                    spin_until(|| stopped() || giver.load(Ordering::Acquire) > base);
                    if stopped() {
                        break;
                    }
                    {
                        let mut asking = std::pin::pin!(connections.acquire());
                        let mut asked = poll_now(asking.as_mut());
                        if round % 2 == 1 {
                            if asked.is_ready() {
                                stop.store(true, Ordering::Release);
                                return Err(format!("round {round}: a held connection was taken"));
                            }
                            asker.store(base + 1, Ordering::Release);
                        }
                        let mut polls = 0u32;
                        while asked.is_pending() && giver.load(Ordering::Acquire) < base + 2 {
                            polls = polls.wrapping_add(1);
                            if polls.is_multiple_of(256) {
                                std::thread::yield_now();
                            }
                            asked = poll_now(asking.as_mut());
                        }
                        // The giver is done and the connection free: one more look must find it.
                        if asked.is_pending() {
                            asked = poll_now(asking.as_mut());
                        }
                        match asked {
                            Poll::Ready(Ok(connection)) => drop(connection),
                            Poll::Ready(Err(timed_out)) => {
                                stop.store(true, Ordering::Release);
                                return Err(format!("round {round}: {timed_out:?}"));
                            }
                            // Left in line with nothing to wake it before its deadline (dropped here, it
                            // leaves the line).
                            Poll::Pending => missed[(round % 2) as usize].push(round),
                        }
                    }
                    asker.store(base + 3, Ordering::Release);
                }
                Ok(missed)
            })();
            (giving.join().unwrap(), asked)
        });
        assert_eq!(given, None);
        let [joining, requeued] = asked.unwrap();
        assert!(
            joining.is_empty() && requeued.is_empty(),
            "a connection given back never reached the request in line: in {} of {} rounds as it joined the \
             line (first {:?}) and in {} of {} as it went back to its head (first {:?})",
            joining.len(),
            ROUNDS / 2,
            joining.first(),
            requeued.len(),
            ROUNDS / 2,
            requeued.first()
        );
        assert_eq!(connections.in_use(), 0);
        assert_eq!(connections.waiting(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_cancelled_while_it_waits_leaves_the_line() {
        let connections = Connections::with_origin(1, 10.0, Instant::now());
        let held = connections.acquire().await.unwrap();
        let cancelled = tokio::spawn({
            let connections = Arc::clone(&connections);
            async move { connections.acquire().await.map(drop) }
        });
        let next = tokio::spawn({
            let connections = Arc::clone(&connections);
            async move { connections.acquire().await.map(drop) }
        });
        tokio::task::yield_now().await;
        assert_eq!(connections.waiting(), 2);
        cancelled.abort();
        let _ = cancelled.await;
        assert_eq!(connections.waiting(), 1);
        drop(held);
        assert_eq!(next.await.unwrap(), Ok(()));
        assert_eq!(connections.in_use(), 0);
    }
}
