//! Fork guard, the runtime-neutral half: a process-wide fork generation, replacing a `getpid`
//! system call per check, and the registry of delivery sockets a forked child closes.
//!
//! A `pthread_atfork` child handler adds one to the generation in every child, including a child
//! forked by C code the host runtime never sees (uWSGI's default pre-fork, C extensions). Every
//! native owner records the generation it was created in. A capture loads the generation (one
//! relaxed atomic load, no system call) and compares it with its owner's: a mismatch means
//! everything that owner holds belongs to an ancestor process, so the capture touches none of it,
//! counts the refusal and returns.
//!
//! The host registers the handlers once per process ([`register`]) and hands in what its own
//! child needs reset in the same handler (CPython: its refusal counts). What a host does to tell a
//! child its runtime repaired from one it did not, and to re-arm a child, stays in the host's own
//! crate (CPython's `fork.rs` in `struct-sdk-native`).
//!
//! A fork that skips `pthread_atfork` handlers (glibc's `_Fork()`, a raw `clone` without `exec`)
//! also skips the host runtime's own after-fork repair, so running host code in that child is
//! already unsafe. It is unsupported, not guarded: unlike the `getpid` check this replaces, the
//! generation does not move in such a child, so its captures would reach the inherited state.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::OnceLock;

/// The process's fork generation, kept in the shared Observation crate so its owners (the event
/// ring, the budgets) can compare against it without this module.
use struct_observation_core::generation::GENERATION;

/// Set once the child handler is registered. Owners refuse to arm without it.
static GUARDED: AtomicBool = AtomicBool::new(false);
/// Set once registration of the `pthread_atfork` handlers was attempted.
static HANDLERS: AtomicBool = AtomicBool::new(false);
/// What the host's child needs reset in the child handler, set once by [`register`].
static IN_CHILD: OnceLock<fn()> = OnceLock::new();

/// The prepare handler: takes the socket guard, so no fork lands between a delivery socket's
/// creation and its slot, or between a slot's clearing and its close. Delivery threads hold it
/// for a few system calls, never network I/O. A fork nested in this thread's own fork (a prepare
/// handler registered before this module's forking again) finds the guard already held by its
/// outer fork, which covers it: it takes nothing and waits for nothing.
extern "C" fn forking() {
    let depth = FORK_DEPTH.with(|depth| {
        depth.set(depth.get().saturating_add(1));
        depth.get()
    });
    if FORK_HELD_AT.with(std::cell::Cell::get) == 0 && try_hold_sockets(Some(FORK_GUARD_WAIT)) {
        FORK_HELD_AT.with(|held_at| held_at.set(depth));
    }
}

/// The parent handler: releases the socket guard if this fork's own prepare handler took it.
extern "C" fn forked_in_parent() {
    let depth = FORK_DEPTH.with(|depth| {
        let current = depth.get();
        depth.set(current.saturating_sub(1));
        current
    });
    if depth != 0 && FORK_HELD_AT.with(std::cell::Cell::get) == depth {
        FORK_HELD_AT.with(|held_at| held_at.set(0));
        SOCKET_GUARD.store(false, Ordering::Release);
    }
}

/// The child handler. Async-signal-safe: atomics plus raw socket identity checks and closes, and
/// the host's `in_child`, held to the same rule. It takes no lock, allocates nothing and starts
/// nothing. Only the forking thread exists in the
/// child, so the socket guard is freed, never waited on.
extern "C" fn forked_in_child() {
    advance(&GENERATION);
    if let Some(in_child) = IN_CHILD.get() {
        in_child();
    }
    // This fork has ended here, and the guard is free, so no fork still in progress on this
    // thread holds it: an outer fork's parent handler, run later in this child, releases nothing.
    FORK_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    FORK_HELD_AT.with(|held_at| held_at.set(0));
    SOCKET_GUARD.store(false, Ordering::Release);
    close_inherited_sockets();
}

fn advance(generation: &AtomicU64) {
    generation.fetch_add(1, Ordering::Relaxed);
}

#[cfg(unix)]
extern "C" {
    // POSIX, in `<pthread.h>`. glibc provides it from `libc_nonshared.a`, which its `libc.so`
    // linker script always links; musl and macOS export it from libc.
    fn pthread_atfork(
        prepare: Option<extern "C" fn()>,
        parent: Option<extern "C" fn()>,
        child: Option<extern "C" fn()>,
    ) -> std::ffi::c_int;
}

