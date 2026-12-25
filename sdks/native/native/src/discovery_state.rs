//! Discovery's state: what is known about each offered target, which targets are owed a look and
//! in what order, and the retry schedule. It looks through a [`Look`], so its rules are tested
//! against a fake one; the live one reads loaded modules through `cpython::targets` and is
//! told about changes by CPython's dict, type and function watchers (`cpython::watch`).
//!
//! A pass looks only at targets that may have changed since it last looked: new ones, those a
//! watcher reported, those `changed` found changed, those a pass didn't reach or found faulty,
//! and every one when nothing could be watched since. Reported targets wait first-come; when a
//! change may have been missed (CPython had no watcher slot), every target is owed a look, a
//! slice per `changed` call, in the same queue. A selection that fails for a reason that says
//! nothing lasting is retried on each of the next `QUICK_TRANSIENT_RETRIES` passes, then with
//! backoff up to every `MAX_RETRY_INTERVAL` passes, never stopping.
#![forbid(unsafe_code)]

use crate::cpython::guard;
use crate::ordered::{OrderedMap, OrderedSet};
use crate::selection::{self, Facts, Offered, Prover, Report, State};
use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

pub(crate) type Name = (String, String);

/// What one discovery pass normally visits at most: dictionary entries in `sys.modules`, module
/// namespaces and class namespaces, and the code slots of functions it reads names from.
pub(crate) const DEFAULT_BUDGET: usize = 100_000;
/// Targets in a fixed-size native look (tests and scripts), and in each call's first timed
/// look. Between looks the GIL is offered.
pub(crate) const DEFAULT_CHUNK: usize = 64;
/// About how long one timed look holds the GIL: filled toward the 1 ms hold budget, since each
/// look is followed by a GIL offer that costs a switch interval beside a busy thread, with room
/// left because a look's cost per target varies and the next look is sized from the last.
pub(crate) const LOOK_TIME: Duration = Duration::from_micros(800);
/// The longest one look took, and how many took over 1 ms: for tests and measurements.
#[cfg(feature = "adapter-test-surface")]
pub(crate) static LOOK_LONGEST_NS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "adapter-test-surface")]
pub(crate) static LOOKS_OVER_1MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The fewest and most targets one timed look takes.
pub(crate) const MIN_LOOK: usize = 8;
pub(crate) const MAX_LOOK: usize = 4096;

/// How many targets one native look takes. A look rescans every namespace its targets live in
/// (the module's dictionary, `sys.modules`), so looks that take more targets rescan less often.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Sizing {
    /// Always this many, so a test or script can count looks.
    Fixed(usize),
    /// As many as fill about `LOOK_TIME`, by what the last look cost per target (`next_look`).
    Timed(usize),
}

impl Sizing {
    fn size(self) -> usize {
        match self {
            Sizing::Fixed(size) | Sizing::Timed(size) => size.max(1),
        }
    }

    /// Each call's first timed look takes `DEFAULT_CHUNK` again: what one call's looks cost says
    /// little about the next call's targets.
    fn restart(&mut self) {
        if let Sizing::Timed(size) = self {
            *size = DEFAULT_CHUNK;
        }
    }

    fn after(&mut self, taken: usize, elapsed: Duration, deferred: bool) {
        if let Sizing::Timed(size) = self {
            *size = next_look(taken, elapsed, *size, deferred);
        }
    }
}

/// The size of the next timed look, after one of `taken` targets took `elapsed`: what fills
/// `LOOK_TIME` at that cost per target, growing at most fourfold a look and shrinking at once,
/// within `MIN_LOOK..=MAX_LOOK`. A look that ran out of budget before its last targets halves.
/// A look shorter than the size (the few targets `changed` was told about, a batch's end) says
/// little about a full one: it never grows the size, and shrinks it only if it ran over time.
pub(crate) fn next_look(taken: usize, elapsed: Duration, current: usize, deferred: bool) -> usize {
    if deferred {
        return taken.checked_div(2).unwrap_or(0).clamp(MIN_LOOK, MAX_LOOK);
    }
    let short = taken < current;
    if short && elapsed <= LOOK_TIME {
        return current;
    }
    let grown = if short {
        current.clamp(MIN_LOOK, MAX_LOOK)
    } else {
        current.saturating_mul(4).clamp(MIN_LOOK, MAX_LOOK)
    };
    let per_target = elapsed
        .as_nanos()
        .checked_div(u128::try_from(taken).unwrap_or(u128::MAX))
        .unwrap_or(0);
    let fits = LOOK_TIME
        .as_nanos()
        .checked_div(per_target)
        .map_or(grown, |fits| usize::try_from(fits).unwrap_or(MAX_LOOK));
    fits.clamp(MIN_LOOK, grown)
}
/// Targets `changed` looks at in one call.
pub(crate) const DEFAULT_SLICE: usize = 256;
pub(crate) const QUICK_TRANSIENT_RETRIES: u32 = 3;
pub(crate) const MAX_RETRY_INTERVAL: u32 = 64;

/// What a look found at one target.
pub(crate) enum Looked {
    Facts(Facts),
    /// The pass's budget ran out before this target.
    Deferred(Option<String>),
}

/// Looking at loaded code, and being told what changed.
pub(crate) trait Look {
    /// One result per target, in order. Never fails: a fault is a fact.
    fn resolve(&mut self, targets: &[Name], budget: usize) -> Vec<Looked>;
    /// The targets something changed under since the last call, or `None` when a change may
    /// have been missed.
    fn changes(&mut self) -> Option<Vec<Name>>;
    /// Stop watching these targets.
    fn forget(&mut self, gone: &[Name]);
    /// Let other threads take the GIL between looks.
    fn pause(&mut self);
    /// One item of bookkeeping that grows with the targets: lets other threads take the GIL
    /// once this call has held it long enough.
    fn pace(&mut self) {}
    /// Before a first look: lets other threads take the GIL if this call has held it long
    /// enough already.
    fn offer_if_due(&mut self) {}
    /// This many targets may be watched: room for them in the watch's tables now, while they
    /// may still be small, so recording a late look doesn't grow them.
    fn expect(&mut self, _targets: usize) {}
}

/// Frees `items` one at a time, pacing between them, so freeing many is no long stretch with
/// the GIL held.
pub(crate) fn drop_paced<T>(items: Vec<T>, look: &mut dyn Look) {
    for item in items {
        look.pace();
        drop(item);
    }
}

/// An offered Observation: whether it is enabled, and its versions in priority order.
pub(crate) struct OfferedObservation<'a> {
    pub(crate) enabled: bool,
    pub(crate) versions: &'a [Offered],
}

pub(crate) struct Discovery {
    budget: usize,
    sizing: Sizing,
    slice: usize,
    known: OrderedMap<Name, Facts>,
    deferred: Vec<Name>,
    /// Until a pass succeeds, one is always due.
    due: bool,
    closed: bool,
    /// Targets owed a look, one first-come queue: reported changes, and a sweep of every target
    /// when a change may have been missed. `sweep` is which targets the current sweep still owes.
    announced: OrderedSet<Name>,
    sweep: OrderedSet<Name>,
    sweep_owed: bool,
    /// Targets a look found changed, owed a look by the next pass.
    dirty: OrderedSet<Name>,
    /// Targets the last look found faulty or didn't reach.
    unsettled: OrderedSet<Name>,
    /// Targets a look found changed that no `refresh` has returned yet.
    undelivered: OrderedSet<Name>,
    /// Nothing is watched yet, so every target is owed a look.
    fresh: bool,
    /// The last pass got through and left targets its looks didn't reach.
    left_unreached: bool,
    transient_streak: u32,
    /// Passes left before the next slow retry, or 0 when none is waiting.
    retry_in: u32,
    /// Times discovery moved to slow retries.
    pub(crate) slow_retries: u64,
    /// Targets looked at in loaded code since this discovery began, across every pass and every
    /// `changed` call: the work discovery did.
    pub(crate) looked: u64,
}

