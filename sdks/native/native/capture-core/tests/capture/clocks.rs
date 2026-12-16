//! Expiry mapping against a fake clock, plus sanity checks of the real clocks. A real system
//! suspend can't happen in a test; it stays on the release qualification list as A-Q-05.

use std::cell::Cell;
use std::time::Duration;

use struct_capture_core::{
    check_expiry, ElapsedClock, ExpiryDeadline, ExpiryStatus, MonotonicClock, SuspendAwareClock,
};

struct FakeClock(Cell<u64>);

impl ElapsedClock for FakeClock {
    fn now_ns(&self) -> u64 {
        self.0.get()
    }
}

const SECOND: i64 = 1_000_000_000;
const SERVER_NOW: i64 = 1_793_860_800 * SECOND;

fn deadline(generation: u64, request_started_ns: u64, remaining_s: i64) -> ExpiryDeadline {
    ExpiryDeadline::from_server_times(
        generation,
        request_started_ns,
        SERVER_NOW + remaining_s * SECOND,
        SERVER_NOW,
    )
}

#[test]
fn the_deadline_is_request_start_plus_server_time_remaining() {
    assert_eq!(deadline(1, 100, 60).deadline_ns(), 100 + 60_000_000_000);
    assert_eq!(deadline(1, 100, 60).generation(), 1);
}

#[test]
fn an_expiry_already_past_on_the_server_expires_at_once() {
    assert_eq!(deadline(1, 100, -60).deadline_ns(), 100);
    let clock = FakeClock(Cell::new(100));
    assert_eq!(
        check_expiry(Some(&clock), &deadline(1, 100, -60)),
        ExpiryStatus::Expired
    );
}

#[test]
fn extreme_times_cannot_overflow_or_wrap_into_the_future() {
    let past = ExpiryDeadline::from_server_times(1, 5, i64::MIN, i64::MAX);
    assert_eq!(past.deadline_ns(), 5);
    let far = ExpiryDeadline::from_server_times(1, u64::MAX - 1, i64::MAX, i64::MIN);
    assert_eq!(far.deadline_ns(), u64::MAX);
}

#[test]
fn network_transit_can_only_make_expiry_early() {
    // The request left at 100s and the reply arrived 5s later, saying 60s remain. Measuring
    // from the request's start expires at 160s, 5s before a reply-based reading would.
    let clock = FakeClock(Cell::new(0));
    let started = 100 * SECOND as u64;
    let expiry = deadline(1, started, 60);
    clock.0.set(started + 5 * SECOND as u64);
    assert_eq!(check_expiry(Some(&clock), &expiry), ExpiryStatus::Open);
    clock.0.set(started + 60 * SECOND as u64 - 1);
    assert_eq!(check_expiry(Some(&clock), &expiry), ExpiryStatus::Open);
    clock.0.set(started + 60 * SECOND as u64);
    assert_eq!(check_expiry(Some(&clock), &expiry), ExpiryStatus::Expired);
}

#[test]
fn a_process_resuming_after_the_deadline_finds_it_expired() {
    // A suspend-aware clock jumps forward across suspend, and no capture may run after that.
    let clock = FakeClock(Cell::new(1_000));
    let expiry = deadline(1, 1_000, 60);
    assert_eq!(check_expiry(Some(&clock), &expiry), ExpiryStatus::Open);
    clock.0.set(1_000 + 3_600 * SECOND as u64);
    assert_eq!(check_expiry(Some(&clock), &expiry), ExpiryStatus::Expired);
}

#[test]
fn polling_the_same_generation_can_never_extend_it() {
    let first = deadline(1, 100, 60);
    // A later poll, whose request started later, maps to a later deadline.
    let later_poll = deadline(1, 50 * SECOND as u64, 60);
    assert!(later_poll.deadline_ns() > first.deadline_ns());
    assert_eq!(first.reconcile(later_poll), first);

    // A poll mapping earlier moves it earlier.
    let earlier = deadline(1, 100, 10);
    assert_eq!(first.reconcile(earlier), earlier);
}

#[test]
fn only_a_new_generation_can_extend_and_an_old_one_is_ignored() {
    let first = deadline(2, 100, 60);
    let extended = deadline(3, 100, 600);
    assert_eq!(first.reconcile(extended), extended);

    // A new generation can also shorten it.
    let shortened = deadline(3, 100, 10);
    assert_eq!(first.reconcile(shortened), shortened);

    let stale = deadline(1, 100, 600);
    assert_eq!(first.reconcile(stale), first);
}

#[test]
fn no_reliable_clock_means_temporary_capture_is_unavailable() {
    let expiry = deadline(1, 0, 60);
    assert_eq!(
        check_expiry::<FakeClock>(None, &expiry),
        ExpiryStatus::ClockUnavailable
    );
}

#[test]
fn the_suspend_aware_clock_exists_on_every_wheel_platform_and_advances() {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        assert!(SuspendAwareClock::new().is_err());
        return;
    }
    let clock = SuspendAwareClock::new().expect("supported on Linux and macOS");
    let first = clock.now_ns();
    std::thread::sleep(Duration::from_millis(5));
    let second = clock.now_ns();
    assert!(second >= first + 4_000_000, "{first} then {second}");
    assert!(first < u64::MAX, "a failed read reports the end of time");
}

#[test]
fn the_monotonic_clock_advances_without_platform_support() {
    let clock = MonotonicClock::default();
    let first = clock.now_ns();
    std::thread::sleep(Duration::from_millis(2));
    assert!(clock.now_ns() > first);
}