/// Registers the fork handlers once per process. Handlers survive fork, so a child never
/// registers again. `in_child` runs in every forked child right after the generation moves and
/// before inherited sockets close, inside the `pthread_atfork` child handler: it must be
/// async-signal-safe (atomic stores only), and only the first registration's is kept. Called from
/// the host's module initialization, holding its one-writer lock (CPython: the GIL).
pub fn register(in_child: fn()) {
    // Its own flag, not `GUARDED` (which the test surface can clear): registering the handlers
    // twice would make the second prepare handler wait on the guard the first one took.
    if HANDLERS
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let _ = IN_CHILD.set(in_child);
    #[cfg(unix)]
    {
        // SAFETY: the handlers are `extern "C" fn()`s with static lifetime. The child's performs
        // atomic stores and an add, which are async-signal-safe, and calls `in_child`, whose
        // contract holds it to the same; the prepare and parent handlers take and release one
        // atomic flag.
        let status =
            unsafe { pthread_atfork(Some(forking), Some(forked_in_parent), Some(forked_in_child)) };
        if status == 0 {
            GUARDED.store(true, Ordering::Release);
        }
    }
}

/// Whether forks are detected in this process. Without the handler (registration failed, or a
/// platform with no `pthread_atfork`) nothing may arm.
pub fn guarded() -> bool {
    GUARDED.load(Ordering::Acquire)
}

/// Test surface only: act as if registration had failed (or succeeded), to exercise refusal.
#[cfg(feature = "adapter-test-surface")]
pub fn set_guarded(guarded: bool) {
    GUARDED.store(guarded, Ordering::Release);
}

/// The current fork generation: the identity of this process among its ancestors.
#[inline(always)]
pub fn generation() -> u64 {
    struct_observation_core::generation::current()
}

/// One guard, an atomic flag, makes a delivery socket's registration and closure indivisible
/// with respect to fork: a delivery thread holds it while it creates a socket and stores its
/// slot, and while it clears a slot and closes the socket; the prepare handler takes it, so a
/// fork lands only outside those steps. `connect`, TLS and every send run outside it.
static SOCKET_GUARD: AtomicBool = AtomicBool::new(false);
thread_local! {
    /// How many forks are in progress on this thread: one nests in another when a prepare
    /// handler registered before this module's forks again. Per thread: two threads forking at
    /// once each keep their own (a fork's prepare and parent handlers run on the thread that
    /// forks). `const` with no destructor, so touching it registers none; a thread's first touch
    /// may allocate its TLS block, in the prepare handler.
    static FORK_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The depth of the fork on this thread whose prepare handler took the guard, or 0: only
    /// that fork's parent handler releases it, however deep forks nest inside it.
    static FORK_HELD_AT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}
/// How long a fork waits for a delivery thread to leave the guard before it goes ahead without
/// it. Holders keep it for a few system calls, so this is reached only if the forking thread
/// itself holds it (a fork from a signal handler that interrupted a holder) or a holder is kept
/// off the CPU that long. Going ahead then can only leave the child an unregistered descriptor,
/// which it leaks; it never closes a wrong one.
const FORK_GUARD_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// Delivery sockets this process and its ancestors opened and have not closed: a fixed array of
/// atomic slots, safe to read after a fork. Each holds a descriptor (-1 when free), the fork
/// generation that opened it and, once connected, a fingerprint of its two addresses, which tells
/// the socket from anything that later reuses its number. Each routing set's pool is bounded (two
/// idle connections, at most one in flight per sender on a stale set), but every SDK instance's
/// senders share these 64 slots. If the table fills, a connection is refused rather than opened
/// unregistered.
const SOCKET_SLOTS: usize = 64;
static SOCKETS: SocketSlots = SocketSlots::new();

struct SocketSlot {
    descriptor: AtomicI32,
    generation: AtomicU64,
    /// 0 until the socket connects.
    fingerprint: AtomicU64,
    /// The socket's inode, from `fstat` when it is registered, before it connects; 0 where the
    /// system gives sockets none (macOS).
    inode: AtomicU64,
}

struct SocketSlots([SocketSlot; SOCKET_SLOTS]);

impl SocketSlots {
    const fn new() -> Self {
        Self(
            [const {
                SocketSlot {
                    descriptor: AtomicI32::new(-1),
                    generation: AtomicU64::new(0),
                    fingerprint: AtomicU64::new(0),
                    inode: AtomicU64::new(0),
                }
            }; SOCKET_SLOTS],
        )
    }

