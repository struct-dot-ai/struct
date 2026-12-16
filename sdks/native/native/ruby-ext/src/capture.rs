//! The prepared Ruby boundary. Only the main Ractor can touch the plan or the staging queue.
//! An admitted call keeps only the plan's immediate integer generation while its body runs.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::os::raw::c_int;
use std::sync::atomic::{AtomicPtr, Ordering};

use magnus::{
    prelude::*,
    rb_sys::{AsRawValue, FromRawValue},
    Error, RArray, RHash, RModule, Ruby, Value,
};
use rb_sys::{ruby_value_type, VALUE};
use struct_capture_core::{ElapsedClock, SuspendAwareClock};
use struct_delivery_core::fork;
use struct_observation_core::{guard::contain, wall_clock::unix_now_ns};

const SITE_LIMIT: usize = 16_384;
const QUEUE_LIMIT: usize = 16_384;
const ARGUMENT_LIMIT: usize = 8;
const NIL: VALUE = rb_sys::Qnil as VALUE;
const FALSE: VALUE = rb_sys::Qfalse as VALUE;
const TRUE: VALUE = rb_sys::Qtrue as VALUE;

static MAIN_KEY: AtomicPtr<rb_sys::rb_ractor_local_key_struct> =
    AtomicPtr::new(std::ptr::null_mut());
static CAPTURE: MainRactor = MainRactor(RefCell::new(State {
    fork_generation: None,
    generation: 0,
    plan: None,
    queue: VecDeque::new(),
    queue_full: 0,
    #[cfg(feature = "test-surface")]
    barrier: None,
}));

struct MainRactor(RefCell<State>);

// SAFETY: `with_state` exposes this only while the main Ractor holds its VM lock; no references
// leave that call. The test barrier and all Ruby allocations run after releasing the borrow.
unsafe impl Sync for MainRactor {}

fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> Option<T> {
    let key = MAIN_KEY.load(Ordering::Acquire);
    if key.is_null() {
        return None;
    }
    // SAFETY: a CRuby entry point holds the current Ractor's lock; an unset key reads as nil.
    if unsafe { rb_sys::rb_ractor_local_storage_value(key) } != TRUE {
        return None;
    }
    let mut state = CAPTURE.0.try_borrow_mut().ok()?;
    Some(f(&mut state))
}

#[derive(PartialEq, Eq)]
struct Rule {
    site: usize,
    entry_until: u64,
    arguments: [Grants; ARGUMENT_LIMIT],
    produced_until: u64,
    value: Grants,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Grants {
    raw_until: u64,
    count_until: u64,
}

impl Grants {
    fn parse(value: Value, phase_until: u64) -> Option<Self> {
        let pair = RArray::from_value(value)?;
        if pair.len() != 2 {
            return None;
        }
        let raw_until = grant(pair.entry::<Value>(0).ok()?.as_raw())?;
        let count_until = grant(pair.entry::<Value>(1).ok()?.as_raw())?;
        (raw_until <= phase_until && count_until <= phase_until).then_some(Self {
            raw_until,
            count_until,
        })
    }
}

#[derive(Default)]
struct Reads {
    raw: u8,
    count: u8,
}

impl Reads {
    fn select(&mut self, index: usize, grants: Grants, now: u64) {
        self.raw |= u8::from(now < grants.raw_until) << index;
        self.count |= u8::from(now < grants.count_until) << index;
    }
}

struct Plan {
    ticket: VALUE,
    expiry_ns: u64,
    clock: SuspendAwareClock,
    rules: Vec<Rule>,
    paused: bool,
}

impl Plan {
    fn live_time(&self) -> Option<u64> {
        let now = self.clock.now_ns();
        (now < self.expiry_ns).then_some(now)
    }

