//! Process resources for a check, including clocks, sleep, randomness, IDs, write slots, read
//! routing and dependency backoff.

use std::future::Future;

use struct_ql::scope::ReadScope;
use struct_ql::Timestamp;

/// One write attempt holds a [`WriteSlot`] from the time [`Host::write_slot`] resolves until the
/// slot drops. Dropping it releases the semaphore permit and clears the lease's `writing` flag on
/// success, guard contention, failure or cancellation.
#[must_use = "the write phase ends when its slot is dropped"]
#[derive(Default)]
pub struct WriteSlot {
    held: Option<Box<dyn Send>>,
}

impl WriteSlot {
    /// A slot that bounds nothing: today's pipeline's `write_slot()` (`contextlib.nullcontext()`).
    pub fn unbounded() -> WriteSlot {
        WriteSlot { held: None }
    }

    /// A slot holding `held` until the write phase's try ends; `held`'s drop ends it.
    pub fn holding(held: impl Send + 'static) -> WriteSlot {
        WriteSlot {
            held: Some(Box::new(held)),
        }
    }
}

impl std::fmt::Debug for WriteSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteSlot")
            .field("bounded", &self.held.is_some())
            .finish()
    }
}

/// The evaluator's clocks and the rest of its runtime, as one check sees them.
pub trait Host: Send + Sync {
    /// `Clock.now()`: the evaluator's clock (completion times, silences, the horizon).
    fn now(&self) -> Timestamp;

    /// Clock used to evaluate silences on retries.
    fn retry_now(&self) -> Timestamp {
        self.now()
    }

    /// Wall clock for a firing's `created_at` and `updated_at` on insert and its `updated_at` on
    /// close.
    fn wall_now(&self) -> Timestamp {
        self.now()
    }

    /// `Clock.monotonic()`, in seconds: budgets are measured on it.
    fn monotonic(&self) -> f64;

    /// `Clock.sleep(seconds)`.
    fn sleep(&self, seconds: f64) -> impl Future<Output = ()> + Send;

    /// `random.random()`: a number in `[0, 1)` for the backoff's jitter.
    fn random(&self) -> f64;

    /// `str(uuid.uuid4())`: a fresh id for a firing, a delivery row or an evaluation.
    fn new_uuid(&self) -> String;

    /// Members of `IN catalog('<name>')` in timeline order. Look up
    /// [`crate::named_sets::NamedSetTimeline::members_on`] for the current UTC date from
    /// `self.wall_now()`. An unavailable set or a date outside the timeline returns `None`, the
    /// default. The check then refuses the condition before issuing the condition query.
    fn named_set(&self, name: &str, owner_str: &str) -> Option<Vec<String>> {
        let _ = (name, owner_str);
        None
    }

    /// Acquire a slot for one write attempt after the query and second lifecycle read, before
    /// requesting the write guard. Hold it until the
    /// guard's transaction has ended (the last write-back included) or the try failed (a busy guard,
    /// the switch moved, a fence refusal, a database error). A busy guard's 0.25 s wait runs between
    /// two tries, outside both; the write-back budget counts from the first try's start. The
    /// evaluator waits here for one of its `write_back_limit` places and marks the check's lease
    /// `writing` while it holds one, so its local deadline doesn't cancel a check that is writing.
    /// The default implementation imposes no limit.
    fn write_slot(&self) -> impl Future<Output = WriteSlot> + Send {
        std::future::ready(WriteSlot::unbounded())
    }

    /// In the library root, `None` keeps the shared tables with `owner_str` as the share.
    /// In the standalone root, only save-time validation asks for a scope, once before binding.
    /// The API host reports its telemetry reader's scope, or `None` to skip this check when there
    /// is no reader. An `Installed` binding always reports its own scope without asking the host
    /// it binds. Scheduled checks use the bound scope directly.
    fn read_scope(&self, owner_str: &str) -> Option<ReadScope> {
        let _ = owner_str;
        None
    }

