//! One installation: every batch belongs to it, so a batch carries nothing for its deployment
//! (its context is `()`). Its definitions are read from the installation's store through the
//! cache; its typed rows have no leading columns; at most
//! [`settings::DEAD_LETTERS_PER_MINUTE`] dead letters per reason are written each minute; and the
//! totals line counts the whole installation.

use crate::definitions::{Definitions, Lookup, LookupFailed};
use crate::process::Processed;
use crate::run::{Counts, DeadLetterBound, Deployment, Totals, Verdict};
use crate::settings;
use crate::typed::Prefix;

/// One installation, whose definitions `L` reads.
pub struct Installation<L> {
    definitions: Definitions<L>,
}

impl<L: Lookup> Installation<L> {
    pub fn new(lookup: L) -> Self {
        Self {
            definitions: Definitions::new(lookup),
        }
    }
}

impl<L: Lookup> Deployment for Installation<L> {
    type Context = ();

    async fn resolve(&self, _: &(), ids: &[[u8; 32]]) -> Result<Verdict, LookupFailed> {
        Ok(Verdict::Check(self.definitions.resolve(ids).await?))
    }

    fn prefix(&self, _: &()) -> Prefix {
        Prefix::none()
    }
}

/// One installation's counts.
pub struct InstallationCounts {
    bound: DeadLetterBound<()>,
    totals: Totals<()>,
}

impl Default for InstallationCounts {
    fn default() -> Self {
        Self::new(settings::DEAD_LETTERS_PER_MINUTE)
    }
}

impl InstallationCounts {
    /// At most `dead_letters_per_minute` dead letters per reason per minute.
    pub fn new(dead_letters_per_minute: u32) -> Self {
        Self {
            bound: DeadLetterBound::new(dead_letters_per_minute),
            totals: Totals::default(),
        }
    }
}

impl Counts<()> for InstallationCounts {
    fn admit(&mut self, minute: u64, _: &(), reason: &'static str) -> bool {
        self.bound.admit(minute, &(), reason)
    }

    fn charge(&mut self, minute: u64, _: &(), reason: &'static str) {
        self.bound.charge(minute, &(), reason);
    }

    fn add(&mut self, _: &(), processed: &Processed<'_>) {
        self.totals.add(&(), processed);
    }

    fn dropped(&mut self, _: &()) {
        self.totals.dropped(&());
    }

    /// One INFO line with the records written, and one per reason and definition refused.
    fn log_and_clear(&mut self) {
        let (accepted, refused) = self.totals.take();
        for ((), accepted) in accepted {
            tracing::info!(accepted, "Observation consumer totals");
        }
        for (((), reason, definition), count) in refused {
            tracing::info!(reason, definition, count, "Observation consumer refusals");
        }
    }
}
