//! A seam for writers that share one ClickHouse table but not one process: several copies of a
//! consumer combining event rows ([`crate::combine`]) each keep their own seed cache, including the
//! seeds loaded from the table at startup, so a batch resent to another active copy can be stored
//! twice. A [`SharedSeeds`] is what they share instead. The combined writer asks it once per group, before the group's insert, and
//! tells it when it is done with each seed.
//!
//! The writer's default is none: one process sees every batch, and its own memory of the seeds it
//! stored is exact. Copies without one store a batch sent to more than one of them at least once.
//!
//! An implementation decides how the copies agree, for example by a table of stored seeds that
//! every events insert fills, or by claims in a store the copies share. Whatever it answers, the
//! writer checks the stored positions of any batch it is told may be stored, and writes only the
//! missing rows.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// A boxed future, for the object-safe [`SharedSeeds`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What the other writers have done with a seed, as far as a [`SharedSeeds`] knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Elsewhere {
    /// No other writer has stored it or is writing it: this writer writes it.
    New,
    /// Another writer may have stored some or all of its rows: this writer checks the batch's
    /// stored positions and writes only the missing rows.
    MaybeStored,
    /// Another writer is writing it now: this writer asks again later, and neither writes nor
    /// acknowledges the batch meanwhile.
    Writing,
}

/// What writers sharing one events table know about each other's batch seeds.
pub trait SharedSeeds: Send + Sync + 'static {
    /// Before this writer writes `seeds`: what the others have done with each, in order. A seed
    /// answered `New` or `MaybeStored` is this writer's until it calls [`SharedSeeds::done`].
    /// An error is asked again later, as `Writing` is. So is an answer for a different number of
    /// seeds, after the writer calls `done` for each seed it answered `New` or `MaybeStored`.
    ///
    /// The writer calls `done` only for seeds it received a `New` or `MaybeStored` answer for.
    /// When `before_write` returns an error, or its future is dropped before it finishes (the
    /// writer stopping, or the caller of a repair being cancelled while it asks), the writer calls
    /// `done` for none of `seeds`. Any seed the implementation took for that call is then its own
    /// to release: undo the hold before returning the error, release it when the future is
    /// dropped, or let it expire. This includes an uncertain error, such as a timeout after the
    /// store may already have recorded the hold.
    ///
    /// A writer that shares seeds does not wait at startup for the events table to go idle, so a
    /// hold given to a writer that stopped without calling `done` must last until that writer's
    /// inserts can no longer be in ClickHouse. Release or expire it no sooner. A writer also stops
    /// this way when its runtime shuts down while an insert of the seed may be in ClickHouse: it
    /// does not call `done` for that seed.
    fn before_write<'a>(
        &'a self,
        seeds: &'a [[u8; 16]],
    ) -> BoxFuture<'a, Result<Vec<Elsewhere>, String>>;

    /// This writer is done with `seed`: its rows are stored, or the writer gave the batch up, and
    /// no insert of it can still commit.
    fn done(&self, _seed: [u8; 16]) {}
}

/// This writer's hold on one seed a [`SharedSeeds`] gave it: dropping it calls
/// [`SharedSeeds::done`], unless an insert attempt of the seed was sent and its end is not known.
/// That happens only when the attempt itself is dropped, as when the runtime shuts down: the hold
/// is then left for the provider to keep as a stopped writer's.
pub(crate) struct Taken {
    seed: [u8; 16],
    shared: Arc<dyn SharedSeeds>,
    /// One flag per insert attempt of the seed, set while its request may be in ClickHouse.
    attempts: Mutex<Vec<Arc<AtomicBool>>>,
}

impl Taken {
    pub(crate) fn new(seed: [u8; 16], shared: Arc<dyn SharedSeeds>) -> Taken {
        Taken {
            seed,
            shared,
            attempts: Mutex::new(Vec::new()),
        }
    }

    /// Follow one insert attempt of the seed through `sent`.
    pub(crate) fn follow(&self, sent: &Arc<AtomicBool>) {
        let mut attempts = self.attempts.lock().unwrap_or_else(PoisonError::into_inner);
        attempts.retain(|attempt| attempt.load(Ordering::SeqCst));
        attempts.push(sent.clone());
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        let attempts = self
            .attempts
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if attempts.iter().any(|sent| sent.load(Ordering::SeqCst)) {
            tracing::warn!(
                seed = %hex::encode(self.seed),
                "stopping while an insert of this batch seed may still commit; its hold is left \
                 to the writers sharing the table"
            );
            return;
        }
        self.shared.done(self.seed);
    }
}
