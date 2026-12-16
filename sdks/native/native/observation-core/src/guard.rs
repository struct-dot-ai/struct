//! Keeps a Rust panic from reaching the host. A panic in this crate is a bug, and it costs one
//! capture attempt, reported as a fault, or one SIL compiler call, raised as `SilCompilerFault`.
//! Rust's default panic hook would still print it to the host's stderr, so the hook stays silent
//! for a panic inside [`contain`] or [`contain_payload`], and hands any other panic in the process
//! to whichever hook was installed before. It is the crate's only panic hook.

use std::any::Any;
use std::cell::Cell;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Once;

use struct_capture_core::CaptureFault;

thread_local! {
    static CONTAINED_DEPTH: Cell<u32> = const { Cell::new(0) };
}

static INSTALL_HOOK: Once = Once::new();

type Hook = Box<dyn Fn(&panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// `previous`, silent for a panic inside [`contain`] on this thread.
fn silencing(previous: Hook) -> Hook {
    Box::new(move |info| {
        let contained = CONTAINED_DEPTH
            .try_with(|depth| depth.get() > 0)
            .unwrap_or(false);
        if !contained {
            previous(info);
        }
    })
}

fn install_hook() {
    INSTALL_HOOK.call_once(|| {
        // `set_hook` panics on a panicking thread, and this can run during an unwind.
        if std::thread::panicking() {
            return;
        }
        panic::set_hook(silencing(panic::take_hook()));
    });
}

struct Depth;

impl Depth {
    fn enter() -> Self {
        let _ = CONTAINED_DEPTH.try_with(|depth| depth.set(depth.get().saturating_add(1)));
        Self
    }
}

impl Drop for Depth {
    fn drop(&mut self) {
        let _ = CONTAINED_DEPTH.try_with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// Runs `body`, turning a panic into a fault. Every call from a callback into the core goes
/// through this.
pub fn contain<T>(body: impl FnOnce() -> T) -> Result<T, CaptureFault> {
    contain_payload(body).map_err(|_| CaptureFault)
}

/// Runs `body`, handing back a panic's payload instead of unwinding, for a caller that reports
/// its message.
pub fn contain_payload<T>(body: impl FnOnce() -> T) -> Result<T, Box<dyn Any + Send>> {
    install_hook();
    let _depth = Depth::enter();
    panic::catch_unwind(AssertUnwindSafe(body))
}

/// Held by every test that panics on purpose, so none runs beside another: the panic hook is
/// global, and the hook test counts the panics it sees.
#[cfg(any(test, feature = "test-support"))]
pub fn panicking_test() -> std::sync::MutexGuard<'static, ()> {
    static PANICS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    PANICS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
#[allow(clippy::panic, clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static HOST_HOOK_CALLS: AtomicUsize = AtomicUsize::new(0);

    /// Holds `panicking_test`, as every test that panics does, because the panic hook is global.
    #[test]
    fn a_contained_panic_is_a_silent_value_and_any_other_reaches_the_hosts_hook() {
        let _panics = panicking_test();
        // The crate installs its hook once per process, at the first `contain` of any test:
        // install it now, then put the hook it wraps under test in its place, so this test
        // doesn't depend on running first.
        let _ = contain(|| ());
        let installed = panic::take_hook();
        panic::set_hook(silencing(Box::new(|_| {
            HOST_HOOK_CALLS.fetch_add(1, Ordering::SeqCst);
        })));

        let caught = contain_payload(|| -> u32 { panic!("boom") });
        let fault = contain(|| -> u32 { panic!("bang") });
        let calls_inside = HOST_HOOK_CALLS.load(Ordering::SeqCst);
        let value = contain_payload(|| 7).ok();
        let depth = CONTAINED_DEPTH.with(Cell::get);
        let elsewhere = panic::catch_unwind(|| panic!("not ours")).is_err();
        let calls_outside = HOST_HOOK_CALLS.load(Ordering::SeqCst);
        // Put the crate's hook back first, so a failed assertion below prints its message.
        drop(panic::take_hook());
        panic::set_hook(installed);

        let caught = caught.expect_err("it panicked");
        assert_eq!(caught.downcast_ref::<&str>(), Some(&"boom"));
        assert!(fault.is_err());
        assert_eq!((calls_inside, value, depth), (0, Some(7), 0));
        assert!(elsewhere);
        assert_eq!(calls_outside, 1);
    }
}
