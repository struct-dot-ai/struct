//! Which partitions of a queue this consumer owns, and the event inserts it has sent for them.
//!
//! A queue can move a partition to another consumer while this one still writes its batches. The
//! consumer it moves to checks each batch it does not remember against the table
//! ([`crate::combine::Combiner::handed_over`]), and finds a batch this one stored there, but only
//! once that insert has ended: an insert still running when the other consumer checks can commit
//! after it, and a resent batch is then stored twice. So when a partition is taken from this
//! consumer, [`Fence::revoke`] refuses every later events insert for its batches and returns only
//! once every insert already sent for them has settled. A queue lets the partition go only then.
//!
//! An insert settles when ClickHouse answers it, or, with no answer, once ClickHouse's clock is
//! past its deadline and ClickHouse no longer holds it ([`crate::combine`]). A consumer that dies
//! cannot wait like this: an insert it sent just before can still commit after its partitions move.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::watch;

/// One consumer's partitions and its events inserts in flight for their batches.
pub struct Fence {
    state: Mutex<State>,
    settled: Condvar,
    /// Counts the revocations, so a batch's processing can end once its partition is taken.
    revoked: watch::Sender<u64>,
}

#[derive(Default)]
struct State {
    /// Each partition this consumer owns, and the assignment that gave it.
    owned: HashMap<u64, u64>,
    assignments: u64,
    /// The inserts sent and not settled, each with its batches' partitions.
    sending: HashMap<u64, Vec<u64>>,
    attempts: u64,
}

impl Fence {
    /// A fence for the batches one source hands to `writer`: the combining writer that writes them,
    /// shared with its clones. A writer has one fence at a time, so every insert a revocation must
    /// wait for is counted in it.
    ///
    /// # Errors
    ///
    /// When `writer` does not combine, or another fence made for it, or for one of its clones,
    /// still exists.
    pub fn for_writer(writer: &crate::clickhouse::ClickHouse) -> Result<Arc<Fence>, String> {
        let fence = Self::new();
        writer.register_fence(&fence).map_err(str::to_string)?;
        Ok(fence)
    }

