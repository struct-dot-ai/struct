//! Struct's alert templates: what an alert says, as pure functions.
//!
//! An alert's Slack card is made of small pieces: numbers and units in words, times as Slack date
//! tokens ([`format`]), short lines that drop their least important parts to fit ([`lines`]), and
//! Slack's escaping and text limits ([`mrkdwn`]). [`py`] holds Python's own behaviour that they
//! reproduce (number text and rounding, string methods, `json.dumps`, a `datetime`'s text), and
//! [`zone`] time zones as Python's `zoneinfo` reads them. Each function takes everything it needs as
//! arguments and returns a value. Nothing here reads a clock, a file, the network or a random
//! number, and no input makes a function panic: where the code it reproduces raises an error, it
//! returns `None`.
//!
//! See the crate README for Python-compatible formatting and time zone rules.

#![forbid(unsafe_code)]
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

pub mod breadth;
pub mod cards;
pub mod cards_bgh;
pub mod chart_band;
pub mod chart_layout;
pub mod chart_lines;
pub mod chart_projection;
pub mod columns;
pub mod evidence;
pub mod families;
pub mod family;
pub mod format;
pub mod groups;
pub mod legs;
pub mod lines;
pub mod mrkdwn;
pub mod presentation;
pub mod preview;
pub mod projection;
pub mod py;
pub mod quiet;
pub mod render;
pub mod rollup;
pub mod rows;
pub mod seams;
pub mod shared;
pub mod trend;
pub mod trend_cards;
pub mod units;
pub mod unusual;
pub mod wording;
pub mod zone;
