//! What a host reports about delivery on its configuration request, from one read: seconds since
//! the last accepted batch and since the last
//! failure, the failure's reason, the start probe's answer, the controller's tick age and metric
//! swap age, and the records refused at admission, by reason. Every host builds its report from
//! these same values. Read from atomics and short locks; no lock a capture takes.

use std::sync::atomic::{AtomicU64, Ordering};

use super::{Delivery, Stats};
use crate::event_queue::{monotonic_nanos, EventQueue, ADMISSION_CAUSES};
use crate::guard;
use crate::metrics::owner::Metrics;

/// One read of an owner's delivery state.
pub struct Status {
    /// Seconds since the controller's last tick; `None` before its first.
    pub tick_age: Option<f64>,
    /// Seconds since the metric tables' last swap; `None` without tables or before one.
    pub swap_age: Option<f64>,
    /// The senders' side, once delivery is configured and its stats could be read.
    pub senders: Option<Senders>,
    /// Records refused at admission, by reason ([`ADMISSION_CAUSES`] order), only those
    /// refused at least once.
    pub refused: Vec<(&'static str, usize)>,
}

/// The senders' side of a [`Status`].
pub struct Senders {
    /// Seconds since the last accepted batch.
    pub ok_age: Option<f64>,
    /// The last failure's reason code (`Reason::code`).
    pub failure: Option<String>,
    /// Seconds since the last failure.
    pub failure_age: Option<f64>,
    /// The start probe's answer: `"ok"`, or the reason code it failed with.
    pub probe: Option<String>,
}

/// Reads an owner's delivery state: `last_tick` is the controller's last tick on
/// [`monotonic_nanos`] (0 before its first), the rest what the owner has started so far.
pub fn status(
    last_tick: &AtomicU64,
    metrics: Option<&Metrics>,
    delivery: Option<&Delivery>,
    queue: Option<&EventQueue>,
) -> Status {
    let now = monotonic_nanos();
    let tick = last_tick.load(Ordering::Relaxed);
    let tick_age = (tick > 0).then(|| now.saturating_sub(tick) as f64 / 1e9);
    let swap_age = metrics
        .and_then(Metrics::last_swap)
        .map(|swap| now.saturating_sub(swap) as f64 / 1e9);
    let senders = delivery
        .and_then(|delivery| guard::contain(|| delivery.stats()).ok())
        .map(|read| senders(&read, monotonic_nanos()));
    let mut refused = Vec::new();
    if let Some(queue) = queue {
        if let Ok(stats) = guard::contain(|| queue.stats()) {
            for cause in ADMISSION_CAUSES {
                if let Some(count) = stats.get(cause).copied().filter(|count| *count > 0) {
                    refused.push((cause, count));
                }
            }
        }
    }
    Status {
        tick_age,
        swap_age,
        senders,
        refused,
    }
}

/// The senders' side from `read`, with ages at `now`, read after it. With a health lane, its
/// sender's answers count as the data senders' do: the most recent success and the most recent
/// failure of either, compared by when they happened.
pub(super) fn senders(read: &Stats, now: u64) -> Senders {
    let lanes = || std::iter::once(read).chain(read.health.as_deref());
    let age = |at: u64| now.saturating_sub(at) as f64 / 1e9;
    let ok_at = lanes().filter_map(|lane| lane.success_at).max();
    let failed = lanes()
        .filter_map(|lane| Some((lane.failure_at?, lane.last_failure?)))
        .max_by_key(|(at, _)| *at);
    Senders {
        ok_age: ok_at.map(age),
        failure: failed.map(|(_, reason)| reason.code()),
        failure_age: failed.map(|(at, _)| age(at)),
        probe: read.probe.map(|answer| match answer {
            Ok(()) => "ok".to_owned(),
            Err(reason) => reason.code(),
        }),
    }
}
