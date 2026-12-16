//! The names the installed root gives the check's signals, in place of the library's
//! `signal_names.rs`: the label key of every check metric and of the refused check's app event,
//! that event, and the lifecycle refusal reasons, which are also `CheckOutcome.refusal`. Both
//! roots compute and emit the same values at the same points; only these names differ.

/// The label key that names the evaluation's context on each check metric and on the app event.
pub(crate) const CONTEXT_KEY: &str = "evaluation_context";
/// The app event a check records when its lifecycle refuses it.
pub(crate) const SKIPPED_EVENT: &str = "monitor_evaluation_skipped";
/// The refusal reason when the lifecycle is unavailable or can't be read.
pub(crate) const UNAVAILABLE: &str = "lifecycle_unavailable";
/// The refusal reason when the lifecycle is paused.
pub(crate) const PAUSED: &str = "lifecycle_paused";
