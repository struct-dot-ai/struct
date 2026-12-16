//! Capture logic of the dynamic instrumentation runtime, with no Python dependency.
//!
//! A CPython adapter walks application objects on the request path, so nothing in
//! that walk may run customer code. This crate decides what to read and what the
//! result means, and reaches objects only through [`ObjectAccess`], whose methods
//! have no way to ask for a getter, `__eq__`, `__hash__` or `repr`. Results are
//! owned scalars, so no application object outlives the callback.
//!
//! Reads and fields in an [`Evaluator`] are lazy and cached, so a condition and its output see
//! one value. Only a true condition runs a guarded action.
//!
//! The start of a paired observation runs like this:
//!
//! 1. Reserve a slot in [`InvocationTable`]. A full table refuses here, before anything is read.
//! 2. Build an [`Evaluator`] over the start's [`TriggerPlan`] and read [`Evaluator::gate`]. Drop
//!    the reservation unless it is true.
//! 3. Save the values with [`Evaluator::snapshot`], and set up any span and context.
//! 4. Call [`Reservation::commit`], which is what a stop orders against.
//!
//! Its end calls [`InvocationTable::complete`] before reading anything, so a stop that already
//! won causes no later reads:
//!
//! - `Completed`: build an [`Evaluator`] from the returned start slots and elapsed time, then call
//!   [`Evaluator::run_rules`].
//! - `StoppedFirst`: restore context and emit nothing.
//! - `Stale`: return.
//!
//! A point observation holds no slot: build an [`Evaluator`], read [`Evaluator::gate`], then call
//! [`Evaluator::run_rules`].
//!
//! Nothing here may panic into the host. The lints below keep panicking operations
//! out of the library code; tests may use them.

#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

mod access;
mod admission;
mod clock;
mod evaluator;
mod limits;
mod plan;
mod reader;
mod tracking;
mod value;

pub use access::{
    CaptureFault, DictCursor, DictEntry, ExceptionField, ExceptionValue, KeyClass, ObjectAccess,
    ObjectClass, ObjectRoot, RootLookup, StoredField, StringRead,
};
pub use admission::{AdmissionRefusal, CountByteBudget};
pub use clock::{
    check_expiry, ClockUnavailable, ElapsedClock, ExpiryDeadline, ExpiryStatus, MonotonicClock,
    SuspendAwareClock,
};
pub use evaluator::{ActionOutcome, Evaluator, RuleOutcome, TriggerInputs, TriggerScratch, Truth};
pub use limits::{ReadLimits, TrackingLimits};
pub use plan::{
    ActionPlan, CompareOp, Condition, FieldId, FieldPlan, IfRead, ObservationPlan, Operand,
    PlanError, ReadExpr, ReadId, ReadPath, Root, RulePlan, StartPlan, StartSlotId, StateOperand,
    Step, TriggerPlan,
};
pub use reader::RawRead;
pub use tracking::{
    CleanupObligation, CommitRefusal, Completed, InvocationId, InvocationTable, Reservation,
    Stopped, TerminalOutcome, TrackingSnapshot,
};
pub use value::{FieldValue, FiniteF64, Presence, SafeValue, ScalarType, StartSlots, ValueIssue};
