//! Claims in flight. A loop that stops claiming must not call itself drained while a claim it already
//! sent can still return work: each claim holds a [`Claiming`] from before it is sent until what it
//! returned has been started or handed back, and the drain waits until none is held before it looks
//! at what is running. A claim that returns once shutdown has begun hands its rows back instead of
//! starting them.

use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Notify;

use crate::clock::seconds;

#[derive(Debug, Default)]
pub struct InFlight {
    count: AtomicUsize,
    settled: Notify,
}

/// One claim in flight; dropping it ends it.
#[derive(Debug)]
pub struct Claiming<'a>(&'a InFlight);

impl InFlight {
    pub fn new() -> Self {
        Self::default()
    }

    /// A claim starts: held until its rows are started or handed back.
    pub fn begin(&self) -> Claiming<'_> {
        self.count.fetch_add(1, Ordering::SeqCst);
        Claiming(self)
    }

    /// Claims in flight now.
    pub fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    /// Until no claim is in flight, at most `bound` seconds (real time, as the drain's other waits).
    pub async fn settled(&self, bound: f64) {
        let wait = async {
            loop {
                let notified = self.settled.notified();
                tokio::pin!(notified);
                // Registered before the count is read, so a claim ending between the two is seen.
                notified.as_mut().enable();
                if self.count() == 0 {
                    return;
                }
                notified.await;
            }
        };
        let _ = tokio::time::timeout(seconds(bound), wait).await;
    }
}

impl Drop for Claiming<'_> {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.settled.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_drain_waits_for_claims_in_flight_and_no_longer_than_its_bound() {
        let claims = std::sync::Arc::new(InFlight::new());
        claims.settled(5.0).await; // none in flight: at once
        let claiming = claims.begin();
        let waiter = tokio::spawn({
            let claims = claims.clone();
            async move { claims.settled(5.0).await }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        drop(claiming);
        waiter.await.unwrap();
        let _held = claims.begin();
        let started = tokio::time::Instant::now();
        claims.settled(5.0).await;
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(5));
    }
}
