//! An `asyncio.Event`: set, cleared, waited for. The loops' wake-ups, the first claim round, a
//! check's cancellation and its end are all events, as they are in the Python process.

use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Notify;

#[derive(Debug, Default)]
pub struct Event {
    flag: AtomicBool,
    notify: Notify,
}

impl Event {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the flag and wake every waiter.
    pub fn set(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn clear(&self) {
        self.flag.store(false, Ordering::SeqCst);
    }

    pub fn is_set(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Wait until the flag is set (at once when it already is).
    pub async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Registered before the flag is read, so a `set` between the two is not missed.
            notified.as_mut().enable();
            if self.is_set() {
                return;
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[tokio::test]
    async fn a_set_event_wakes_its_waiters_and_stays_set_until_cleared() {
        let event = Arc::new(Event::new());
        let waiter = tokio::spawn({
            let event = event.clone();
            async move { event.wait().await }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        event.set();
        assert!(waiter.await.is_ok());
        event.wait().await; // already set: returns at once
        event.clear();
        assert!(!event.is_set());
    }
}
