//! `struct_sdk_native`, the CRuby extension of the `struct-sdk-native` gem: a thin connector from
//! the Ruby Observations adapter in `struct-sdk` to the shared Rust crates. It reads recorded
//! values through the capture core (`access`), writes compact records into the event ring and
//! sends them with Rust delivery (`struct-delivery-core`), exactly as the Python wheels do.
//!
//! Source preparation, Rails logic and the worker lifecycle stay in Ruby. The prepared checks
//! queue copied primitives for the worker to drain; they never wrap the application body.

#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::todo,
        clippy::unimplemented,
        clippy::unwrap_used
    )
)]
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

mod access;
mod capture;
mod runtime;
#[cfg(feature = "test-surface")]
mod test_surface;
mod writer;

use magnus::{Error, Module, Ruby};

/// The interface `struct-sdk` checks before it uses this extension. Raise it with any change to
/// a method's arguments or meaning.
pub const INTERFACE: u32 = 8;

#[magnus::init(name = "struct_sdk_native")]
fn init(ruby: &Ruby) -> Result<(), Error> {
    let _ = struct_observation_core::guard::contain(|| struct_delivery_core::fork::register(|| {}));
    let parent = ruby.define_module("StructSDK")?;
    let module = parent.define_module("Native")?;
    module.const_set("INTERFACE", INTERFACE)?;
    runtime::define(ruby, module)?;
    #[cfg(feature = "test-surface")]
    test_surface::define(module)?;
    capture::define(module)?;
    Ok(())
}
