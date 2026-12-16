//! Count and byte admission. Reaching either limit refuses the new work and leaves
//! everything already admitted alone.

#![forbid(unsafe_code)]

/// Which limit refused the work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdmissionRefusal {
    Count,
    Bytes,
}

/// A count and byte allowance. It isn't synchronized: the owner holds the lock it needs,
/// so a reservation is one atomic step and can't be half-charged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CountByteBudget {
    max_count: usize,
    max_bytes: usize,
    count: usize,
    bytes: usize,
}

impl CountByteBudget {
    pub fn new(max_count: usize, max_bytes: usize) -> Self {
        Self {
            max_count,
            max_bytes,
            count: 0,
            bytes: 0,
        }
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Charges both limits or neither. The count is checked first, because it is known
    /// before any bytes have been computed.
    pub fn try_reserve(&mut self, count: usize, bytes: usize) -> Result<(), AdmissionRefusal> {
        let new_count = fits(self.count, count, self.max_count).ok_or(AdmissionRefusal::Count)?;
        let new_bytes = fits(self.bytes, bytes, self.max_bytes).ok_or(AdmissionRefusal::Bytes)?;
        self.count = new_count;
        self.bytes = new_bytes;
        Ok(())
    }

    /// Returns a charge. A charge is only ever returned by the party that made it, so this
    /// saturates instead of treating an underflow as something to report.
    pub fn release(&mut self, count: usize, bytes: usize) {
        self.count = self.count.saturating_sub(count);
        self.bytes = self.bytes.saturating_sub(bytes);
    }
}

fn fits(current: usize, extra: usize, max: usize) -> Option<usize> {
    current.checked_add(extra).filter(|total| *total <= max)
}
