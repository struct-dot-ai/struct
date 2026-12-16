//! How far the hosted cloud metric poll has got, per context, for the check loop
//! and its claim holds.
//!
//! A monitor whose stored definition names a metric the poll writes waits for the poll as well as
//! for the watermark: a due point `t` is claimable once every pulled scope's cursor is past it and
//! the watermark has passed each scope's write of that cursor value. A reading older than
//! [`FRESH_SECONDS`] says only what was already stored. Minutes the poll passed over come from its
//! rows. A context whose poll state this replica has not read yet is treated as polled for every
//! cloud and holds those monitors until it has. Every reading is this replica's own.

mod hold;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use struct_monitors::words::Words;

pub(crate) use self::hold::unknown_hold;
pub use self::hold::{all_providers, poll_overdue_error, polled_pattern, LANDING_RETRY_SECONDS};
use crate::clock::{add_seconds, seconds_between, Clock, Wall};
use crate::config::POLL_HOLD_BOUND_SECONDS;
use crate::logline::{iso, py_list};
use crate::model::{PollReading, PolledHold};
use crate::repository::{PollProgressSource, RepoError};
use crate::watermark::TelemetryWatermark;

/// A reading at most this old says how far the poll has read. Older, only what it had stored.
pub const FRESH_SECONDS: f64 = 120.0;
/// Distinct cursor values one scope keeps while they wait to count as stored (`_VALUES_KEPT`).
pub const VALUES_KEPT: usize = 512;
/// The passed-over ranges a context keeps: the newest (`_UNREAD_KEPT`), and none older than the
/// horizon (`_UNREAD_KEPT_FOR`).
pub const UNREAD_KEPT: usize = 16;
pub const UNREAD_KEPT_FOR_SECONDS: f64 = 25.0 * 3600.0;

/// What a check of a point the poll passed over is recorded with.
pub fn poll_passed_error(point: Wall, start: Wall, end: Wall) -> String {
    format!(
        "Struct has not read this monitor's cloud metrics for {}: the cloud metric poll passed over the minutes from \
         {} to {} without reading them (it reads at most three hours back when it starts again, and a scope started \
         afresh reads only the newest minutes). This check could not be evaluated. See the cloud connection's metric \
         polling status for the poll's error.",
        iso(point),
        iso(start),
        iso(end)
    )
}

/// One cursor value of one scope, as this replica first saw it.
#[derive(Clone, Debug)]
struct Value {
    read_through: Wall,
    written_by: Wall,
    seen_mono: f64,
}

/// One pulled scope, by its row.
#[derive(Clone, Debug)]
struct Scope {
    /// The cursor as last read.
    read_through: Wall,
    /// Values not yet known stored, after the newest one known stored (kept first once known).
    values: Vec<Value>,
}

#[derive(Clone, Debug)]
struct PollEntry {
    /// By row id.
    scopes: BTreeMap<String, Scope>,
    providers: Vec<String>,
    /// When the latest reading was taken (this replica's monotonic clock).
    read_mono: f64,
    /// Due points `start <= point < end` the poll passed over, in order of their end.
    unread: Vec<(Wall, Wall)>,
}

#[derive(Default)]
struct PollState {
    poll_by_context: HashMap<String, PollEntry>,
    /// Contexts whose poll state this replica has read at least once (state or none).
    known: HashSet<String>,
    /// Contexts whose latest read failed, and since when (monotonic).
    failing_since: HashMap<String, f64>,
}

/// The poll's progress per context, and the hold a claim uses (`PollProgress`).
pub struct PollProgress {
    source: Arc<dyn PollProgressSource>,
    state: Mutex<PollState>,
    clock: Arc<dyn Clock>,
    bound_seconds: f64,
    words: Words,
}

