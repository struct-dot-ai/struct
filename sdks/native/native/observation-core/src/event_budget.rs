//! One admission budget tied to its creating fork generation, shared by native events and Python
//! snapshots.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

pub struct Budget {
    armed: u64,
    max_records: usize,
    max_bytes: usize,
    records: AtomicUsize,
    bytes: AtomicUsize,
}

impl Budget {
    /// A budget for `max_records` records and `max_bytes` bytes, owned by the current process
    /// generation. The caller checks the bounds it supports.
    pub fn new(max_records: usize, max_bytes: usize) -> Self {
        Self {
            armed: crate::generation::current(),
            max_records,
            max_bytes,
            records: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
        }
    }

    /// The process generation that made it.
    pub fn armed(&self) -> u64 {
        self.armed
    }

    /// The records and bytes charged now; nothing in a process other than the one that made it.
    pub fn outstanding(&self) -> (usize, usize) {
        if self.armed != crate::generation::current() {
            return (0, 0);
        }
        (
            self.records.load(Ordering::Acquire),
            self.bytes.load(Ordering::Acquire),
        )
    }

    pub fn refusal(&self, records: usize, bytes: usize) -> Option<&'static str> {
        if self.armed != crate::generation::current() {
            return Some("after_shutdown");
        }
        if self.records.load(Ordering::Acquire).saturating_add(records) > self.max_records {
            return Some("queue_full");
        }
        if self.bytes.load(Ordering::Acquire).saturating_add(bytes) > self.max_bytes {
            return Some("queue_bytes_full");
        }
        None
    }

    /// Charges the shared allowance without an owner object. Whoever charges must discharge the
    /// same amounts exactly once (the event ring does, as records leave it or their batch settles).
    pub fn charge(&self, records: usize, bytes: usize) -> Result<(), &'static str> {
        if self.armed != crate::generation::current() || records == 0 {
            return Err("after_shutdown");
        }
        self.records
            .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                old.checked_add(records)
                    .filter(|next| *next <= self.max_records)
            })
            .map_err(|_| "queue_full")?;
        if self
            .bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                old.checked_add(bytes)
                    .filter(|next| *next <= self.max_bytes)
            })
            .is_err()
        {
            self.records.fetch_sub(records, Ordering::AcqRel);
            return Err("queue_bytes_full");
        }
        Ok(())
    }

    /// Returns what `charge` took. Never takes a lock.
    pub fn discharge(&self, records: usize, bytes: usize) {
        if self.armed != crate::generation::current() {
            return;
        }
        self.bytes.fetch_sub(bytes, Ordering::AcqRel);
        self.records.fetch_sub(records, Ordering::AcqRel);
    }

    pub fn reserve(
        self: &Arc<Self>,
        records: usize,
        bytes: usize,
    ) -> Result<Reservation, &'static str> {
        self.charge(records, bytes)?;
        Ok(Reservation {
            budget: self.clone(),
            records,
            bytes,
            released: AtomicBool::new(false),
        })
    }
}

/// A reservation contains no Python references; its destructor never acquires a lock.
pub struct Reservation {
    budget: Arc<Budget>,
    records: usize,
    bytes: usize,
    released: AtomicBool,
}

impl Reservation {
    pub fn release(&self) {
        if self.budget.armed != crate::generation::current()
            || self.released.swap(true, Ordering::AcqRel)
        {
            return;
        }
        self.budget.discharge(self.records, self.bytes);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.release();
    }
}
