//! `struct-ql` is Struct QL, the condition language, in Rust: the port of its Python
//! implementation. Its modules keep Python's names, so a change on one side can be mirrored on
//! the other.
//!
//! It checks every monitor Python's `check_condition` admits (thresholds, anomaly and forecast
//! detects, each new row, typed Observation reads, rollup routing, template monitors): it reads a
//! monitor document ([`contract::Monitor`]), generates the ClickHouse reads Python generates, and
//! decides each group as Python decides it. What isn't ported is refused with
//! [`Refusal::Unsupported`], never guessed (README, What it does today).
//!
//! It does no I/O. An [`Evaluation`] is a state machine: start it, then loop while it asks for a
//! read ([`Step::NeedRead`]), answer with the rows or the failure ([`Evaluation::resume`]), until
//! it is [`Step::Done`] with a [`ConditionResult`] or [`Step::Refused`].
//!
//! The evaluation reads the trees of the text sub-languages (filters, `having`, aggregations,
//! formulas and trace operators) through [`parser::Parser`]. [`TextParser`] parses text in Rust.
//! [`Trees`] supplies results parsed elsewhere for replay. The evaluator shares one parser
//! across checks through [`TextParser::shared`].
//!
//! Modules that port a Python module carry its name: [`contract`], [`parse`],
//! [`fields`], [`interfaces`], [`errors`], [`evaluate`],
//! [`compile`]'s `spans`, `sql`, `backend`, `raw`, `decode`, `formulas` and `runner`, and
//! [`dashboards`]' `variables`. The others
//! hold what Python gets from its runtime: [`json`] (ordered JSON, ints apart from floats),
//! [`pyfmt`] (Python's text forms of floats and strings), [`time`] (UTC microsecond instants),
//! [`value`] (parameters, settings and row values with Python's conversions), [`omap`]
//! (insertion-ordered maps, as `dict`) and [`sansio`] (the read protocol).
//!
//! The caller owns the clock and the I/O, so it also owns what Python does with them around a
//! check: the 60-second budget (`ConditionDeadline`: cap each read's `max_execution_time` at the
//! time left, fail a read that runs past it, and refuse a result finished after it), the
//! Observation encodings version check (`with_current_encodings`), the named sets' members, and a
//! `MetricTypeCache` (see [`EvaluateOptions`]).

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

pub mod anomaly;
pub mod band_training;
pub mod compile;
pub mod contract;
pub mod dashboards;
pub mod deployment_range;
pub mod derived;
pub mod distribution_result;
pub mod errors;
pub mod estimate;
pub mod evaluate;
pub mod fields;
pub mod fields_result;
mod filter;
pub mod forecast;
mod having;
pub mod interfaces;
pub mod json;
pub mod limits;
pub mod model_errors;
pub mod monitor_conditions;
pub mod monitor_presets;
pub mod omap;
pub mod paging;
pub mod parse;
pub mod parser;
pub mod presentation;
pub mod pyfmt;
mod pyunicode;
pub mod raw_result;
pub mod results;
pub mod rollups;
pub mod row_results;
pub mod sansio;
pub mod scope;
mod sha256;
pub mod time;
mod trace;
mod types;
pub mod units;
pub mod validate;
pub mod value;
mod windows;

pub use anomaly::{
    fit_bands, replay_anomaly, replay_anomaly_until, AnomalySeries, AnomalySeriesOptions,
    AnomalySeriesRun, AnomalySeriesStep, ReplayError, ReplayOptions, ReplayReport, SlotBand,
};
pub use band_training::{
    anomaly_target, band_version, busiest_groups, busiest_groups_from_table, count_document,
    drop_excluded, excluded_windows, history_start, stagger_hour, training_due, AnomalyTarget,
    BandRow, TrainedState, TrainingOutcome,
};
pub use contract::Monitor;
pub use errors::{ConditionError, ParseError, Refusal};
pub use evaluate::{EvaluateOptions, Evaluation, Observations, Step};
pub use interfaces::{
    ConditionResult, EmptyCount, GroupEvidence, GroupResult, LeafEvidence, MetricType, QueryPlan,
};
pub use json::Json;
pub use parser::{ParseFailure, Parser, TextParser, Trees};
pub use sansio::{ReadError, ReadOutcome, ReadRequest, ReadSummary};
pub use time::{Timestamp, TimestampOverflow};
pub use value::{ParamValue, Row, RowValue, SettingValue};