impl PollProgress {
    fn state(&self) -> std::sync::MutexGuard<'_, PollState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub fn new(source: Arc<dyn PollProgressSource>, clock: Arc<dyn Clock>) -> Self {
        Self::with_bound(source, clock, POLL_HOLD_BOUND_SECONDS)
    }

    pub fn with_bound(
        source: Arc<dyn PollProgressSource>,
        clock: Arc<dyn Clock>,
        bound_seconds: f64,
    ) -> Self {
        Self {
            source,
            state: Mutex::new(PollState::default()),
            clock,
            bound_seconds,
            words: Words::default(),
        }
    }

    /// This poll state, its lines naming the share of the tables as `words` say.
    pub fn with_words(mut self, words: Words) -> Self {
        self.words = words;
        self
    }

    /// Contexts whose latest read failed, and since when.
    pub fn failing_since(&self) -> HashMap<String, f64> {
        self.state().failing_since.clone()
    }

    /// Read the progress of `context_keys` (the contexts this replica checks). Fails when the schema
    /// catalog can't be read; every listed context then counts as failing, and what is known stays.
    pub async fn refresh(&self, context_keys: &[String]) -> Result<(), RepoError> {
        let listed: BTreeSet<String> = context_keys.iter().cloned().collect();
        let probe = match self
            .source
            .poll_progress(listed.iter().cloned().collect())
            .await
        {
            Ok(probe) => probe,
            Err(error) => {
                let failed_at = self.clock.monotonic();
                let mut state = self.state();
                for poll_key in &listed {
                    state
                        .failing_since
                        .entry(poll_key.clone())
                        .or_insert(failed_at);
                }
                return Err(error);
            }
        };
        let mono = self.clock.monotonic();
        let now = self.clock.now();
        let mut state = self.state();
        for poll_key in &listed {
            if probe.failed.contains(poll_key) {
                state.failing_since.entry(poll_key.clone()).or_insert(mono);
                continue;
            }
            state.failing_since.remove(poll_key);
            state.known.insert(poll_key.clone());
            match probe
                .readings
                .get(poll_key)
                .filter(|reading| !reading.scopes.is_empty())
            {
                None => {
                    // No poll state (never polled, or polling was turned off): today's behaviour.
                    if state.poll_by_context.remove(poll_key).is_some() {
                        tracing::info!(
                            "monitor_evaluator.poll_progress{}: no poll state any more; its monitors wait for \
                             the telemetry watermark only",
                            self.words.field(&poll_key));
                    }
                }
                Some(reading) => record(&mut state, self.words, poll_key, reading, mono, now),
            }
        }
        let delisted: Vec<String> = state
            .poll_by_context
            .keys()
            .chain(state.known.iter())
            .chain(state.failing_since.keys())
            .filter(|entry_key| !listed.contains(*entry_key))
            .cloned()
            .collect();
        for poll_key in delisted {
            state.poll_by_context.remove(&poll_key);
            state.known.remove(&poll_key);
            state.failing_since.remove(&poll_key);
        }
        Ok(())
    }

    /// The poll hold for a claim in `context_key` now, or `None` when it has no poll state.
    pub fn hold(&self, context_key: &str, watermark: &TelemetryWatermark) -> Option<PolledHold> {
        let mut state = self.state();
        if !state.known.contains(context_key) {
            return Some(unknown_hold(self.bound_seconds));
        }
        let now_mono = self.clock.monotonic();
        let hold_seconds = seconds_between(watermark.at, self.clock.now()).max(0.0);
        let poll_entry = state
            .poll_by_context
            .get_mut(context_key)
            .filter(|poll_entry| !poll_entry.scopes.is_empty())?;
        let mut stored_through: Option<Wall> = None;
        let mut every_scope_stored = true;
        let mut landing: Option<f64> = None;
        for scope in poll_entry.scopes.values_mut() {
            let mut stored_index = None;
            for (index, value) in scope.values.iter().enumerate() {
                // Written before the watermark, by the row's own time or by when this replica saw it.
                if value.written_by <= watermark.at || now_mono - value.seen_mono >= hold_seconds {
                    stored_index = Some(index);
                }
            }
            let waiting: &[Value] = match stored_index {
                None => {
                    every_scope_stored = false;
                    &scope.values
                }
                Some(index) => {
                    scope.values.drain(..index);
                    if let Some(first) = scope.values.first() {
                        let stored = first.read_through;
                        stored_through =
                            Some(stored_through.map_or(stored, |through| through.min(stored)));
                    }
                    scope.values.get(1..).unwrap_or(&[])
                }
            };
            if let Some(first) = waiting.first() {
                let left = (hold_seconds - (now_mono - first.seen_mono)).max(1.0);
                landing = Some(landing.map_or(left, |soonest| soonest.min(left)));
            }
        }
        let fresh = now_mono - poll_entry.read_mono <= FRESH_SECONDS;
        Some(PolledHold {
            pattern: polled_pattern(&poll_entry.providers),
            stored_through: if every_scope_stored {
                stored_through
            } else {
                None
            },
            read_through: if fresh {
                poll_entry
                    .scopes
                    .values()
                    .map(|scope| scope.read_through)
                    .min()
            } else {
                None
            },
            unread: poll_entry.unread.clone(),
            landing_seconds: landing.unwrap_or(LANDING_RETRY_SECONDS),
            bound_seconds: self.bound_seconds,
        })
    }

    /// The earliest cursor read for the context, for messages; `None` when it has no poll state.
    pub fn read_through(&self, context_key: &str) -> Option<Wall> {
        let state = self.state();
        let poll_entry = state.poll_by_context.get(context_key)?;
        poll_entry
            .scopes
            .values()
            .map(|scope| scope.read_through)
            .min()
    }

    /// What the check of `point`, a point the claim found the poll never read, is recorded with.
    pub fn overdue_error(&self, context_key: &str, point: Wall) -> String {
        let passed = {
            let state = self.state();
            state
                .poll_by_context
                .get(context_key)
                .and_then(|poll_entry| {
                    poll_entry
                        .unread
                        .iter()
                        .find(|(start, end)| *start <= point && point < *end)
                        .copied()
                })
        };
        match passed {
            Some((start, end)) => poll_passed_error(point, start, end),
            None => poll_overdue_error(point, self.read_through(context_key)),
        }
    }

    pub fn polled_contexts(&self) -> Vec<String> {
        let mut listed_keys: Vec<String> = self.state().poll_by_context.keys().cloned().collect();
        listed_keys.sort();
        listed_keys
    }
}