impl Default for Discovery {
    /// The installer's: looks sized by time.
    fn default() -> Self {
        Self::with_sizing(DEFAULT_BUDGET, Sizing::Timed(DEFAULT_CHUNK), DEFAULT_SLICE)
    }
}

impl Discovery {
    /// Looks of exactly `chunk` targets.
    pub(crate) fn new(budget: usize, chunk: usize, slice: usize) -> Self {
        Self::with_sizing(budget, Sizing::Fixed(chunk.max(1)), slice)
    }

    pub(crate) fn with_sizing(budget: usize, sizing: Sizing, slice: usize) -> Self {
        Self {
            budget,
            sizing,
            slice: slice.max(1),
            known: OrderedMap::default(),
            deferred: Vec::new(),
            due: true,
            closed: false,
            announced: OrderedSet::default(),
            sweep: OrderedSet::default(),
            sweep_owed: false,
            dirty: OrderedSet::default(),
            unsettled: OrderedSet::default(),
            undelivered: OrderedSet::default(),
            fresh: true,
            left_unreached: false,
            transient_streak: 0,
            retry_in: 0,
            slow_retries: 0,
            looked: 0,
        }
    }

    pub(crate) fn closed(&self) -> bool {
        self.closed
    }

    /// Whether the last pass got through and left targets its looks didn't reach: the next one
    /// can go on at once. A pass that failed says nothing here; the retry schedule handles it.
    pub(crate) fn unreached(&self) -> bool {
        self.left_unreached
    }

    fn differs(&self, target: &Name, facts: &Facts) -> bool {
        match self.known.get(target) {
            None => true,
            Some(earlier) => {
                facts.state != earlier.state
                    || facts.target_detail != earlier.target_detail
                    || facts.code_generation != earlier.code_generation
                    // A context manager rebound to its bare generator keeps the code object.
                    || facts.scope != earlier.scope
            }
        }
    }

    /// Whether a pass could now find something its last pass didn't, cheaply. With no reported
    /// change, no target waiting and no sweep owed, it looks at nothing. A call looks at no more
    /// than `slice` targets, in looks sized by `Sizing`, pausing between looks.
    pub(crate) fn changed(&mut self, look: &mut dyn Look) -> bool {
        if self.closed {
            return false;
        }
        if self.due {
            return true;
        }
        if self.retry_in > 0 {
            self.retry_in = self.retry_in.saturating_sub(1);
            if self.retry_in == 0 {
                // A slow retry of a selection that failed transiently.
                self.due = true;
                return true;
            }
        }
        match look.changes() {
            None => self.sweep_owed = true,
            Some(changes) => {
                for target in changes {
                    look.pace();
                    // First-come: one already waiting keeps its place.
                    self.announced.add(target);
                }
            }
        }
        if self.sweep_owed && self.sweep.is_empty() {
            // The sweep takes its first-come place: behind what is waiting, ahead of what is
            // reported later.
            self.sweep_owed = false;
            for target in self.known.keys() {
                look.pace();
                self.sweep.add(target.clone());
                self.announced.add(target.clone());
            }
        }
        let batch: Vec<Name> = self.announced.keys().take(self.slice).cloned().collect();
        self.sizing.restart();
        let mut rest: &[Name] = &batch;
        let mut first = true;
        while let Some((chunk, after)) = rest.split_at_checked(self.sizing.size().min(rest.len())) {
            if chunk.is_empty() {
                break;
            }
            rest = after;
            if first {
                first = false;
                look.offer_if_due();
            } else {
                look.pause();
            }
            let looked = self.look_at(look, chunk);
            for (target, found) in chunk.iter().zip(looked) {
                let differs = match &found {
                    Looked::Deferred(_) => true,
                    Looked::Facts(facts) => self.differs(target, facts),
                };
                if differs {
                    // Until a pass succeeds, the next call says so too, and the pass looks at
                    // this target again.
                    self.dirty.add(target.clone());
                    self.due = true;
                    return true;
                }
            }
            for target in chunk {
                self.announced.remove(target);
                self.sweep.remove(target);
            }
        }
        false
    }