    /// The latest time ([`Host::monotonic`]) until which the check waits, before
    /// it commits a recovery that closes a firing, while that firing's page is unattempted or being sent
    /// ([`crate::store::MonitorStore::page_pending`]). The write phase's try is given up for the wait,
    /// so nothing is held meanwhile; past this time the check commits anyway, after one short read of
    /// a page it never read. The evaluator sets it one renewal interval before the check's
    /// local deadline. The default skips the wait.
    fn page_wait_until(&self) -> Option<f64> {
        None
    }

    /// Where a page the check waited for is, one word for its log line
    /// (`held_by=`). By default what the store tells: `replica:<name>` while a send holds it, else
    /// `queued`; the evaluator also knows its own replica and delivery queue.
    fn page_held_by(&self, pending: &crate::store::PagePending) -> String {
        match &pending.sender {
            Some(replica) => format!("replica:{replica}"),
            None => "queued".to_string(),
        }
    }

    /// Whether this process ends a check's wait for `pending`, in `owner_str`, at
    /// once and lets the check go on: the evaluator does when it is shutting down, and when the
    /// owner has left its delivery list while the page is not being sent. By default never.
    fn page_wait_cut(&self, owner_str: &str, pending: &crate::store::PagePending) -> bool {
        let _ = (owner_str, pending);
        false
    }
}

/// `DependencyBackoff`: 1, 2, 4, 8, then 15 s, each times `0.8 + 0.4 × random`.
#[derive(Clone, Debug, Default)]
pub struct DependencyBackoff {
    failures: usize,
}

const BACKOFF_STEPS: [f64; 5] = [1.0, 2.0, 4.0, 8.0, 15.0];

impl DependencyBackoff {
    pub fn failures(&self) -> usize {
        self.failures
    }

    /// Record a failure; the delay before the next try.
    pub fn failed(&mut self, random: f64) -> f64 {
        let step = BACKOFF_STEPS
            .get(self.failures.min(BACKOFF_STEPS.len() - 1))
            .copied()
            .unwrap_or(15.0);
        self.failures += 1;
        step * (0.8 + 0.4 * random)
    }

    pub fn succeeded(&mut self) {
        self.failures = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host that keeps every default.
    struct Plain;

    impl Host for Plain {
        fn now(&self) -> Timestamp {
            Timestamp::from_unix_micros(0).unwrap()
        }
        fn monotonic(&self) -> f64 {
            0.0
        }
        fn sleep(&self, _seconds: f64) -> impl Future<Output = ()> + Send {
            std::future::ready(())
        }
        fn random(&self) -> f64 {
            0.5
        }
        fn new_uuid(&self) -> String {
            String::new()
        }
    }

    #[test]
    fn a_host_without_write_slots_bounds_no_write_phase() {
        // Today's pipeline's `write_slot()` (`contextlib.nullcontext()`): ready at once, holding nothing.
        let mut slot = std::pin::pin!(Plain.write_slot());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        match slot.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(slot) => {
                assert_eq!(format!("{slot:?}"), "WriteSlot { bounded: false }")
            }
            std::task::Poll::Pending => panic!("the default slot waits"),
        }
        assert_eq!(
            format!("{:?}", WriteSlot::holding(())),
            "WriteSlot { bounded: true }"
        );
    }

    #[test]
    fn the_dependency_backoff_is_1_2_4_8_then_every_15_seconds() {
        let mut backoff = DependencyBackoff::default();
        let delays: Vec<f64> = (0..7).map(|_| backoff.failed(0.5)).collect();
        assert_eq!(delays, vec![1.0, 2.0, 4.0, 8.0, 15.0, 15.0, 15.0]);
        assert_eq!(backoff.failed(0.0), 12.0);
        backoff.succeeded();
        assert_eq!(backoff.failed(1.0), 1.2000000000000002);
    }
}
