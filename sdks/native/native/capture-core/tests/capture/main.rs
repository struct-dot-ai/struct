//! Tests of the capture core against a model interpreter. `support::World` panics if the core
//! asks for anything the real adapter must never do, such as comparing a custom key.

mod clocks;
mod conditions;
mod outputs;
mod plans;
mod reads;
mod support;
mod tracking;
