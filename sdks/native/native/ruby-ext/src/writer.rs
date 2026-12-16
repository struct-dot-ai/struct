//! Ruby's one-writer proof for the event ring: the VM lock.

use std::marker::PhantomData;

use magnus::Ruby;
use struct_observation_core::event_ring::OneWriter;

/// Made only from a `&Ruby`, which magnus hands only to code running on a Ruby thread that holds
/// the VM lock. Runtime methods are not marked Ractor-safe, so Ruby calls them only from the
/// main Ractor, and they run no Ruby code and never release the lock while they hold a
/// `VmLock`: one capture at a time, never reentered.
#[derive(Clone, Copy)]
pub(crate) struct VmLock(PhantomData<*const ()>);

impl VmLock {
    pub(crate) fn held(_ruby: &Ruby) -> Self {
        Self(PhantomData)
    }
}

// SAFETY: see the type's documentation. Every `Ring::push` and `Ring::retire` this extension
// makes runs inside a method call holding the main Ractor's VM lock, which serializes them across
// all Ruby threads; Rust delivery threads only read the ring and never construct this proof.
unsafe impl OneWriter for VmLock {}
