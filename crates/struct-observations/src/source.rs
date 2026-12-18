//! Where batches come from: a queue, or ingest in the same process.
//!
//! The consumer takes one batch at a time and acknowledges it only once everything the batch
//! produced is acknowledged: its typed rows, its OTLP requests and its dead letters. A batch that
//! was not acknowledged is handed out again (a queue: from its committed offset, after a restart
//! or a rebalance; in process: its sender sends it again), so every batch is written at least
//! once, and none is lost once acknowledged.

use std::future::Future;

use crate::fence::Lease;
use crate::process::Origin;

/// One batch as a source hands it out.
pub trait Batch {
    /// What the batch carries for the deployment's own use (nothing, for one installation).
    type Context;

    /// The batch's bytes as ingest framed them.
    fn payload(&self) -> &[u8];

    /// Where it came from and when ingest accepted it, kept in its dead letters.
    fn origin(&self) -> Origin;

    /// What it carries for the deployment.
    fn context(&self) -> &Self::Context;

    /// A record the source hands out only so its place is acknowledged in its partition's order:
    /// the consumer writes nothing for it, and acknowledges it once every batch before it is
    /// acknowledged. A queue record without an owner is one: committing it at once could commit
    /// past an earlier batch still being written.
    fn skipped(&self) -> bool {
        false
    }

    /// The batch's claim to its partition, from a source whose partitions can move to another
    /// consumer while this one writes their batches ([`crate::fence`]). Once it is lost, the
    /// consumer stops writing the batch and does not acknowledge it.
    fn lease(&self) -> Option<&Lease> {
        None
    }
}

/// Where batches come from.
pub trait BatchSource {
    /// What each batch carries for the deployment's own use.
    type Context;

    /// One batch as this source hands it out; it may borrow the source.
    type Batch<'a>: Batch<Context = Self::Context>
    where
        Self: 'a;

    /// The next batch. The consumer waits for it beside its stop and its totals timer, so a wait
    /// that is given up must lose nothing (cancel-safe). `Ok(None)`: the source has ended, and
    /// the consumer stops. `Err` is a failed read, which the consumer logs and retries after a
    /// pause.
    fn next(&self) -> impl Future<Output = Result<Option<Self::Batch<'_>>, String>> + Send;

    /// Everything `batch` produced is acknowledged: do not hand it out again. A failure to record
    /// that is the source's to report; the batch is then handed out again (at least once).
    fn acknowledge(&self, batch: &Self::Batch<'_>);

    /// `partition` has as many batches in flight as the consumer keeps, and the consumer set its
    /// next batch aside: hand out none of its later batches until [`BatchSource::resume`], and keep
    /// handing out the other partitions'. A source that cannot hold a partition back ignores this;
    /// the consumer then waits for room before it takes another batch.
    fn pause(&self, _partition: u64) {}

    /// The consumer started the batch it set aside: hand out `partition`'s batches again, from the
    /// one after it.
    fn resume(&self, _partition: u64) {}

    /// Whether partitions were handed to this consumer since the last call: batches another
    /// consumer took, and may have stored, can arrive now. The consumer asks after each batch it
    /// takes, before writing it. A source without partitions shared between consumers answers
    /// `false`.
    fn handed_over(&self) -> bool {
        false
    }

    /// The consumer was told to stop: it takes no new batch and finishes the batches in flight.
    /// A source that admits batches stops admitting them now, before those batches give back
    /// their room.
    fn stopping(&self) {}

    /// The consumer is stopping after its last acknowledgement: report what it acknowledged and
    /// let go of the source.
    fn stop(&self);
}