fn record(
    state: &mut PollState,
    words: Words,
    context_key: &str,
    reading: &PollReading,
    mono: f64,
    now: Wall,
) {
    let providers: Vec<String> = reading.providers().into_iter().collect();
    let poll_entry = state.poll_by_context.entry(context_key.to_string()).or_insert_with(|| {
        tracing::info!(
            "monitor_evaluator.poll_progress{} providers={} read_through={}: monitors on its polled metrics \
             wait for the poll",
            words.field(&context_key),
            py_list(&providers),
            reading.read_through().map(iso).unwrap_or_else(|| "None".to_string())
        );
        PollEntry {
            scopes: BTreeMap::new(),
            providers: providers.clone(),
            read_mono: mono,
            unread: Vec::new(),
        }
    });
    let mut scopes = BTreeMap::new();
    for cursor in &reading.scopes {
        let value = Value {
            read_through: cursor.read_through,
            written_by: cursor.written_by,
            seen_mono: mono,
        };
        let scope = match poll_entry.scopes.remove(&cursor.row_id) {
            None => Scope {
                read_through: cursor.read_through,
                values: vec![value],
            },
            Some(mut known) => {
                if cursor.read_through > known.read_through {
                    if known.values.len() < VALUES_KEPT {
                        known.values.push(value);
                    }
                    known.read_through = cursor.read_through;
                } else if cursor.read_through < known.read_through {
                    // One row's cursor never moves back; should it, nothing known of it still holds.
                    known.values = vec![value];
                    known.read_through = cursor.read_through;
                }
                known
            }
        };
        scopes.insert(cursor.row_id.clone(), scope);
    }
    poll_entry.scopes = scopes;
    poll_entry.providers = providers;
    poll_entry.read_mono = mono;
    // What the poll passed over comes with the cursor that passed it, from its row: each range once,
    // ended within the horizon, the newest the claim binds.
    let oldest = add_seconds(now, -UNREAD_KEPT_FOR_SECONDS);
    let mut ranges: BTreeSet<(Wall, Wall)> = poll_entry.unread.iter().copied().collect();
    for cursor in &reading.scopes {
        for (start, end) in &cursor.passed_over {
            if start < end {
                ranges.insert((*start, *end));
            }
        }
    }
    let mut kept: Vec<(Wall, Wall)> = ranges
        .into_iter()
        .filter(|(_, end)| *end >= oldest)
        .collect();
    kept.sort_by_key(|(start, end)| (*end, *start));
    let kept: Vec<(Wall, Wall)> = kept.split_off(kept.len().saturating_sub(UNREAD_KEPT));
    for (start, end) in &kept {
        if !poll_entry.unread.contains(&(*start, *end)) {
            tracing::warn!(
                "monitor_evaluator.poll_minutes_passed{} from={} to={}: the cloud metric poll passed over these \
                 minutes; checks of monitors on its metrics due then are recorded as failed",
                words.field(&context_key),
                iso(*start),
                iso(*end)
            );
        }
    }
    poll_entry.unread = kept;
}

/// The rows of a `poll_progress` read, one reading per context (`poll_readings`): each scope kept
/// on its own, sorted by row id. A context in `failed` gets none.
pub fn poll_readings(
    rows: Vec<(String, crate::model::ScopeCursor)>,
    failed: &HashSet<String>,
) -> HashMap<String, PollReading> {
    let mut by_context: HashMap<String, Vec<crate::model::ScopeCursor>> = HashMap::new();
    for (context_key, cursor) in rows {
        by_context.entry(context_key).or_default().push(cursor);
    }
    by_context
        .into_iter()
        .filter(|(context_key, _)| !failed.contains(context_key))
        .map(|(context_key, mut scopes)| {
            scopes.sort_by(|a, b| a.row_id.cmp(&b.row_id));
            (context_key, PollReading { scopes })
        })
        .collect()
}

/// A row's `passed_over` as `(start, end)` pairs (`_ranges`): a list of `{"from": …, "to": …}`, or
/// its JSON text. An entry that is not a range is left out, never guessed.
pub fn passed_over_ranges(value: &serde_json::Value) -> Vec<(Wall, Wall)> {
    let parsed;
    let value = match value {
        serde_json::Value::String(text) => match serde_json::from_str::<serde_json::Value>(text) {
            Ok(inner) => {
                parsed = inner;
                &parsed
            }
            Err(_) => return Vec::new(),
        },
        other => other,
    };
    let Some(entries) = value.as_array() else {
        return Vec::new();
    };
    let time = |entry: &serde_json::Value, key: &str| -> Option<Wall> {
        let text = entry.get(key)?.as_str()?;
        chrono::DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|moment| moment.with_timezone(&chrono::Utc))
    };
    entries
        .iter()
        .filter_map(|entry| Some((time(entry, "from")?, time(entry, "to")?)))
        .filter(|(start, end)| start < end)
        .collect()
}