    /// One native look at `chunk`, counted, and timed to size the next.
    fn look_at(&mut self, look: &mut dyn Look, chunk: &[Name]) -> Vec<Looked> {
        self.looked = self.looked.saturating_add(chunk.len() as u64);
        let began = Instant::now();
        let looked = look.resolve(chunk, self.budget);
        let deferred = looked
            .iter()
            .any(|found| matches!(found, Looked::Deferred(_)));
        let elapsed = began.elapsed();
        #[cfg(feature = "adapter-test-surface")]
        {
            use std::sync::atomic::Ordering;
            let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
            LOOK_LONGEST_NS.fetch_max(nanos, Ordering::Relaxed);
            if elapsed > Duration::from_millis(1) {
                LOOKS_OVER_1MS.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.sizing.after(chunk.len(), elapsed, deferred);
        looked
    }

    /// Stops watching. Later passes record nothing.
    pub(crate) fn close(&mut self) {
        self.closed = true;
        self.announced.clear();
        self.sweep.clear();
        self.dirty.clear();
        self.unsettled.clear();
    }

    /// Whether a selection keeps failing for a reason that says nothing lasting, so discovery
    /// retries it with backoff.
    pub(crate) fn retrying_slowly(&self) -> bool {
        self.transient_streak > QUICK_TRANSIENT_RETRIES
    }

    /// Bring what is known about `keep`, every target still offered, up to date, and return the
    /// targets whose facts changed (a new target counts as changed). `new`, when the caller knows
    /// them, are the targets `keep` gained since the last call, so `keep` isn't scanned for them.
    pub(crate) fn refresh<V>(
        &mut self,
        look: &mut dyn Look,
        keep: &OrderedMap<Name, V>,
        new: Option<&[Name]>,
    ) -> Vec<Name> {
        self.due = true;
        // Room for every offered target in the tables a look's results are filed in, and in the
        // watch's, while they may still be small: one growth late in a large first pass
        // rehashes thousands of entries in one stretch.
        let targets = keep.len();
        look.expect(targets);
        self.known.reserve(targets.saturating_sub(self.known.len()));
        self.undelivered
            .reserve(targets.saturating_sub(self.undelivered.len()));
        self.unsettled
            .reserve(targets.saturating_sub(self.unsettled.len()));
        if !self.closed {
            // Whatever changed so far, this pass is about to look at.
            match look.changes() {
                // Something may have been missed: owed a look in turn, a slice per `changed`.
                None => self.sweep_owed = true,
                Some(changes) => {
                    for target in changes {
                        look.pace();
                        self.dirty.add(target);
                    }
                }
            }
        }
        let mut wanted: Vec<Name> = Vec::new();
        if self.fresh {
            // Nothing was watched before: every target is owed a look. That look is a whole
            // sweep, so one owed so far is dropped, and only reports stay queued.
            for target in keep.keys() {
                look.pace();
                wanted.push(target.clone());
            }
            let sweep = &self.sweep;
            self.announced.retain(|target, _| {
                look.pace();
                !sweep.contains_key(target)
            });
            self.sweep.clear();
            self.sweep_owed = false;
        } else {
            // Reported targets. What a sweep queued is left to `changed`, a slice a call.
            let reported: Vec<Name> = self
                .announced
                .keys()
                .filter(|target| {
                    look.pace();
                    !self.sweep.contains_key(*target)
                })
                .cloned()
                .collect();
            for target in reported {
                look.pace();
                self.dirty.add(target);
            }
            wanted.extend(
                self.deferred
                    .iter()
                    .filter(|t| {
                        look.pace();
                        keep.contains_key(*t)
                    })
                    .cloned(),
            );
            wanted.extend(
                self.unsettled
                    .keys()
                    .filter(|t| {
                        look.pace();
                        keep.contains_key(*t)
                    })
                    .cloned(),
            );
            wanted.extend(
                self.dirty
                    .keys()
                    .filter(|t| {
                        look.pace();
                        keep.contains_key(*t)
                    })
                    .cloned(),
            );
            match new {
                None => wanted.extend(
                    keep.keys()
                        .filter(|t| {
                            look.pace();
                            !self.known.contains_key(*t)
                        })
                        .cloned(),
                ),
                Some(new) => wanted.extend(
                    new.iter()
                        .filter(|t| {
                            look.pace();
                            keep.contains_key(*t) && !self.known.contains_key(*t)
                        })
                        .cloned(),
                ),
            }
        }
        // Each target once, first place kept. The set borrows, so freeing it frees no names.
        let mut first = Vec::with_capacity(wanted.len());
        {
            let mut seen: HashSet<&Name> = HashSet::with_capacity(wanted.len());
            for target in &wanted {
                look.pace();
                first.push(seen.insert(target));
            }
        }
        self.sizing.restart();
        let batch: Vec<Name> = wanted
            .into_iter()
            .zip(first)
            .filter_map(|(target, first)| first.then_some(target))
            .collect();
        let mut deferred = Vec::new();
        // Targets a look stopped short of (its time or its budget ran out) while it reached
        // others: looked at again in this pass, first, in smaller looks.
        let mut retry: VecDeque<Name> = VecDeque::new();
        let mut rest: &[Name] = &batch;
        let mut first = true;
        loop {
            let size = self.sizing.size();
            let retried: Vec<Name>;
            let chunk: &[Name] = if retry.is_empty() {
                let Some((chunk, after)) = rest.split_at_checked(size.min(rest.len())) else {
                    break;
                };
                rest = after;
                chunk
            } else {
                retried = retry.drain(..size.clamp(1, retry.len())).collect();
                &retried
            };
            if chunk.is_empty() {
                break;
            }
            if first {
                first = false;
                look.offer_if_due();
            } else {
                look.pause();
            }
            let looked = self.look_at(look, chunk);
            let progressed = looked.iter().any(|found| matches!(found, Looked::Facts(_)));
            for (target, found) in chunk.iter().zip(looked) {
                // Filing a look's results is bookkeeping a target at a time, up to `MAX_LOOK`
                // of them: paced like the rest.
                look.pace();
                let facts = match found {
                    Looked::Facts(facts) => facts,
                    Looked::Deferred(_) if progressed => {
                        retry.push_back(target.clone());
                        continue;
                    }
                    Looked::Deferred(detail) => {
                        deferred.push(target.clone());
                        match self.known.get(target) {
                            Some(earlier) => {
                                let mut kept = earlier.clone();
                                kept.current = false;
                                kept
                            }
                            None => {
                                let mut pending = Facts::without(State::Pending, detail);
                                pending.current = false;
                                pending
                            }
                        }
                    }
                };
                if self.differs(target, &facts) {
                    self.undelivered.add(target.clone());
                }
                let unsettled = facts.state == State::Fault || !facts.current;
                self.known.insert(target.clone(), facts);
                if unsettled {
                    self.unsettled.add(target.clone());
                } else {
                    self.unsettled.remove(target);
                }
                self.dirty.remove(target);
                self.announced.remove(target);
                self.sweep.remove(target);
            }
        }
        self.fresh = false;
        // Only when this pass reached something: a target deferred on every pass mustn't keep
        // the controller passing at once.
        self.left_unreached = !deferred.is_empty() && deferred.len() < batch.len();
        let earlier = std::mem::replace(&mut self.deferred, deferred);
        drop_paced(earlier, look);
        self.dirty.retain(|target, _| {
            look.pace();
            keep.contains_key(target)
        });
        self.forget(look, keep);
        // A fault may pass, and a target this pass didn't reach is still owed a look.
        self.due = !self.deferred.is_empty() || !self.unsettled.is_empty();
        let changed: Vec<Name> = self
            .undelivered
            .keys()
            .filter(|target| {
                look.pace();
                keep.contains_key(*target)
            })
            .cloned()
            .collect();
        self.undelivered.clear_paced(&mut || look.pace());
        drop_paced(batch, look);
        changed
    }

    /// After a pass that failed: still forget what nothing offers, so failures can't grow it.
    pub(crate) fn failed<V>(&mut self, look: &mut dyn Look, keep: &OrderedMap<Name, V>) {
        self.due = true;
        self.left_unreached = false;
        self.forget(look, keep);
    }

    /// Keep only what something still offers, so the cache can't grow without bound.
    fn forget<V>(&mut self, look: &mut dyn Look, keep: &OrderedMap<Name, V>) {
        self.undelivered.retain(|target, _| {
            look.pace();
            keep.contains_key(target)
        });
        if self.known.len() > keep.len() {
            let mut forgotten = Vec::new();
            self.known.retain(|target, _| {
                look.pace();
                let kept = keep.contains_key(target);
                if !kept {
                    forgotten.push(target.clone());
                }
                kept
            });
            let known = &self.known;
            for owed in [
                &mut self.dirty,
                &mut self.announced,
                &mut self.sweep,
                &mut self.unsettled,
            ] {
                owed.retain(|target, _| {
                    look.pace();
                    known.contains_key(target)
                });
            }
            if !self.closed {
                look.forget(&forgotten);
            }
            drop_paced(forgotten, look);
        }
    }

    /// What discovery found at these targets proved stale (an installer's code check refused
    /// it): the next pass looks at them again, whatever the watch reported.
    pub(crate) fn invalidate(&mut self, targets: impl IntoIterator<Item = Name>) {
        for target in targets {
            self.dirty.add(target);
        }
        self.due = true;
    }

    /// What the last looks found at `module`.`symbol`, if anything.
    pub(crate) fn known(&self, module: &str, symbol: &str) -> Option<&Facts> {
        self.known.get(&(module.to_owned(), symbol.to_owned()))
    }

    /// The facts the last looks found at `module`.`symbol`.
    pub(crate) fn facts(&self, module: &str, symbol: &str) -> Facts {
        self.known
            .get(&(module.to_owned(), symbol.to_owned()))
            .cloned()
            .unwrap_or_else(|| {
                Facts::without(State::Pending, Some("not looked for yet".to_owned()))
            })
    }

    /// Select a version for `observation` from what the last looks found, looking at nothing.
    /// Whether the selection learned nothing lasting, so it should be selected again.
    pub(crate) fn select(
        &self,
        observation: &OfferedObservation<'_>,
        prover: &mut dyn Prover,
    ) -> (Report, bool) {
        let mut moved = Vec::new();
        let report = selection::select(
            observation.enabled,
            observation.versions,
            |module, symbol| self.facts(module, symbol),
            prover,
            &mut moved,
        );
        (report, !moved.is_empty())
    }

    /// Count one pass's selections toward the retry schedule, once per pass: `transient` when
    /// any of them learned nothing lasting.
    pub(crate) fn record_pass(&mut self, transient: bool) {
        if transient {
            self.transient_streak = self.transient_streak.saturating_add(1);
            let slow = self
                .transient_streak
                .saturating_sub(QUICK_TRANSIENT_RETRIES);
            if slow == 0 {
                self.due = true;
            } else {
                if slow == 1 {
                    self.slow_retries = self.slow_retries.saturating_add(1);
                }
                // `2 ** min(slow, MAX_RETRY_INTERVAL.bit_length())`, capped.
                let exponent =
                    slow.min(u32::BITS.saturating_sub(MAX_RETRY_INTERVAL.leading_zeros()));
                self.retry_in = 2u32.saturating_pow(exponent).min(MAX_RETRY_INTERVAL);
            }
        } else {
            self.transient_streak = 0;
            self.retry_in = 0;
        }
    }

    /// The targets offered Observations name: each enabled one's readable versions.
    pub(crate) fn targets(&self, offered: &[OfferedObservation<'_>]) -> OrderedSet<Name> {
        let mut targets = OrderedSet::default();
        for observation in offered.iter().filter(|o| o.enabled) {
            for version in observation.versions.iter().flatten() {
                targets.add((version.needs.module.clone(), version.needs.symbol.clone()));
            }
        }
        targets
    }

    /// Select a version for each Observation, in order: the targets they offer looked at first.
    pub(crate) fn run(
        &mut self,
        look: &mut dyn Look,
        offered: &[OfferedObservation<'_>],
        prover: &mut dyn Prover,
    ) -> Vec<Report> {
        self.due = true;
        let keep = self.targets(offered);
        if guard::contain(|| self.refresh(look, &keep, None)).is_err() {
            // Still forget what nothing offers, and select nothing: every target is a fault.
            let _ = guard::contain(|| self.failed(look, &keep));
            let fault = Facts::without(State::Fault, Some("target discovery failed".to_owned()));
            return offered
                .iter()
                .map(|observation| {
                    selection::select(
                        observation.enabled,
                        observation.versions,
                        |_, _| fault.clone(),
                        prover,
                        &mut Vec::new(),
                    )
                })
                .collect();
        }
        let mut transient = false;
        let reports = offered
            .iter()
            .map(|observation| {
                let (report, moved) = self.select(observation, prover);
                transient = transient || moved;
                report
            })
            .collect();
        self.record_pass(transient);
        reports
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::{requirements, NoProver, Proof, Prover, Unreadable};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn name(symbol: &str) -> Name {
        ("app".to_owned(), symbol.to_owned())
    }

    fn function(generation: usize) -> Facts {
        let mut facts = Facts::without(State::Function, None);
        facts.code_generation = Some((generation, 0));
        facts
    }

    /// A fake look: facts per symbol (missing → pending), a queue of reported changes, and a
    /// log of what each look asked for.
    #[derive(Default)]
    struct Fake {
        facts: HashMap<String, Looked2>,
        changes: Option<Vec<Name>>,
        looks: Vec<Vec<String>>,
        pauses: usize,
        paces: usize,
        forgotten: Option<Vec<Name>>,
        offers_if_due: usize,
        /// Panic on the look with this number (0 = the next one), as a failing pass would.
        fail_at: Option<usize>,
    }

    #[derive(Clone)]
    enum Looked2 {
        Facts(Facts),
        Deferred,
        DeferredBecause(&'static str),
    }

    impl Look for Fake {
        fn resolve(&mut self, targets: &[Name], _budget: usize) -> Vec<Looked> {
            if let Some(remaining) = self.fail_at {
                if remaining == 0 {
                    self.fail_at = None;
                    panic!("the look fails");
                }
                self.fail_at = Some(remaining - 1);
            }
            self.looks
                .push(targets.iter().map(|t| t.1.clone()).collect());
            targets
                .iter()
                .map(|t| match self.facts.get(&t.1) {
                    Some(Looked2::Facts(f)) => Looked::Facts(f.clone()),
                    Some(Looked2::Deferred) => Looked::Deferred(None),
                    Some(Looked2::DeferredBecause(detail)) => {
                        Looked::Deferred(Some((*detail).to_owned()))
                    }
                    None => Looked::Facts(Facts::without(State::Pending, None)),
                })
                .collect()
        }
        fn changes(&mut self) -> Option<Vec<Name>> {
            self.changes.replace(Vec::new())
        }
        fn forget(&mut self, gone: &[Name]) {
            self.forgotten = Some(gone.to_vec());
        }
        fn offer_if_due(&mut self) {
            self.offers_if_due += 1;
        }
        fn pause(&mut self) {
            self.pauses += 1;
        }
        fn pace(&mut self) {
            self.paces += 1;
        }
    }

    fn keep(symbols: &[&str]) -> OrderedSet<Name> {
        let mut set = OrderedSet::default();
        for s in symbols {
            set.add(name(s));
        }
        set
    }

    fn version(symbol: &str) -> Offered {
        requirements(
            &json!({"target": {"module": "app", "symbol": symbol}, "at": {"event": "return"}}),
        )
        .map(Arc::new)
        .map_err(|_| Unreadable)
    }

    #[test]
    fn a_pass_is_due_until_one_has_found_every_target() {
        let mut fake = Fake::default();
        fake.facts.insert("f".into(), Looked2::Deferred);
        let mut discovery = Discovery::default();
        assert!(discovery.changed(&mut fake));
        discovery.refresh(&mut fake, &keep(&["f"]), None);
        assert!(
            discovery.changed(&mut fake),
            "a deferred target keeps a pass due"
        );
        fake.facts.insert("f".into(), Looked2::Facts(function(1)));
        discovery.refresh(&mut fake, &keep(&["f"]), None);
        assert!(!discovery.changed(&mut fake));
    }

    #[test]
    fn a_pass_that_reached_some_targets_and_left_others_says_so() {
        let mut fake = Fake::default();
        fake.facts.insert("f".into(), Looked2::Deferred);
        fake.facts.insert("g".into(), Looked2::Facts(function(1)));
        let mut discovery = Discovery::default();
        discovery.refresh(&mut fake, &keep(&["f", "g"]), None);
        assert!(discovery.unreached(), "`g` reached, `f` left");
        // The next pass looks at `f` alone, deferred again: no progress, so nothing to go on with.
        discovery.refresh(&mut fake, &keep(&["f", "g"]), None);
        assert!(!discovery.unreached());
        // A pass that fails says nothing about what it reached.
        fake.facts.insert("h".into(), Looked2::Facts(function(2)));
        discovery.refresh(&mut fake, &keep(&["f", "g", "h"]), None);
        assert!(discovery.unreached());
        fake.fail_at = Some(0);
        failing(|| discovery.refresh(&mut fake, &keep(&["f", "g", "h"]), None));
        discovery.failed(&mut fake, &keep(&["f", "g", "h"]));
        assert!(!discovery.unreached());
    }

    #[test]
    fn a_target_deferred_beside_one_found_is_looked_at_again_in_the_same_pass() {
        let mut fake = Fake::default();
        fake.facts.insert("f".into(), Looked2::Deferred);
        fake.facts.insert("g".into(), Looked2::Facts(function(1)));
        let mut discovery = Discovery::default();
        discovery.refresh(&mut fake, &keep(&["f", "g"]), None);
        // `g` was found, so the look progressed and `f` is looked at again at once; deferred on
        // its own, nothing progressed, so it waits for the next pass, not current.
        assert_eq!(
            fake.looks,
            [vec!["f".to_owned(), "g".to_owned()], vec!["f".to_owned()]]
        );
        assert!(!discovery.facts("app", "f").current);
        assert!(discovery.facts("app", "g").current);
    }

    #[test]
    fn each_call_starts_its_timed_looks_at_the_default_size() {
        let symbols = many(1000);
        let refs: Vec<&str> = symbols.iter().map(String::as_str).collect();
        let mut fake = Fake::default();
        let mut discovery = Discovery::default();
        discovery.refresh(&mut fake, &keep(&refs), None);
        fake.looks.clear();
        fake.changes = None;
        discovery.changed(&mut fake);
        assert_eq!(fake.looks.first().map(Vec::len), Some(DEFAULT_CHUNK));
    }

    #[test]
    fn a_target_the_pass_did_not_reach_keeps_its_last_facts_and_goes_first() {
        let mut fake = Fake::default();
        fake.facts.insert("f".into(), Looked2::Facts(function(1)));
        fake.facts.insert("g".into(), Looked2::Facts(function(2)));
        let mut discovery = Discovery::default();
        discovery.refresh(&mut fake, &keep(&["f", "g"]), None);
        fake.facts.insert("g".into(), Looked2::Deferred);
        fake.changes = Some(vec![name("g")]);
        discovery.refresh(&mut fake, &keep(&["f", "g"]), None);
        let kept = discovery.facts("app", "g");
        assert_eq!(kept.code_generation, Some((2, 0)));
        assert!(!kept.current);
        fake.facts.insert("g".into(), Looked2::Facts(function(2)));
        fake.looks.clear();
        discovery.refresh(&mut fake, &keep(&["f", "g"]), None);
        assert_eq!(fake.looks, [vec!["g".to_owned()]]);
    }

    #[test]
    fn a_pass_looks_only_at_what_may_have_changed_and_says_what_did() {
        let mut fake = Fake::default();
        for (s, g) in [("f", 1), ("g", 2), ("h", 3)] {
            fake.facts.insert(s.into(), Looked2::Facts(function(g)));
        }
        let mut discovery = Discovery::default();
        let changed = discovery.refresh(&mut fake, &keep(&["f", "g", "h"]), None);
        assert_eq!(changed.len(), 3, "new targets count as changed");
        fake.looks.clear();
        fake.facts.insert("g".into(), Looked2::Facts(function(9)));
        fake.changes = Some(vec![name("g"), name("h")]);
        let changed = discovery.refresh(&mut fake, &keep(&["f", "g", "h"]), None);
        assert_eq!(fake.looks, [vec!["g".to_owned(), "h".to_owned()]]);
        assert_eq!(changed, [name("g")]);
    }

    #[test]
    fn with_nothing_watched_each_call_looks_at_one_slice_in_short_looks() {
        let mut fake = Fake::default();
        let symbols: Vec<String> = (0..10).map(|i| format!("f{i}")).collect();
        let refs: Vec<&str> = symbols.iter().map(String::as_str).collect();
        for s in &symbols {
            fake.facts.insert(s.clone(), Looked2::Facts(function(1)));
        }
        let mut discovery = Discovery::new(DEFAULT_BUDGET, 2, 4);
        discovery.refresh(&mut fake, &keep(&refs), None);
        fake.looks.clear();
        fake.pauses = 0;
        fake.changes = None;
        assert!(!discovery.changed(&mut fake));
        assert_eq!(fake.looks.len(), 2, "a slice of 4 in looks of 2");
        assert_eq!(fake.pauses, 1, "the GIL is offered between looks");
        assert!(!discovery.changed(&mut fake));
        assert!(!discovery.changed(&mut fake));
        assert_eq!(fake.looks.concat().len(), 10, "every target, each once");
    }

    #[test]
    fn reported_targets_are_served_first_come_so_new_reports_cannot_starve_one() {
        let mut fake = Fake::default();
        for s in ["a", "b", "c"] {
            fake.facts.insert(s.into(), Looked2::Facts(function(1)));
        }
        let mut discovery = Discovery::new(DEFAULT_BUDGET, 1, 1);
        discovery.refresh(&mut fake, &keep(&["a", "b", "c"]), None);
        fake.looks.clear();
        fake.changes = Some(vec![name("a"), name("b")]);
        discovery.changed(&mut fake);
        fake.changes = Some(vec![name("c"), name("a")]);
        discovery.changed(&mut fake);
        discovery.changed(&mut fake);
        assert_eq!(
            fake.looks,
            [
                vec!["a".to_owned()],
                vec!["b".to_owned()],
                vec!["c".to_owned()]
            ]
        );
    }

    #[test]
    fn a_target_changed_finds_changed_is_looked_at_by_the_next_pass() {
        let mut fake = Fake::default();
        fake.facts.insert("f".into(), Looked2::Facts(function(1)));
        let mut discovery = Discovery::default();
        discovery.refresh(&mut fake, &keep(&["f"]), None);
        fake.facts.insert("f".into(), Looked2::Facts(function(2)));
        fake.changes = Some(vec![name("f")]);
        assert!(discovery.changed(&mut fake));
        fake.looks.clear();
        assert_eq!(
            discovery.refresh(&mut fake, &keep(&["f"]), None),
            [name("f")]
        );
        assert_eq!(fake.looks, [vec!["f".to_owned()]]);
    }

    #[test]
    fn a_timed_look_fills_its_time_growing_at_most_fourfold_and_shrinking_at_once() {
        let ms = Duration::from_millis;
        // Cheap: grows fourfold a look, up to the most one look takes.
        assert_eq!(next_look(64, Duration::ZERO, 64, false), 256);
        assert_eq!(next_look(4096, Duration::ZERO, 4096, false), MAX_LOOK);
        // 64 targets in 0.5 ms: 102 fill 0.8 ms; in 0.1 ms, 512 would, but fourfold is 256.
        assert_eq!(next_look(64, Duration::from_micros(500), 64, false), 102);
        assert_eq!(next_look(64, Duration::from_micros(100), 64, false), 256);
        // 64 targets in 2 ms: 25 fill 0.8 ms, at once.
        assert_eq!(next_look(64, ms(2), 64, false), 25);
        // Never fewer than the least.
        assert_eq!(next_look(64, ms(500), 64, false), MIN_LOOK);
        // A look that ran out of budget halves.
        assert_eq!(next_look(1024, Duration::ZERO, 1024, true), 512);
        // A short look never grows the size, and shrinks it only if it ran over time.
        assert_eq!(next_look(1, Duration::ZERO, 64, false), 64);
        assert_eq!(next_look(3, Duration::from_micros(300), 1024, false), 1024);
        assert_eq!(next_look(10, ms(1), 1024, false), MIN_LOOK);
        assert_eq!(next_look(0, Duration::ZERO, 64, false), 64);
    }

    #[test]
    fn the_installers_discovery_sizes_looks_by_time() {
        let symbols = many(1000);
        let refs: Vec<&str> = symbols.iter().map(String::as_str).collect();
        let mut fake = Fake::default();
        let mut discovery = Discovery::default();
        discovery.refresh(&mut fake, &keep(&refs), None);
        // The first look takes 64; each next is sized from the last (which a busy machine can
        // slow, so only the shape is asserted): every target once, in order, in growing looks.
        let sizes: Vec<usize> = fake.looks.iter().map(Vec::len).collect();
        assert_eq!(sizes.first(), Some(&64));
        assert_eq!(fake.looks.concat(), symbols);
        assert_eq!(fake.pauses, sizes.len() - 1);
        let mut fake = Fake::default();
        let mut discovery = Discovery::default();
        discovery.refresh(&mut fake, &keep(&["a"]), None);
        assert!(!discovery.unreached());
    }

    #[test]
    fn selecting_shares_the_names_a_look_read() {
        let mut fake = Fake::default();
        let mut facts = function(1);
        let locals: Vec<String> = (0..90_000).map(|i| format!("v{i}")).collect();
        facts.names = Arc::new(crate::selection::Names::new(
            Vec::new(),
            locals,
            false,
            false,
        ));
        fake.facts.insert("f".into(), Looked2::Facts(facts));
        let mut discovery = Discovery::default();
        discovery.refresh(&mut fake, &keep(&["f"]), None);
        let first = discovery.facts("app", "f");
        let second = discovery.facts("app", "f");
        assert!(
            Arc::ptr_eq(&first.names, &second.names),
            "no copy per selection"
        );
        assert!(first.names.has_local("v89999") && !first.names.has_local("w"));
    }

    #[test]
    fn targets_nothing_offers_any_more_are_forgotten() {
        let mut fake = Fake::default();
        fake.facts.insert("f".into(), Looked2::Facts(function(1)));
        fake.facts.insert("g".into(), Looked2::Facts(function(2)));
        let mut discovery = Discovery::default();
        discovery.refresh(&mut fake, &keep(&["f", "g"]), None);
        discovery.refresh(&mut fake, &keep(&["f"]), None);
        assert_eq!(fake.forgotten, Some(vec![name("g")]));
        assert_eq!(discovery.facts("app", "g").state, State::Pending);
    }

    /// Proves nothing lasting while `failing`, as a host audit hook refusing every compile would.
    struct Flaky {
        failing: bool,
    }

    impl Prover for Flaky {
        fn prove(&mut self, _: &str, _: &str, _: (usize, u32), _: &str) -> Proof {
            if self.failing {
                Proof::Transient
            } else {
                Proof::Proved
            }
        }
    }

    #[test]
    fn a_failure_that_never_ends_keeps_being_retried_with_backoff() {
        let (mut fake, mut discovery) = settled(&["f"], 64, 256);
        let versions = [interior("f")];
        let offered = [OfferedObservation {
            enabled: true,
            versions: &versions,
        }];
        let mut prover = Flaky { failing: true };
        discovery.run(&mut fake, &offered, &mut prover);
        let mut runs = Vec::new();
        for tick in 1..=300 {
            if discovery.changed(&mut fake) {
                runs.push(tick);
                let reports = discovery.run(&mut fake, &offered, &mut prover);
                assert_eq!(reports[0].code, Some("install_failed"));
            }
        }
        // Three quick retries, then every 2, 4, ... passes, up to every 64, and never stopping.
        assert_eq!(runs[..3], [1, 2, 3]);
        let gaps: Vec<i32> = runs[2..].windows(2).map(|w| w[1] - w[0]).collect();
        assert_eq!(gaps[..6], [2, 4, 8, 16, 32, 64]);
        assert!(gaps[6..].iter().all(|gap| *gap == 64));
        assert!(*runs.last().unwrap() > 300 - 64);
        assert_eq!(discovery.slow_retries, 1);
        assert!(discovery.retrying_slowly());
        prover.failing = false;
        while !discovery.changed(&mut fake) {}
        let reports = discovery.run(&mut fake, &offered, &mut prover);
        assert_eq!(reports[0].outcome, "selected");
        assert!(!discovery.retrying_slowly());
        assert!(!discovery.changed(&mut fake));
    }

    #[test]
    fn run_selects_from_what_the_pass_found() {
        let mut fake = Fake::default();
        fake.facts.insert("f".into(), Looked2::Facts(function(1)));
        let versions = [version("missing"), version("f")];
        let offered = [OfferedObservation {
            enabled: true,
            versions: &versions,
        }];
        let mut discovery = Discovery::default();
        let reports = discovery.run(&mut fake, &offered, &mut NoProver);
        assert_eq!(reports[0].outcome, "selected");
        assert_eq!(reports[0].selected_index, Some(1));
        assert!(!discovery.changed(&mut fake));
    }

    /// A fake with functions at every symbol, settled by a first pass over them.
    fn settled(symbols: &[&str], chunk: usize, slice: usize) -> (Fake, Discovery) {
        let mut fake = Fake::default();
        for (generation, symbol) in symbols.iter().enumerate() {
            fake.facts
                .insert((*symbol).to_owned(), Looked2::Facts(function(generation)));
        }
        let mut discovery = Discovery::new(DEFAULT_BUDGET, chunk, slice);
        discovery.refresh(&mut fake, &keep(symbols), None);
        assert!(!discovery.changed(&mut fake));
        fake.looks.clear();
        fake.pauses = 0;
        fake.paces = 0;
        fake.offers_if_due = 0;
        (fake, discovery)
    }

    fn failing<T>(body: impl FnOnce() -> T) {
        let _panics = crate::cpython::guard::panicking_test();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
        assert!(result.is_err(), "the look was meant to fail");
    }

    #[test]
    fn nothing_changed_looks_at_nothing() {
        let (mut fake, mut discovery) = settled(&["a", "b", "c"], 64, 256);
        for _ in 0..3 {
            assert!(!discovery.changed(&mut fake));
        }
        assert!(fake.looks.is_empty());
    }

    #[test]
    fn only_the_targets_a_change_reached_are_looked_at() {
        let (mut fake, mut discovery) = settled(&["a", "b", "c"], 64, 256);
        // Reported, same code: one look at that target only, nothing changed.
        fake.changes = Some(vec![name("b")]);
        assert!(!discovery.changed(&mut fake));
        assert_eq!(fake.looks, [vec!["b".to_owned()]]);
        // Reported with other code, then no longer a function: a pass is due until one succeeds.
        fake.facts.insert("b".into(), Looked2::Facts(function(9)));
        fake.changes = Some(vec![name("b")]);
        assert!(discovery.changed(&mut fake));
        assert!(discovery.changed(&mut fake));
        discovery.refresh(&mut fake, &keep(&["a", "b", "c"]), None);
        fake.facts.insert(
            "b".into(),
            Looked2::Facts(Facts::without(State::Unsupported, None)),
        );
        fake.changes = Some(vec![name("b")]);
        assert!(discovery.changed(&mut fake));
    }

    #[test]
    fn a_change_that_may_have_been_missed_looks_at_every_target() {
        let (mut fake, mut discovery) = settled(&["a", "b", "c"], 64, 256);
        fake.changes = None;
        assert!(!discovery.changed(&mut fake));
        assert_eq!(fake.looks.concat(), ["a", "b", "c"]);
    }

    #[test]
    fn a_pending_target_that_resolves_asks_for_a_pass() {
        let mut fake = Fake::default();
        let mut discovery = Discovery::default();
        discovery.refresh(&mut fake, &keep(&["late"]), None);
        assert!(!discovery.changed(&mut fake));
        fake.facts
            .insert("late".into(), Looked2::Facts(function(1)));
        fake.changes = Some(vec![name("late")]);
        assert!(discovery.changed(&mut fake));
    }

    #[test]
    fn a_target_a_look_did_not_reach_asks_for_a_pass() {
        let (mut fake, mut discovery) = settled(&["a"], 64, 256);
        fake.facts.insert("a".into(), Looked2::Deferred);
        fake.changes = Some(vec![name("a")]);
        assert!(discovery.changed(&mut fake));
    }

    #[test]
    fn a_target_that_now_faults_asks_for_a_pass() {
        let (mut fake, mut discovery) = settled(&["a"], 64, 256);
        fake.facts.insert(
            "a".into(),
            Looked2::Facts(Facts::without(State::Fault, None)),
        );
        fake.changes = Some(vec![name("a")]);
        assert!(discovery.changed(&mut fake));
    }

    #[test]
    fn a_failed_pass_or_a_fault_is_always_looked_at_again() {
        let mut fake = Fake::default();
        fake.facts.insert(
            "a".into(),
            Looked2::Facts(Facts::without(State::Fault, None)),
        );
        let mut discovery = Discovery::default();
        discovery.refresh(&mut fake, &keep(&["a"]), None);
        for _ in 0..3 {
            assert!(discovery.changed(&mut fake), "a fault keeps a pass due");
        }
        fake.looks.clear();
        discovery.refresh(&mut fake, &keep(&["a"]), None);
        assert_eq!(
            fake.looks,
            [vec!["a".to_owned()]],
            "the faulty target is looked at again"
        );
        fake.facts.insert("a".into(), Looked2::Facts(function(1)));
        discovery.refresh(&mut fake, &keep(&["a"]), None);
        assert!(!discovery.changed(&mut fake));
        fake.fail_at = Some(0);
        fake.changes = Some(vec![name("a")]);
        failing(|| discovery.refresh(&mut fake, &keep(&["a"]), None));
        discovery.failed(&mut fake, &keep(&["a"]));
        assert!(
            discovery.changed(&mut fake),
            "a failed pass keeps a pass due"
        );
    }

    #[test]
    fn a_pass_that_fails_after_one_succeeded_is_followed_by_another() {
        let (mut fake, mut discovery) = settled(&["a"], 64, 256);
        fake.fail_at = Some(0);
        fake.changes = Some(vec![name("a")]);
        failing(|| discovery.refresh(&mut fake, &keep(&["a"]), None));
        discovery.failed(&mut fake, &keep(&["a"]));
        assert!(discovery.changed(&mut fake));
        discovery.refresh(&mut fake, &keep(&["a"]), None);
        assert!(!discovery.changed(&mut fake));
    }

    #[test]
    fn a_pass_takes_the_changes_before_it_looks_and_keeps_only_offered_targets() {
        let (mut fake, mut discovery) = settled(&["a", "b"], 64, 256);
        fake.changes = Some(vec![name("b"), name("gone")]);
        discovery.refresh(&mut fake, &keep(&["a", "b"]), None);
        assert_eq!(fake.looks, [vec!["b".to_owned()]]);
        // The reports were taken: the next pass looks at nothing.
        fake.looks.clear();
        discovery.refresh(&mut fake, &keep(&["a", "b"]), None);
        assert!(fake.looks.is_empty());
    }

    #[test]
    fn a_pass_told_which_targets_are_new_does_not_scan_the_rest() {
        let (mut fake, mut discovery) = settled(&["a", "b"], 64, 256);
        fake.facts.insert("c".into(), Looked2::Facts(function(3)));
        let new = [name("c")];
        let changed = discovery.refresh(&mut fake, &keep(&["a", "b", "c"]), Some(&new));
        assert_eq!(changed, [name("c")]);
        assert_eq!(fake.looks, [vec!["c".to_owned()]]);
    }

    #[test]
    fn a_first_pass_looks_in_short_looks_with_the_gil_offered_between() {
        let mut fake = Fake::default();
        let symbols: Vec<String> = (0..10).map(|i| format!("f{i}")).collect();
        let refs: Vec<&str> = symbols.iter().map(String::as_str).collect();
        let mut discovery = Discovery::new(DEFAULT_BUDGET, 4, 256);
        discovery.refresh(&mut fake, &keep(&refs), None);
        assert_eq!(
            fake.looks.iter().map(Vec::len).collect::<Vec<_>>(),
            [4, 4, 2]
        );
        assert_eq!(fake.pauses, 2);
    }

    #[test]
    fn a_pass_that_fails_partway_still_reports_what_its_earlier_looks_found() {
        let (mut fake, mut discovery) = settled(&["a", "b"], 1, 256);
        fake.facts.insert("a".into(), Looked2::Facts(function(9)));
        fake.changes = Some(vec![name("a"), name("b")]);
        fake.fail_at = Some(1);
        failing(|| discovery.refresh(&mut fake, &keep(&["a", "b"]), None));
        discovery.failed(&mut fake, &keep(&["a", "b"]));
        // `a`'s facts are already current; the next pass returns its change anyway.
        let changed = discovery.refresh(&mut fake, &keep(&["a", "b"]), None);
        assert!(changed.contains(&name("a")));
    }

    #[test]
    fn a_new_target_deferred_before_a_later_look_fails_is_looked_at_again() {
        let (mut fake, mut discovery) = settled(&["a"], 1, 256);
        fake.facts.insert("n".into(), Looked2::Deferred);
        fake.facts.insert("m".into(), Looked2::Facts(function(6)));
        // Looks, one target each: `a` (reported), `n` (new, deferred), `m` (new): that one fails.
        fake.changes = Some(vec![name("a")]);
        fake.fail_at = Some(2);
        let offered = keep(&["a", "n", "m"]);
        failing(|| discovery.refresh(&mut fake, &offered, None));
        discovery.failed(&mut fake, &offered);
        assert_eq!(fake.looks, [vec!["a".to_owned()], vec!["n".to_owned()]]);
        fake.facts.insert("n".into(), Looked2::Facts(function(5)));
        fake.looks.clear();
        let changed = discovery.refresh(&mut fake, &offered, None);
        assert_eq!(fake.looks.first(), Some(&vec!["n".to_owned()]));
        assert!(changed.contains(&name("n")) && changed.contains(&name("m")));
    }

    #[test]
    fn failing_passes_forget_targets_nothing_offers() {
        let (mut fake, mut discovery) = settled(&["a", "b"], 64, 256);
        fake.fail_at = Some(0);
        fake.changes = Some(vec![name("a")]);
        failing(|| discovery.refresh(&mut fake, &keep(&["a"]), None));
        discovery.failed(&mut fake, &keep(&["a"]));
        assert_eq!(fake.forgotten, Some(vec![name("b")]));
        assert_eq!(discovery.facts("app", "b").state, State::Pending);
    }

    #[test]
    fn a_sweep_keeps_its_place_so_repeated_reports_cannot_starve_it() {
        let (mut fake, mut discovery) = settled(&["a", "b", "c"], 1, 1);
        fake.changes = None;
        let mut swept = Vec::new();
        for _ in 0..4 {
            discovery.changed(&mut fake);
            swept.extend(fake.looks.drain(..).flatten());
            // `a` is reported again before every call.
            fake.changes = Some(vec![name("a")]);
        }
        assert_eq!(swept, ["a", "b", "c", "a"]);
    }

    #[test]
    fn a_report_made_during_a_sweep_waits_its_first_come_place() {
        let (mut fake, mut discovery) = settled(&["a", "b", "c"], 1, 1);
        fake.changes = None;
        discovery.changed(&mut fake);
        // `a` was swept; reported now, it waits behind what the sweep still owes.
        fake.changes = Some(vec![name("a")]);
        for _ in 0..3 {
            discovery.changed(&mut fake);
        }
        assert_eq!(fake.looks.concat(), ["a", "b", "c", "a"]);
    }

    #[test]
    fn a_reported_target_is_looked_at_next_call_when_no_more_than_a_slice_waits() {
        let (mut fake, mut discovery) = settled(&["a", "b", "c"], 1, 2);
        fake.changes = Some(vec![name("b"), name("c")]);
        discovery.changed(&mut fake);
        assert_eq!(fake.looks.concat(), ["b", "c"]);
    }

    fn interior(symbol: &str) -> Offered {
        requirements(&json!({"target": {"module": "app", "symbol": symbol},
                             "at": {"event": "location", "line": 3}}))
        .map(Arc::new)
        .map_err(|_| Unreadable)
    }

    struct Answers(Vec<Proof>);

    impl Prover for Answers {
        fn prove(&mut self, _: &str, _: &str, _: (usize, u32), _: &str) -> Proof {
            if self.0.is_empty() {
                Proof::Proved
            } else {
                self.0.remove(0)
            }
        }
    }

    #[test]
    fn code_that_changed_under_an_interior_proof_is_selected_again() {
        let (mut fake, mut discovery) = settled(&["f"], 64, 256);
        let versions = [interior("f")];
        let offered = [OfferedObservation {
            enabled: true,
            versions: &versions,
        }];
        let reports = discovery.run(&mut fake, &offered, &mut Answers(vec![Proof::Transient]));
        assert_eq!(reports[0].code, Some("install_failed"));
        assert!(discovery.changed(&mut fake), "nothing lasting was learned");
        let reports = discovery.run(&mut fake, &offered, &mut Answers(vec![Proof::Proved]));
        assert_eq!(reports[0].outcome, "selected");
        assert!(!discovery.changed(&mut fake));
    }

    #[test]
    fn an_interior_proof_that_refuses_is_not_selected_again() {
        let (mut fake, mut discovery) = settled(&["f"], 64, 256);
        let versions = [interior("f")];
        let offered = [OfferedObservation {
            enabled: true,
            versions: &versions,
        }];
        let refusal = Proof::Refused("source_code_mismatch".to_owned());
        let reports = discovery.run(&mut fake, &offered, &mut Answers(vec![refusal]));
        assert_eq!(reports[0].code, Some("source_code_mismatch"));
        assert!(!discovery.changed(&mut fake));
    }

    fn offered_at(symbols: &[String]) -> Vec<[Offered; 1]> {
        symbols.iter().map(|s| [version(s)]).collect()
    }

    fn many(count: usize) -> Vec<String> {
        (0..count).map(|i| format!("f{i}")).collect()
    }

    #[test]
    fn a_first_pass_that_looks_at_everything_owes_no_sweep() {
        let symbols = many(1000);
        let refs: Vec<&str> = symbols.iter().map(String::as_str).collect();
        let mut fake = Fake::default();
        for (generation, s) in symbols.iter().enumerate() {
            fake.facts
                .insert(s.clone(), Looked2::Facts(function(generation)));
        }
        // Nothing could say what changed before anything was watched.
        fake.changes = None;
        let mut discovery = Discovery::default();
        assert_eq!(discovery.refresh(&mut fake, &keep(&refs), None).len(), 1000);
        fake.looks.clear();
        fake.facts
            .insert("f999".into(), Looked2::Facts(function(99_999)));
        fake.changes = Some(vec![name("f999")]);
        assert!(discovery.changed(&mut fake));
        assert_eq!(fake.looks, [vec!["f999".to_owned()]]);
    }

    #[test]
    fn a_pass_mid_sweep_looks_at_what_was_reported_not_the_sweep() {
        let symbols = many(1000);
        let refs: Vec<&str> = symbols.iter().map(String::as_str).collect();
        let (mut fake, mut discovery) = settled(&refs, 64, 256);
        fake.changes = None;
        assert!(
            !discovery.changed(&mut fake),
            "the sweep has begun: 256 of 1,000"
        );
        fake.looks.clear();
        fake.changes = Some(vec![name("f999")]);
        assert!(discovery.refresh(&mut fake, &keep(&refs), None).is_empty());
        assert_eq!(fake.looks, [vec!["f999".to_owned()]]);
        // The sweep goes on where it was, a slice a call.
        fake.looks.clear();
        assert!(!discovery.changed(&mut fake));
        assert_eq!(fake.looks.concat().len(), 256);
        assert_eq!(
            fake.looks.concat().first().map(String::as_str),
            Some("f256")
        );
    }

    #[test]
    fn a_pass_clears_what_was_owed_a_look_and_leaves_a_sweep_to_go_on() {
        let symbols = many(1000);
        let refs: Vec<&str> = symbols.iter().map(String::as_str).collect();
        let (mut fake, mut discovery) = settled(&refs, 64, 256);
        let versions = offered_at(&symbols);
        let offered: Vec<OfferedObservation<'_>> = versions
            .iter()
            .map(|v| OfferedObservation {
                enabled: true,
                versions: v,
            })
            .collect();
        fake.changes = Some(vec![name("f5")]);
        discovery.run(&mut fake, &offered, &mut NoProver);
        assert_eq!(fake.looks, [vec!["f5".to_owned()]]);
        fake.looks.clear();
        assert!(!discovery.changed(&mut fake));
        assert!(fake.looks.is_empty());
        // A sweep already begun goes on a slice a call: a pass looks only at what it is owed.
        fake.changes = None;
        assert!(!discovery.changed(&mut fake));
        fake.looks.clear();
        discovery.run(&mut fake, &offered, &mut NoProver);
        assert!(fake.looks.is_empty());
        assert!(!discovery.changed(&mut fake));
        assert_eq!(fake.looks.concat().len(), 256);
    }

    #[test]
    fn a_first_report_for_a_refused_target_is_served_however_many_others_follow() {
        let mut symbols = many(256);
        symbols.push("repaired".to_owned());
        let refs: Vec<&str> = symbols.iter().map(String::as_str).collect();
        let mut fake = Fake::default();
        for (generation, s) in symbols.iter().enumerate() {
            fake.facts
                .insert(s.clone(), Looked2::Facts(function(generation)));
        }
        fake.facts.insert(
            "repaired".into(),
            Looked2::Facts(Facts::without(State::Unsupported, None)),
        );
        let mut discovery = Discovery::default();
        discovery.refresh(&mut fake, &keep(&refs), None);
        assert!(!discovery.changed(&mut fake));
        fake.facts
            .insert("repaired".into(), Looked2::Facts(function(999)));
        let others: Vec<Name> = symbols[..256].iter().map(|s| name(s)).collect();
        let mut reported = others.clone();
        reported.push(name("repaired"));
        fake.changes = Some(reported);
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push(discovery.changed(&mut fake));
            // Reported again, unchanged, on every call.
            fake.changes = Some(others.clone());
        }
        // Served by the second call: ceil(257 / 256).
        assert_eq!(seen, [false, true, true]);
    }

    #[test]
    fn a_failing_pass_reports_every_observation() {
        let _panics = crate::cpython::guard::panicking_test();
        let mut fake = Fake::default();
        fake.facts.insert("f".into(), Looked2::Facts(function(1)));
        fake.fail_at = Some(0);
        let enabled = [version("f")];
        let offered = [
            OfferedObservation {
                enabled: true,
                versions: &enabled,
            },
            OfferedObservation {
                enabled: false,
                versions: &enabled,
            },
            OfferedObservation {
                enabled: true,
                versions: &[],
            },
        ];
        let mut discovery = Discovery::default();
        let reports = discovery.run(&mut fake, &offered, &mut NoProver);
        let outcomes: Vec<_> = reports.iter().map(|r| (r.outcome, r.code)).collect();
        assert_eq!(
            outcomes,
            [
                ("unavailable", Some("install_failed")),
                ("stopped", None),
                ("no_offered_version", None),
            ]
        );
        assert_eq!(
            reports[0].candidates[0].detail.as_deref(),
            Some("target discovery failed")
        );
        assert!(
            discovery.changed(&mut fake),
            "a failed pass keeps a pass due"
        );
    }

    #[test]
    fn a_deferred_target_never_found_is_pending() {
        let mut fake = Fake::default();
        fake.facts
            .insert("f".into(), Looked2::DeferredBecause("layout check"));
        let versions = [version("f")];
        let offered = [OfferedObservation {
            enabled: true,
            versions: &versions,
        }];
        let reports = Discovery::default().run(&mut fake, &offered, &mut NoProver);
        assert_eq!(
            (reports[0].outcome, reports[0].code),
            ("pending", Some("pending_import"))
        );
        assert_eq!(
            reports[0].candidates[0].detail.as_deref(),
            Some("layout check")
        );
    }

    /// Every item of each loop that grows with the targets is paced, counted exactly, so a loop
    /// that stops pacing lowers its case's count: the reports or the sweep queued (1,000); the
    /// reports taken, filtered, deduplicated, freed and their looks' results filed (5 × 1,000);
    /// the known targets checked and the 990 forgotten freed; a first pass's gathering,
    /// deduplication, results filed, changes collected, owed set cleared (keys and order) and
    /// batch freed.
    #[test]
    fn bookkeeping_that_grows_with_the_targets_is_paced() {
        let symbols = many(1000);
        let refs: Vec<&str> = symbols.iter().map(String::as_str).collect();
        let reported: Vec<Name> = refs.iter().map(|s| name(s)).collect();
        // A burst of reports, as a module reload gives: queued paced, then a slice looked at.
        let (mut fake, mut discovery) = settled(&refs, 64, 1);
        fake.changes = Some(reported.clone());
        discovery.changed(&mut fake);
        assert_eq!(fake.paces, 1000, "queuing the reports");
        // A sweep queues every target.
        let (mut fake, mut discovery) = settled(&refs, 64, 1);
        fake.changes = None;
        discovery.changed(&mut fake);
        assert_eq!(fake.paces, 1000, "queuing the sweep");
        // A pass told of every target reported: taking the reports.
        let (mut fake, mut discovery) = settled(&refs, 64, 256);
        fake.changes = Some(reported);
        discovery.refresh(&mut fake, &keep(&refs), Some(&[]));
        assert_eq!(fake.paces, 5000, "taking the reports");
        // Forgetting all but ten: the known targets, then what is freed.
        let (mut fake, mut discovery) = settled(&refs, 64, 256);
        discovery.refresh(&mut fake, &keep(&refs[..10]), Some(&[]));
        assert_eq!(fake.paces, 1990, "forgetting");
        assert_eq!(fake.forgotten.map(|gone| gone.len()), Some(990));
        // A first pass gathers, dedupes, collects what changed and frees each of them.
        let mut fake = Fake::default();
        Discovery::default().refresh(&mut fake, &keep(&refs), None);
        assert_eq!(fake.paces, 8000, "a first pass");
        assert_eq!(fake.offers_if_due, 1, "once before the first look");
    }
}