    fn register(&self, descriptor: i32, generation: u64, inode: u64) -> bool {
        for slot in &self.0 {
            if slot.descriptor.load(Ordering::Relaxed) == -1 {
                slot.generation.store(generation, Ordering::Relaxed);
                slot.fingerprint.store(0, Ordering::Relaxed);
                slot.inode.store(inode, Ordering::Relaxed);
                slot.descriptor.store(descriptor, Ordering::Release);
                return true;
            }
        }
        false
    }

    fn slot(&self, descriptor: i32, generation: u64) -> Option<&SocketSlot> {
        self.0.iter().find(|slot| {
            slot.descriptor.load(Ordering::Acquire) == descriptor
                && slot.generation.load(Ordering::Relaxed) == generation
        })
    }

    fn identify(&self, descriptor: i32, generation: u64, fingerprint: u64) {
        if let Some(slot) = self.slot(descriptor, generation) {
            slot.fingerprint.store(fingerprint, Ordering::Release);
        }
    }

    fn release(&self, descriptor: i32, generation: u64) -> bool {
        match self.slot(descriptor, generation) {
            Some(slot) => {
                slot.descriptor.store(-1, Ordering::Release);
                true
            }
            None => false,
        }
    }

    /// Frees every slot an earlier generation filled, calling `close` on its descriptor only if
    /// it is still the socket registered: by its inode where the system gives one (`inode_of`),
    /// which holds from creation on, connected or not; else by the fingerprint of its addresses
    /// (`fingerprint_of`), which exists once it connected. `hold` guards each.
    fn close_inherited<G>(
        &self,
        generation: u64,
        mut hold: impl FnMut() -> G,
        inode_of: impl Fn(i32) -> Option<u64>,
        fingerprint_of: impl Fn(i32) -> Option<u64>,
        mut close: impl FnMut(i32),
    ) -> usize {
        let mut closed = 0_usize;
        for slot in &self.0 {
            let guard = hold();
            let descriptor = slot.descriptor.load(Ordering::Acquire);
            if descriptor != -1 && slot.generation.load(Ordering::Relaxed) != generation {
                slot.descriptor.store(-1, Ordering::Release);
                let inode = slot.inode.load(Ordering::Relaxed);
                let fingerprint = slot.fingerprint.load(Ordering::Acquire);
                let same = if inode != 0 {
                    inode_of(descriptor) == Some(inode)
                } else {
                    fingerprint != 0 && fingerprint_of(descriptor) == Some(fingerprint)
                };
                if same {
                    close(descriptor);
                    closed = closed.saturating_add(1);
                }
            }
            drop(guard);
        }
        closed
    }
}

fn try_hold_sockets(limit: Option<std::time::Duration>) -> bool {
    let started = limit.map(|_| std::time::Instant::now());
    let mut spins = 0_u32;
    while SOCKET_GUARD
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        spins = spins.wrapping_add(1);
        if spins.is_multiple_of(64) {
            if let (Some(limit), Some(started)) = (limit, started) {
                if started.elapsed() >= limit {
                    return false;
                }
            }
            std::thread::yield_now();
        } else {
            std::hint::spin_loop();
        }
    }
    true
}

/// Holds the socket guard until dropped.
pub struct SocketGuard(());

impl SocketGuard {
    pub fn hold() -> Self {
        try_hold_sockets(None);
        Self(())
    }

    /// Records `descriptor` as opened by this generation. False if no slot is free; the caller
    /// then closes it, still under the guard.
    pub fn register(&self, descriptor: i32) -> bool {
        SOCKETS.register(
            descriptor,
            generation(),
            socket_inode(descriptor).unwrap_or(0),
        )
    }

    /// Frees the slot of `descriptor`, opened by `generation`, before the caller closes it.
    /// False if no such slot is in this generation's table: the caller must not close it then.
    pub fn release(&self, descriptor: i32, generation: u64) -> bool {
        current_generation_owns(generation) && SOCKETS.release(descriptor, generation)
    }
}

fn current_generation_owns(generation: u64) -> bool {
    generation == self::generation()
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        SOCKET_GUARD.store(false, Ordering::Release);
    }
}

/// Records the fingerprint of a connected delivery socket opened by `generation`. Its slot is its
/// own until it closes, so no guard is needed: a fork reads either value whole.
pub fn identify_socket(descriptor: i32, generation: u64) {
    if let Some(fingerprint) = socket_fingerprint(descriptor) {
        SOCKETS.identify(descriptor, generation, fingerprint);
    }
}