    fn rule(&self, site: usize) -> Option<&Rule> {
        let index = self
            .rules
            .binary_search_by_key(&site, |rule| rule.site)
            .ok()?;
        self.rules.get(index)
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum Phase {
    Entry = 1,
    Return = 2,
}

#[derive(Clone, Copy)]
enum Field {
    Unread,
    Nil,
    False,
    True,
    Integer(i64),
    IntOutOfRange,
    Other,
    Count(i64),
    CountOutOfRange,
}

impl Field {
    fn read(value: VALUE, raw: bool, count: bool) -> Self {
        if count {
            if let Some(items) = crate::access::collection_count(value) {
                return i64::try_from(items).map_or(Self::CountOutOfRange, Self::Count);
            }
        }
        if !raw {
            return if count { Self::Other } else { Self::Unread };
        }
        match value {
            NIL => Self::Nil,
            FALSE => Self::False,
            TRUE => Self::True,
            _ if is_integer(value) => {
                crate::access::integer(value).map_or(Self::IntOutOfRange, Self::Integer)
            }
            _ => Self::Other,
        }
    }

    fn to_ruby(self, ruby: &Ruby) -> Result<RArray, Error> {
        let code = match self {
            Self::Unread => 0,
            Self::Nil => 1,
            Self::False => 2,
            Self::True => 3,
            Self::Integer(_) => 4,
            Self::IntOutOfRange => 5,
            Self::Other => 6,
            Self::Count(_) => 7,
            Self::CountOutOfRange => 8,
        };
        let number = match self {
            Self::Integer(value) | Self::Count(value) => Some(value),
            _ => None,
        };
        let row = ruby.ary_new_capa(if number.is_some() { 2 } else { 1 });
        row.push(code)?;
        if let Some(number) = number {
            row.push(number)?;
        }
        Ok(row)
    }
}

struct Record {
    site: usize,
    generation: i64,
    phase: Phase,
    timestamp_ns: u64,
    fields: [Field; ARGUMENT_LIMIT],
    count: usize,
}

struct State {
    fork_generation: Option<u64>,
    generation: i64,
    plan: Option<Plan>,
    queue: VecDeque<Record>,
    queue_full: u64,
    #[cfg(feature = "test-surface")]
    barrier: Option<(usize, u8, crate::test_surface::Barrier)>,
}

impl State {
    fn owns_process(&self) -> bool {
        self.fork_generation == Some(fork::generation())
    }

    fn enqueue(&mut self, site: usize, phase: Phase, reads: Reads, values: &[Value]) {
        if self.queue.len() >= QUEUE_LIMIT {
            self.queue_full = self.queue_full.saturating_add(1);
            return;
        }
        let Some(timestamp_ns) = unix_now_ns() else {
            return;
        };
        let mut fields = [Field::Unread; ARGUMENT_LIMIT];
        for (index, (field, value)) in fields.iter_mut().zip(values).enumerate() {
            let bit = 1 << index;
            *field = Field::read(value.as_raw(), reads.raw & bit != 0, reads.count & bit != 0);
        }
        self.queue.push_back(Record {
            site,
            generation: self.generation,
            phase,
            timestamp_ns,
            fields,
            count: values.len(),
        });
    }

    fn enter(&mut self, site: usize, arguments: &[Value]) -> Option<VALUE> {
        let plan = self.plan.as_ref().filter(|plan| !plan.paused)?;
        let rule = plan.rule(site)?;
        if !self.owns_process() {
            return None;
        }
        let now = plan.live_time()?;
        let ticket = plan.ticket;
        if now < rule.entry_until {
            let mut reads = Reads::default();
            for (index, &grants) in rule.arguments.iter().take(arguments.len()).enumerate() {
                reads.select(index, grants, now);
            }
            let _ = contain(|| self.enqueue(site, Phase::Entry, reads, arguments));
        } else if now >= rule.produced_until {
            return None;
        }
        Some(ticket)
    }

    fn returned(&mut self, site: usize, ticket: VALUE, value: Value) {
        let Some(plan) = self.plan.as_ref().filter(|plan| !plan.paused) else {
            return;
        };
        if ticket != plan.ticket || !self.owns_process() {
            return;
        }
        let Some(rule) = plan.rule(site) else {
            return;
        };
        if let Some(now) = plan.live_time().filter(|&now| now < rule.produced_until) {
            let mut reads = Reads::default();
            reads.select(0, rule.value, now);
            let _ = contain(|| {
                self.enqueue(site, Phase::Return, reads, std::slice::from_ref(&value));
            });
        }
    }

    fn clear(&mut self) -> usize {
        self.plan = None;
        let retired = self.queue.len();
        self.queue.clear();
        retired
    }
}

fn fixnum(value: VALUE) -> Option<i64> {
    if !rb_sys::FIXNUM_P(value) {
        return None;
    }
    // SAFETY: a Fixnum; the macro reads its immediate bits.
    Some(unsafe { rb_sys::FIX2LONG(value) })
}

fn is_integer(value: VALUE) -> bool {
    // SAFETY: the value is live; this only reads its built-in type.
    rb_sys::FIXNUM_P(value) || unsafe { rb_sys::RB_TYPE_P(value, ruby_value_type::RUBY_T_BIGNUM) }
}

fn site_id(value: VALUE) -> Option<usize> {
    let site = usize::try_from(fixnum(value)?).ok()?;
    (1..SITE_LIMIT).contains(&site).then_some(site)
}

unsafe extern "C" fn observe_entry(argc: c_int, argv: *const Value, _: Value) -> Value {
    let ticket = (|| {
        let argc = usize::try_from(argc).ok()?;
        if !(1..=ARGUMENT_LIMIT.saturating_add(1)).contains(&argc) {
            return None;
        }
        // SAFETY: this is Ruby's -1-arity callback; `argv` holds `argc` live, borrowed values.
        let (site, arguments) = unsafe { std::slice::from_raw_parts(argv, argc) }.split_first()?;
        let site = site_id(site.as_raw())?;
        let ticket = with_state(|state| state.enter(site, arguments)).flatten();
        #[cfg(feature = "test-surface")]
        test_barrier(site, Phase::Entry);
        ticket
    })();
    // SAFETY: the value is nil or the validated, immediate Fixnum read by `arm`.
    unsafe { Value::from_raw(ticket.unwrap_or(NIL)) }
}

unsafe extern "C" fn observe_return(_: Value, site: Value, ticket: Value, value: Value) -> Value {
    #[cfg(not(feature = "test-surface"))]
    if ticket.as_raw() == NIL {
        return value;
    }
    if let Some(site) = site_id(site.as_raw()) {
        if ticket.as_raw() != NIL {
            let _ = with_state(|state| state.returned(site, ticket.as_raw(), value));
        }
        #[cfg(feature = "test-surface")]
        test_barrier(site, Phase::Return);
    }
    value
}

fn absolute_deadline(value: VALUE) -> Option<u64> {
    if !is_integer(value) {
        return None;
    }
    u64::try_from(crate::access::integer(value)?)
        .ok()
        .filter(|&deadline| deadline > 0)
}

/// The global lease is checked first, so zero is never live and `u64::MAX` lasts until that lease.
fn grant(value: VALUE) -> Option<u64> {
    match value {
        NIL => Some(0),
        TRUE => Some(u64::MAX),
        _ => absolute_deadline(value),
    }
}

fn rules(rows: Value) -> Option<Vec<Rule>> {
    let rows = RArray::from_value(rows)?;
    let len = rows.len();
    if len >= SITE_LIMIT {
        return None;
    }
    let mut rules = Vec::new();
    rules.try_reserve_exact(len).ok()?;
    for index in 0..len {
        let row = RArray::from_value(rows.entry::<Value>(index as isize).ok()?)?;
        if row.len() != 5 {
            return None;
        }
        let at = |i| row.entry::<Value>(i).ok().map(AsRawValue::as_raw);
        let site = site_id(at(0)?)?;
        let entry_until = grant(at(1)?)?;
        let argument_grants = RArray::from_value(row.entry::<Value>(2).ok()?)?;
        let produced_until = grant(at(3)?)?;
        let value = Grants::parse(row.entry::<Value>(4).ok()?, produced_until)?;
        if argument_grants.len() > ARGUMENT_LIMIT {
            return None;
        }
        let mut arguments = [Grants::default(); ARGUMENT_LIMIT];
        for (index, grants) in arguments.iter_mut().take(argument_grants.len()).enumerate() {
            *grants = Grants::parse(
                argument_grants.entry::<Value>(index as isize).ok()?,
                entry_until,
            )?;
        }
        rules.push(Rule {
            site,
            entry_until,
            arguments,
            produced_until,
            value,
        });
    }
    rules.sort_unstable_by_key(|rule| rule.site);
    if rules
        .iter()
        .zip(rules.iter().skip(1))
        .any(|(a, b)| a.site == b.site)
    {
        return None;
    }
    Some(rules)
}

fn arm(generation: Value, expiry: Value, rows: Value) -> bool {
    with_state(|state| {
        let fork_generation = fork::generation();
        if !cfg!(target_os = "linux")
            || !fork::guarded()
            || state
                .fork_generation
                .is_some_and(|owner| owner != fork_generation)
        {
            return false;
        }
        contain(|| {
            let next = fixnum(generation.as_raw()).filter(|&number| number > 0)?;
            let expiry = absolute_deadline(expiry.as_raw())?;
            let clock = SuspendAwareClock::new().ok()?;
            let now = clock.now_ns();
            if now >= expiry || next < state.generation {
                return None;
            }
            let rules = rules(rows)?;
            if next == state.generation {
                let current = state.plan.as_mut()?;
                if current.paused || now >= current.expiry_ns || current.rules != rules {
                    return None;
                }
                current.expiry_ns = expiry;
                return Some(());
            }
            if !rules.is_empty() {
                state
                    .queue
                    .try_reserve_exact(QUEUE_LIMIT.saturating_sub(state.queue.len()))
                    .ok()?;
            }
            state.clear();
            state.fork_generation = Some(fork_generation);
            state.generation = next;
            state.plan = Some(Plan {
                ticket: generation.as_raw(),
                expiry_ns: expiry,
                clock,
                rules,
                paused: false,
            });
            Some(())
        })
        .ok()
        .flatten()
        .is_some()
    })
    .unwrap_or(false)
}

fn clear() -> usize {
    with_state(|state| state.owns_process().then(|| state.clear()))
        .flatten()
        .unwrap_or(0)
}

fn pause() -> bool {
    with_state(|state| {
        if !state.owns_process() {
            return false;
        }
        let Some(plan) = state.plan.as_mut() else {
            return false;
        };
        plan.paused = true;
        true
    })
    .unwrap_or(false)
}

fn take(ruby: &Ruby, limit: Value) -> Result<RArray, Error> {
    let records = with_state(|state| {
        if !state.owns_process() {
            return None;
        }
        state.plan.as_ref()?.live_time()?;
        let limit = usize::try_from(fixnum(limit.as_raw())?).ok()?;
        let count = limit.min(state.queue.len());
        contain(|| state.queue.drain(..count).collect::<Vec<_>>()).ok()
    })
    .flatten()
    .unwrap_or_default();
    let rows = ruby.ary_new_capa(records.len());
    for record in records {
        let fields = ruby.ary_new_capa(record.count);
        for field in record.fields.into_iter().take(record.count) {
            fields.push(field.to_ruby(ruby)?)?;
        }
        rows.push((
            record.site,
            record.generation,
            record.phase as u8,
            record.timestamp_ns,
            fields,
        ))?;
    }
    Ok(rows)
}

fn stats(ruby: &Ruby) -> Result<RHash, Error> {
    let count = with_state(|state| state.owns_process().then_some(state.queue_full))
        .flatten()
        .unwrap_or(0);
    let result = ruby.hash_new();
    result.aset("queue_full", count)?;
    Ok(result)
}

#[cfg(feature = "test-surface")]
pub(crate) fn set_test_barrier(
    site: Value,
    phase: Value,
    barrier: crate::test_surface::Barrier,
) -> bool {
    let site = site_id(site.as_raw());
    let phase = fixnum(phase.as_raw()).and_then(|value| u8::try_from(value).ok());
    with_state(|state| {
        if let (Some(site), Some(phase @ 1..=2)) = (site, phase) {
            if state.owns_process() {
                state.barrier = Some((site, phase, barrier));
                return true;
            }
        }
        false
    })
    .unwrap_or(false)
}

#[cfg(feature = "test-surface")]
fn test_barrier(site: usize, phase: Phase) {
    let barrier = with_state(|state| {
        let (wanted_site, wanted_phase, _) = state.barrier?;
        if wanted_site == site && wanted_phase == phase as u8 && state.owns_process() {
            return state.barrier.take().map(|(_, _, barrier)| barrier);
        }
        None
    })
    .flatten();
    if let Some(barrier) = barrier {
        barrier.pause();
    }
}

pub(crate) fn define(module: RModule) -> Result<(), Error> {
    // SAFETY: the extension initializes from the main Ractor, with the VM lock held. The key
    // marks only that Ractor. All previous method definitions remain Ractor-unsafe.
    unsafe {
        let key = rb_sys::rb_ractor_local_storage_value_newkey();
        rb_sys::rb_ractor_local_storage_value_set(key, TRUE);
        MAIN_KEY.store(key, Ordering::Release);
        rb_sys::rb_ext_ractor_safe(true);
    }
    let result = (|| {
        module.define_singleton_method(
            "observe_entry",
            observe_entry as unsafe extern "C" fn(c_int, *const Value, Value) -> Value,
        )?;
        module.define_singleton_method(
            "observe_return",
            observe_return as unsafe extern "C" fn(Value, Value, Value, Value) -> Value,
        )?;
        module.define_singleton_method("arm_observation_checks", magnus::function!(arm, 3))?;
        module.define_singleton_method("clear_observation_checks", magnus::function!(clear, 0))?;
        module.define_singleton_method("pause_observation_checks", magnus::function!(pause, 0))?;
        module.define_singleton_method("take_observation_records", magnus::function!(take, 1))?;
        module.define_singleton_method("observation_capture_stats", magnus::function!(stats, 0))
    })();
    // SAFETY: reset the definition flag on the initializing Ruby thread, even if a definition failed.
    unsafe { rb_sys::rb_ext_ractor_safe(false) };
    result
}