    fn new() -> Arc<Fence> {
        Arc::new(Fence {
            state: Mutex::default(),
            settled: Condvar::new(),
            revoked: watch::Sender::new(0),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The queue gave `partitions` to this consumer: the batches read from them from now on may be
    /// written.
    pub fn assign(&self, partitions: impl IntoIterator<Item = u64>) {
        let mut state = self.state();
        state.assignments += 1;
        let assignment = state.assignments;
        for partition in partitions {
            state.owned.insert(partition, assignment);
        }
    }

    /// The queue takes `partitions` from this consumer. No events insert for a batch read from them
    /// starts from now on, and this returns once every insert already sent for one has settled.
    /// It blocks the calling thread meanwhile, for as long as that takes: through a ClickHouse
    /// outage, until ClickHouse answers.
    pub fn revoke(&self, partitions: &[u64]) {
        let mut state = self.state();
        for partition in partitions {
            state.owned.remove(partition);
        }
        self.revoked.send_modify(|count| *count += 1);
        let waiting = |state: &State| {
            state
                .sending
                .values()
                .filter(|sent| sent.iter().any(|partition| partitions.contains(partition)))
                .count()
        };
        let mut waited = 0u64;
        loop {
            let inserts = waiting(&state);
            if inserts == 0 {
                break;
            }
            if waited.is_multiple_of(30) {
                tracing::info!(
                    inserts,
                    partitions = ?partitions,
                    waited_s = waited,
                    "partitions are being taken from this consumer: waiting for the events inserts \
                     sent for their batches to settle before letting them go"
                );
            }
            state = self
                .settled
                .wait_timeout(state, Duration::from_secs(1))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            waited += 1;
        }
    }

    /// A batch read from `partition` now.
    pub fn lease(self: &Arc<Self>, partition: u64) -> Lease {
        let assignment = self.state().owned.get(&partition).copied().unwrap_or(0);
        Lease {
            fence: self.clone(),
            partition,
            assignment,
        }
    }
}

/// A batch's claim to be written: its partition, as this consumer owned it when it read the batch.
#[derive(Clone)]
pub struct Lease {
    fence: Arc<Fence>,
    partition: u64,
    assignment: u64,
}

impl Lease {
    /// Whether this consumer still owns the batch's partition under the assignment it was read in.
    pub fn current(&self) -> bool {
        self.assignment != 0
            && self.fence.state().owned.get(&self.partition) == Some(&self.assignment)
    }

    /// Resolve once the batch's partition is taken from this consumer.
    pub async fn lost(&self) {
        let mut revoked = self.fence.revoked.subscribe();
        loop {
            if !self.current() {
                return;
            }
            if revoked.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    pub fn partition(&self) -> u64 {
        self.partition
    }

    pub(crate) fn fence(&self) -> &Arc<Fence> {
        &self.fence
    }
}

impl std::fmt::Debug for Lease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lease")
            .field("partition", &self.partition)
            .field("assignment", &self.assignment)
            .finish_non_exhaustive()
    }
}

/// An events insert of batches with these leases, counted as sent until it is dropped, once the
/// insert has settled. `None` when one of the batches' partitions was taken from this consumer:
/// the insert must not be sent. Batches with no lease are not counted.
pub(crate) fn sending<'l>(leases: impl IntoIterator<Item = &'l Lease>) -> Option<Sending> {
    let mut leases = leases.into_iter().peekable();
    let Some(first) = leases.peek() else {
        return Some(Sending(None));
    };
    let fence = first.fence.clone();
    let mut state = fence.state();
    let mut partitions = Vec::new();
    for lease in leases {
        assert!(
            Arc::ptr_eq(&lease.fence, &fence),
            "one insert's batches share their writer's fence"
        );
        if lease.assignment == 0 || state.owned.get(&lease.partition) != Some(&lease.assignment) {
            return None;
        }
        if !partitions.contains(&lease.partition) {
            partitions.push(lease.partition);
        }
    }
    state.attempts += 1;
    let id = state.attempts;
    state.sending.insert(id, partitions);
    drop(state);
    Some(Sending(Some((fence, id))))
}

/// An events insert counted as sent ([`sending`]).
pub(crate) struct Sending(Option<(Arc<Fence>, u64)>);

impl Drop for Sending {
    fn drop(&mut self) {
        if let Some((fence, id)) = self.0.take() {
            fence.state().sending.remove(&id);
            fence.settled.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_revoked_partition_refuses_new_inserts_and_waits_for_those_sent() {
        let fence = Fence::new();
        fence.assign([0, 1]);
        let zero = fence.lease(0);
        let one = fence.lease(1);
        let sent = sending([&zero]).expect("partition 0 is owned");
        let other = sending([&one]).expect("partition 1 is owned");
        let revoking = {
            let fence = fence.clone();
            std::thread::spawn(move || fence.revoke(&[0]))
        };
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !revoking.is_finished(),
            "an insert for partition 0 is still sent"
        );
        assert!(sending([&zero]).is_none(), "no new insert for partition 0");
        assert!(
            sending([&zero, &one]).is_none(),
            "nor for a group that holds one of its batches"
        );
        assert!(!zero.current() && one.current());
        drop(other);
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !revoking.is_finished(),
            "partition 1's insert does not count"
        );
        drop(sent);
        revoking.join().unwrap();
        // Given back to this consumer, the partition's batches read before stay refused.
        fence.assign([0]);
        assert!(sending([&zero]).is_none());
        assert!(sending([&fence.lease(0)]).is_some());
    }

    #[tokio::test]
    async fn a_lease_is_lost_once_its_partition_is_revoked() {
        let fence = Fence::new();
        fence.assign([3]);
        let lease = fence.lease(3);
        let lost = tokio::spawn({
            let lease = lease.clone();
            async move { lease.lost().await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!lost.is_finished());
        fence.revoke(&[3]);
        tokio::time::timeout(Duration::from_secs(5), lost)
            .await
            .expect("lost once revoked")
            .unwrap();
        assert!(!fence.lease(4).current(), "a partition never assigned");
    }
}