/// Closes, with `close(2)` and nothing else, every delivery socket an ancestor process opened,
/// and frees its slot; returns how many it closed. No TLS shutdown and no `shutdown(2)`: either
/// would act on the connection the parent still shares and break its sends, while `close(2)`
/// drops only this process's reference. No connection object is touched or freed. A descriptor
/// whose registered inode or connected-address fingerprint no longer matches is left alone.
/// Without an inode (macOS), an unconnected socket is also left alone.
///
/// Called from the `pthread_atfork` child handler, while the child is still single-threaded and
/// before any of its code runs: no host code can have closed one of these descriptors and reused
/// its number yet (a daemonizing host closes every inherited descriptor, then opens its own), so
/// the check and the close can't race. Every call it makes is async-signal-safe (`fstat`,
/// `getsockname`, `getpeername`, `close` and atomics), and it takes no guard: the parent's
/// threads that held one don't exist here. On macOS, inherited sockets without a matching
/// connected-address fingerprint remain open and are not tracked in later generations.
fn close_inherited_sockets() -> usize {
    SOCKETS.close_inherited(
        generation(),
        || (),
        socket_inode,
        socket_fingerprint,
        close_raw,
    )
}

/// The inode of a socket descriptor, or `None` if it is not a socket or the system gives it none
/// (macOS gives sockets inode 0).
fn socket_inode(descriptor: i32) -> Option<u64> {
    // SAFETY: an all-zero `stat` is valid and `fstat` fills it.
    let mut status: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `status` is a writable `stat`.
    if unsafe { libc::fstat(descriptor, &mut status) } != 0
        || status.st_mode & libc::S_IFMT != libc::S_IFSOCK
    {
        return None;
    }
    let inode: u64 = status.st_ino;
    (inode != 0).then_some(inode)
}

/// A 64-bit fingerprint of a connected socket's local and peer addresses (FNV-1a), never 0; `None`
/// if it is not a connected socket.
fn socket_fingerprint(descriptor: i32) -> Option<u64> {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for peer in [false, true] {
        // SAFETY: an all-zero `sockaddr_storage` is valid; `length` is its size.
        let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut length =
            libc::socklen_t::try_from(std::mem::size_of::<libc::sockaddr_storage>()).ok()?;
        let target = std::ptr::from_mut(&mut storage).cast::<libc::sockaddr>();
        // SAFETY: `target` points at `length` writable bytes.
        let status = unsafe {
            if peer {
                libc::getpeername(descriptor, target, &mut length)
            } else {
                libc::getsockname(descriptor, target, &mut length)
            }
        };
        if status != 0 {
            return None;
        }
        let used = usize::try_from(length)
            .ok()?
            .min(std::mem::size_of::<libc::sockaddr_storage>());
        // SAFETY: the call wrote `used` bytes of `storage`, which is at least that large.
        let bytes =
            unsafe { std::slice::from_raw_parts(std::ptr::from_ref(&storage).cast::<u8>(), used) };
        for byte in bytes {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    Some(hash | 1)
}

/// The registered descriptors with their fingerprints (0 until connected), whichever generation
/// opened them.
#[cfg(test)]
pub(crate) fn registered() -> Vec<(i32, u64)> {
    SOCKETS
        .0
        .iter()
        .map(|slot| {
            (
                slot.descriptor.load(Ordering::Acquire),
                slot.fingerprint.load(Ordering::Acquire),
            )
        })
        .filter(|(descriptor, _)| *descriptor != -1)
        .collect()
}

#[cfg(test)]
pub(crate) fn fingerprint(descriptor: i32) -> Option<u64> {
    socket_fingerprint(descriptor)
}

/// `close(2)` on a descriptor an ancestor opened and registered: this process holds its own copy,
/// which nothing else in it uses (the ancestor's threads do not exist here, and their connection
/// objects are never touched).
fn close_raw(descriptor: i32) {
    // SAFETY: closing a descriptor this process owns a copy of; see above.
    unsafe {
        libc::close(descriptor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Never call `forked_in_child` here: other tests in this process hold owners armed in the
    // current generation, and moving it would make them refuse.
    #[test]
    fn a_fork_moves_the_generation_by_one() {
        let generation = AtomicU64::new(7);
        advance(&generation);
        assert_eq!(generation.load(Ordering::Relaxed), 8);
    }

    #[test]
    fn registration_guards_this_process() {
        fn in_child() {}
        register(in_child);
        register(in_child);
        assert!(guarded());
    }

    // The table's own tests never touch the process-wide guard.
    fn guard() {}

    #[test]
    fn a_child_closes_only_inherited_sockets_that_still_match() {
        let slots = SocketSlots::new();
        // Generation 1 opened three: one connected and still the same socket, one whose number
        // was reused by something else, one never connected.
        assert!(slots.register(10, 1, 0) && slots.register(11, 1, 0) && slots.register(12, 1, 0));
        slots.identify(10, 1, 0xa1);
        slots.identify(11, 1, 0xb1);
        // Generation 2 (the child) opened its own.
        assert!(slots.register(20, 2, 0));
        slots.identify(20, 2, 0xc1);
        let mut closed = Vec::new();
        let count = slots.close_inherited(
            2,
            guard,
            |_| None,
            |descriptor| match descriptor {
                10 => Some(0xa1),
                11 => Some(0xffff), // reused: another socket now
                _ => None,
            },
            |descriptor| closed.push(descriptor),
        );
        assert_eq!((count, closed), (1, vec![10]));
        // Every inherited slot is free; the child's own stays.
        let left: Vec<i32> = slots
            .0
            .iter()
            .map(|slot| slot.descriptor.load(Ordering::Relaxed))
            .filter(|descriptor| *descriptor != -1)
            .collect();
        assert_eq!(left, vec![20]);
    }

    #[test]
    fn where_sockets_have_inodes_a_child_closes_by_inode_connected_or_not() {
        let slots = SocketSlots::new();
        // Opened before it connected (no fingerprint yet), and one whose number was reused.
        assert!(slots.register(30, 1, 0x30) && slots.register(31, 1, 0x31));
        let mut closed = Vec::new();
        let count = slots.close_inherited(
            2,
            guard,
            |descriptor| Some(if descriptor == 30 { 0x30 } else { 0x99 }),
            |_| None,
            |descriptor| closed.push(descriptor),
        );
        assert_eq!((count, closed), (1, vec![30]));
    }

    #[test]
    fn only_the_generation_that_opened_a_socket_releases_its_slot() {
        let slots = SocketSlots::new();
        assert!(slots.register(7, 1, 0));
        // A child dropping an inherited socket finds no slot of its own, so it must not close it.
        assert!(!slots.release(7, 2));
        assert!(slots.release(7, 1));
        assert!(!slots.release(7, 1));
    }

    #[test]
    fn a_full_table_refuses_a_socket() {
        let slots = SocketSlots::new();
        for descriptor in 0..SOCKET_SLOTS {
            assert!(slots.register(i32::try_from(descriptor).expect("small"), 1, 0));
        }
        assert!(!slots.register(1000, 1, 0));
    }

    /// The socket guard is one per process: tests that hold it take turns.
    static GUARD_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_fork_releases_only_the_guard_its_own_prepare_handler_took() {
        let _turn = GUARD_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // This thread's fork takes the guard; another thread forking meanwhile waits its 100 ms,
        // goes ahead without it, and its parent handler must not release this fork's hold.
        forking();
        let other = std::thread::spawn(|| {
            forking();
            let took = FORK_HELD_AT.with(std::cell::Cell::get) == 1;
            forked_in_parent();
            took
        });
        assert!(!other.join().expect("other fork"));
        assert!(SOCKET_GUARD.load(Ordering::Acquire));
        forked_in_parent();
        assert_eq!(FORK_HELD_AT.with(std::cell::Cell::get), 0);
        // Both forks done: the guard is free again (a delivery thread can take it at once, so only
        // its taking is checked, bounded so a stuck guard fails rather than hangs).
        assert!(try_hold_sockets(Some(std::time::Duration::from_secs(5))));
        SOCKET_GUARD.store(false, Ordering::Release);
    }

    #[test]
    fn a_fork_nested_in_this_threads_own_fork_keeps_the_outer_hold_until_the_outer_fork_ends() {
        let _turn = GUARD_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // An older prepare handler forks again: the nested fork neither waits for the guard its
        // outer fork holds nor, when it ends, releases it; the outer fork's parent handler does.
        forking();
        assert!(SOCKET_GUARD.load(Ordering::Acquire));
        let started = std::time::Instant::now();
        // Deeper than any fixed-width record would hold.
        for _ in 0..100 {
            forking();
        }
        assert!(started.elapsed() < FORK_GUARD_WAIT);
        for _ in 0..100 {
            forked_in_parent();
        }
        assert!(SOCKET_GUARD.load(Ordering::Acquire));
        forked_in_parent();
        assert_eq!(FORK_DEPTH.with(std::cell::Cell::get), 0);
        assert_eq!(FORK_HELD_AT.with(std::cell::Cell::get), 0);
        assert!(try_hold_sockets(Some(std::time::Duration::from_secs(5))));
        SOCKET_GUARD.store(false, Ordering::Release);
    }
}
