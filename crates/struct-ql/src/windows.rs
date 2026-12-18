//! The time windows a `raw` result ordered by time reads its range in.
//!
//! A raw result is `ORDER BY <terms> LIMIT n` over its range, and no telemetry table is sorted by time
//! first, so one statement would read and sort every matching row of the range. When time is the first
//! order term, the range is read in windows instead, from the end the order starts at (the range's end
//! newest first, its start oldest first, a cursor's time on a later page), each window one statement a
//! source, until the page's rows are read or the range is (`raw_result`). Windows are half-open, so
//! each instant is in exactly one: `(far, near]` newest first, `[near, far)` oldest first, the range's
//! own bounds at its ends.
//!
//! The schedule is Python's (`TimeWalk.next`). The first window is a minute. After a window that
//! matched nothing the next is four times as wide; after one that matched rows it is twice the width
//! the rows found so far say would hold the rest, and at least twice the window before. A window is
//! never narrower than the first, and when the rest of the range is at most 1.5 times the next window,
//! the next window is the rest.
//!
//! What ClickHouse said each window read (its read summary, which the caller passes with each read's
//! answer) sizes the windows after it: each is sized to read at most a fifth of one statement's caps,
//! 2 GB of the 10 GB it may read ([`WINDOW_BYTES`]) and 6 of its 30 seconds ([`WINDOW_SECONDS`]), and
//! at most half of what is left of the document's budget, at the higher of the whole walk's rate and
//! the last window's. Once the walk goes on after its first window, ClickHouse's estimate of the rest
//! of the range (`EXPLAIN ESTIMATE`, asked once, [`TimeWalk::estimated`]) decides whether windows pay
//! off: when the rest reads at most four times what the first window read, or would take at most a
//! quarter second at its time a row past planning (a first window whose time gives no rate, below,
//! says nothing of that), the next window is the rest; else no later window is narrower
//! than the time whose rows cost what the first window read, and a window's read is predicted per row
//! of the estimate. A reader that sends no summaries (the recorded corpus's) gets the growth alone, and
//! no estimate is asked for; a read without window estimates asks for none and sizes its windows from
//! the summaries alone. The page a walk returns is the same however its windows are sized
//! (`results._raw`'s docstring); only its reads differ.
//!
//! A window's time is a fixed cost, ClickHouse parsing and planning its statements, plus the time its
//! rows take. For a typed read of many wide encodings the fixed part can be most of it, and counted
//! per row it would keep every window at the first's width. The estimate plans the same statements
//! and reads no data, so the time ClickHouse says it took is taken as that fixed cost: it comes off
//! each window's seconds before a rate is worked out, and off the seconds a window may take. That
//! planning time varies by about its own size from one statement to the next, so a window whose time
//! past it is no more than it again gives no rate: its rows are too few to tell from the variation.
//! Such a window took at most twice the fixed cost, and the next grows from it as a window with no
//! rate does, under the byte cap. When no window gave a rate, the next is also no wider than the
//! seconds it may take ([`WINDOW_SECONDS`], or half the time left when that is less) allow at the
//! time the timed windows took a microsecond of range, planning included, or the last one's if more.
//! When no timing sample gives a rate, a remainder chosen by row count is read at once only if the
//! fixed cost and the first window's work past it, scaled to the rest's rows, fit the window's
//! target; otherwise it uses the same fallback target as every other window.
//!
//! When the estimate doesn't say how long it took, the walk can't take the planning off: a rate per
//! microsecond of range, measured over wide windows, spreads it thin, and a narrower window would
//! take longer than the time cap allows. So when that cap would make the next window narrower than
//! the last, it is also sized by a fixed cost and a rate drawn through the narrowest and widest
//! windows the walk timed, whichever is narrower, unless those two show no fixed cost.

use crate::compile::spans::Span;
use crate::errors::{Fail, Refusal};
use crate::limits::CLICKHOUSE_MAX_EXECUTION_TIME_SECONDS;
use crate::time::Timestamp;

/// `windows.FIRST_WINDOW`, in microseconds.
const FIRST_WINDOW: i128 = 60_000_000;
/// `windows.GROWTH`.
const GROWTH: i128 = 4;
/// `windows.DENSITY_MARGIN`.
const DENSITY_MARGIN: i128 = 2;
/// `windows.REST_ROWS_FACTOR`.
const REST_ROWS_FACTOR: i128 = 4;
/// `windows.REST_SECONDS`.
const REST_SECONDS: f64 = 0.25;
/// `windows.CAP_SHARE`: a window is sized to read at most this fraction of what one statement may.
const CAP_SHARE: i128 = 5;
/// `MONITOR_HISTORY_SETTINGS["max_bytes_to_read"]`, the bytes one statement of a query document may
/// read (`crate::evaluate::monitor_query_settings`).
const MAX_BYTES_TO_READ: i128 = 10_000_000_000;
/// `windows.WINDOW_BYTES`: 2 GB of the 10 GB cap.
pub(crate) const WINDOW_BYTES: i128 = MAX_BYTES_TO_READ / CAP_SHARE;
/// `windows.WINDOW_SECONDS`: 6 of the 30 seconds a statement may take.
pub(crate) const WINDOW_SECONDS: f64 = CLICKHOUSE_MAX_EXECUTION_TIME_SECONDS / CAP_SHARE as f64;
/// `windows.REST_SLACK`.
const REST_SLACK: f64 = 1.5;

/// `windows._Read`: one window the walk read, its width (microseconds of range), the rows of the
/// page found before it, and what ClickHouse said it read, when it said (`TimeWalk.record`).
struct WindowRead {
    width: i128,
    found_before: i128,
    read_rows: Option<i128>,
    read_bytes: Option<i128>,
    seconds: Option<f64>,
}

/// What a rate is of (`TimeWalk._rate`'s `what`): the bytes or the seconds a window read.
#[derive(Clone, Copy)]
enum What {
    Bytes,
    Seconds,
}

/// What a rate is per (`TimeWalk._rate`'s `per`): a row the window read, or a microsecond of range.
#[derive(Clone, Copy)]
enum Per {
    Row,
    Microsecond,
}

/// `windows.TimeWalk`: a walk over `span` in the order a raw result reads it. `head` is where it
/// starts and `reached` how far it has read, in microseconds since the epoch. `fixed_rows` and
/// `density` come from the estimate ([`TimeWalk::estimated`]): what the first window read, and the
/// rows per microsecond of the rest.
pub(crate) struct TimeWalk {
    span: Span,
    newest_first: bool,
    head: i128,
    reached: i128,
    reads: Vec<WindowRead>,
    fixed_rows: Option<i128>,
    density: Option<f64>,
    fixed_seconds: Option<f64>,
    rest_at_once: bool,
    /// What reading the rest at once would take: the fixed cost and the first window's work past
    /// it for each of the rest's rows.
    rest_seconds: Option<f64>,
}

impl TimeWalk {
    /// `TimeWalk.start`: a walk from `span`'s end (newest first) or start, or from `cursor_ns` (a
    /// cursor's time, in nanoseconds; the microsecond it is in), held inside the range.
    pub(crate) fn start(span: Span, newest_first: bool, cursor_ns: Option<i64>) -> TimeWalk {
        let lo = i128::from(span.start.unix_micros());
        let hi = i128::from(span.end.unix_micros());
        let mut head = if newest_first { hi } else { lo };
        if let Some(ns) = cursor_ns {
            head = i128::from(ns.div_euclid(1_000)).max(lo).min(hi);
        }
        TimeWalk {
            span,
            newest_first,
            head,
            reached: head,
            reads: Vec::new(),
            fixed_rows: None,
            density: None,
            fixed_seconds: None,
            rest_at_once: false,
            rest_seconds: None,
        }
    }

    /// `TimeWalk.windows`: how many windows the walk has read.
    pub(crate) fn windows(&self) -> usize {
        self.reads.len()
    }

    /// `TimeWalk.rest`: the part of the range the walk hasn't read, or None when it has read all of
    /// it.
    pub(crate) fn rest(&self) -> Result<Option<Span>, Fail> {
        if self.reads.is_empty() {
            return Ok(Some(self.span));
        }
        if self.rest_us() == 0 {
            return Ok(None);
        }
        Ok(Some(if self.newest_first {
            Span {
                start: self.span.start,
                end: time(self.reached)?,
                lo_inc: self.span.lo_inc,
                hi_inc: true,
            }
        } else {
            Span {
                start: time(self.reached)?,
                end: self.span.end,
                lo_inc: true,
                hi_inc: self.span.hi_inc,
            }
        }))
    }

    /// `TimeWalk._end`: the end of the range the walk goes towards.
    fn end(&self) -> i128 {
        let at = if self.newest_first {
            self.span.start
        } else {
            self.span.end
        };
        i128::from(at.unix_micros())
    }

    /// `TimeWalk._rest`: microseconds of range the walk hasn't read.
    fn rest_us(&self) -> i128 {
        (self.end() - self.reached).abs()
    }

    /// `TimeWalk._walked`.
    fn walked(&self) -> i128 {
        (self.reached - self.head).abs()
    }

    /// `TimeWalk.next(found=found, need=need, remaining_seconds=remaining_seconds)`: the next window
    /// to read, or None once the range is read. `found` is how many rows of the page the windows read
    /// so far hold, of the `need` it wants; `remaining_seconds` is what is left of the document's time
    /// budget, when it has one. Call [`TimeWalk::record`] with what each window read before asking for
    /// the next one.
    pub(crate) fn next(
        &mut self,
        found: i128,
        need: i128,
        remaining_seconds: Option<f64>,
    ) -> Result<Option<Span>, Fail> {
        if !self.reads.is_empty() && self.rest_us() == 0 {
            return Ok(None);
        }
        let mut width = if self.reads.is_empty() {
            FIRST_WINDOW
        } else {
            self.width(found, need, remaining_seconds)?
        };
        let rest = self.rest_us();
        // `rest <= width * REST_SLACK`: the int times a float, then Python's exact comparison.
        if int_le_float(rest, width as f64 * REST_SLACK) {
            width = rest;
        }
        let far = if self.newest_first {
            self.reached - width
        } else {
            self.reached + width
        };
        let (first, last) = (self.reads.is_empty(), width == rest);
        let window = if self.newest_first {
            Span {
                start: if last { self.span.start } else { time(far)? },
                end: if first {
                    self.span.end
                } else {
                    time(self.reached)?
                },
                lo_inc: if last { self.span.lo_inc } else { false },
                hi_inc: if first { self.span.hi_inc } else { true },
            }
        } else {
            Span {
                start: if first {
                    self.span.start
                } else {
                    time(self.reached)?
                },
                end: if last { self.span.end } else { time(far)? },
                lo_inc: if first { self.span.lo_inc } else { true },
                hi_inc: if last { self.span.hi_inc } else { false },
            }
        };
        self.reached = if last { self.end() } else { far };
        self.reads.push(WindowRead {
            width,
            found_before: found,
            read_rows: None,
            read_bytes: None,
            seconds: None,
        });
        Ok(Some(window))
    }

    /// `TimeWalk.record`: what the last window read, from ClickHouse's read summary (None for what it
    /// didn't say).
    pub(crate) fn record(
        &mut self,
        read_rows: Option<i128>,
        read_bytes: Option<i128>,
        seconds: Option<f64>,
    ) {
        if let Some(last) = self.reads.last_mut() {
            last.read_rows = read_rows;
            last.read_bytes = read_bytes;
            last.seconds = seconds;
        }
    }

    /// `TimeWalk.estimated`: ClickHouse's estimate of the rows the rest of the range reads (`EXPLAIN
    /// ESTIMATE`; None when it gave none), after the first window, whose read it is weighed against
    /// (the module's documentation). `fixed_seconds` is how long the estimate took, when ClickHouse
    /// said: parsing and planning the window's statements, which every window pays whatever it
    /// reads.
    pub(crate) fn estimated(
        &mut self,
        rest_rows: Option<i128>,
        fixed_seconds: Option<f64>,
    ) -> Result<(), Fail> {
        self.fixed_seconds = fixed_seconds.filter(|s| s.is_finite() && *s > 0.0);
        let rest = self.rest_us();
        let Some(first) = self.reads.first() else {
            return Ok(());
        };
        let (Some(rest_rows), Some(first_rows)) = (rest_rows, first.read_rows) else {
            return Ok(());
        };
        if first_rows == 0 || rest == 0 {
            return Ok(());
        }
        let density = true_div(rest_rows, rest)?;
        // `rest_rows * first.seconds / first.read_rows`: the int times a float, over an int. A first
        // window whose time gives no rate leaves the rest's time unknown.
        let seconds = first
            .seconds
            .and_then(|s| self.measured(s))
            .map(|work| rest_rows as f64 * work / first_rows as f64);
        let rows_bound = first_rows
            .checked_mul(REST_ROWS_FACTOR)
            .ok_or_else(|| Refusal::invalid("a window's rows past 128 bits"))?;
        self.rest_seconds = first.seconds.map(|s| {
            self.fixed_seconds.unwrap_or(0.0) + self.work(s) * rest_rows as f64 / first_rows as f64
        });
        self.fixed_rows = Some(first_rows);
        self.density = Some(density);
        self.rest_at_once =
            rest_rows <= rows_bound || seconds.is_some_and(|seconds| seconds <= REST_SECONDS);
        Ok(())
    }

    /// `TimeWalk._width`: the next window's width after the first.
    fn width(&self, found: i128, need: i128, remaining_seconds: Option<f64>) -> Result<i128, Fail> {
        let Some(previous) = self.reads.last() else {
            return Ok(FIRST_WINDOW);
        };
        let walked = self.walked().max(1);
        let mut width = if self.rest_at_once {
            self.rest_us()
        } else if found > previous.found_before {
            // The last window matched rows: twice the width they say would hold the rest, and at least
            // twice the last window. `math.ceil(DENSITY_MARGIN * max(need - found, 1) * walked / found)`.
            let numerator = (need - found)
                .max(1)
                .checked_mul(DENSITY_MARGIN)
                .and_then(|n| n.checked_mul(walked))
                .ok_or_else(|| Refusal::invalid("a window wider than 128 bits"))?;
            let held = ceil(true_div(numerator, found)?);
            (2 * previous.width).max(held)
        } else {
            // Nothing matched in it: what matched before (if anything) is no guide to what is left.
            previous.width * GROWTH
        };
        if let Some((fixed, density)) = self.estimate() {
            // No narrower than the time whose rows cost what the first window read.
            width = width.max(whole(fixed as f64 / density, f64::ceil)?);
        }
        let seconds = match remaining_seconds {
            None => WINDOW_SECONDS,
            Some(left) => py_min(WINDOW_SECONDS, left / 2.0),
        };
        // The sizing targets win over that, but not over the first window's width.
        for allowed in self.caps(seconds)? {
            width = width.min(allowed);
        }
        Ok(width.max(FIRST_WINDOW))
    }

    /// The seconds of a read past the fixed cost each window pays ([`TimeWalk::estimated`]).
    fn work(&self, seconds: f64) -> f64 {
        match self.fixed_seconds {
            Some(fixed) => (seconds - fixed).max(0.0),
            None => seconds,
        }
    }

    /// A window's work when it is more than the fixed cost, as a rate needs (the module's
    /// documentation), else None.
    fn measured(&self, seconds: f64) -> Option<f64> {
        let work = self.work(seconds);
        match self.fixed_seconds {
            Some(fixed) if work <= fixed => None,
            _ => Some(work),
        }
    }

    /// `fixed_rows` and `density` when both are set and neither is zero (`if self.fixed_rows and
    /// self.density`).
    fn estimate(&self) -> Option<(i128, f64)> {
        match (self.fixed_rows, self.density) {
            (Some(fixed), Some(density)) if fixed != 0 && density != 0.0 => Some((fixed, density)),
            _ => None,
        }
    }

    /// `TimeWalk._caps`: the widest window each cap allows ([`WINDOW_BYTES`], and `seconds` of
    /// ClickHouse's time), by what the walk read so far: per row of the estimate once it has one, else
    /// per microsecond of range.
    fn caps(&self, seconds: f64) -> Result<Vec<i128>, Fail> {
        let mut out = Vec::with_capacity(2);
        let total = seconds;
        // `WINDOW_BYTES` is an int below 2^53: as a float it is exact, as Python's division takes it.
        let seconds = self.work(seconds);
        for (what, allowed) in [(What::Bytes, WINDOW_BYTES as f64), (What::Seconds, seconds)] {
            if let Some((fixed, density)) = self.estimate() {
                if let Some(per_row) = self.rate(what, Per::Row)?.filter(|rate| *rate != 0.0) {
                    // A window of width w reads about fixed_rows + density * w rows.
                    let rows = allowed / per_row - fixed as f64;
                    let mut width = whole(rows / density, f64::floor)?.max(0);
                    if let What::Seconds = what {
                        if let Some(narrower) = self.narrowed(width, allowed, Per::Row)? {
                            let rows = narrower - fixed as f64;
                            width = width.min(whole(rows / density, f64::floor)?.max(0));
                        }
                    }
                    out.push(width);
                    continue;
                }
            }
            if let Some(per_us) = self
                .rate(what, Per::Microsecond)?
                .filter(|rate| *rate != 0.0)
            {
                let mut width = whole(allowed / per_us, f64::floor)?;
                if let What::Seconds = what {
                    if let Some(narrower) = self.narrowed(width, allowed, Per::Microsecond)? {
                        width = width.min(whole(narrower, f64::floor)?);
                    }
                }
                out.push(width);
            }
        }
        // With every window's time no more than planning: the time each took, its planning
        // included, still bounds what a window of its range costs. The rest read at once is held
        // to it too unless the fixed cost and its rows' work at the first window's pace fit.
        let cheap_rest = self.rest_at_once && self.rest_seconds.is_some_and(|s| s <= total);
        if !cheap_rest && self.rate(What::Seconds, Per::Microsecond)?.is_none() {
            if let Some(per_us) = self.whole_rate()? {
                out.push(whole(total / per_us, f64::floor)?);
            }
        }
        Ok(out)
    }

    /// The seconds per microsecond of range the walk's windows took, planning included: the
    /// higher of all of theirs and the last one's; None when none was timed.
    fn whole_rate(&self) -> Result<Option<f64>, Fail> {
        let (mut seconds, mut units) = (Vec::new(), 0i128);
        for read in &self.reads {
            if let Some(s) = read.seconds.filter(|s| *s > 0.0) {
                seconds.push(s);
                units = units.checked_add(read.width).ok_or_else(too_large)?;
            }
        }
        if seconds.is_empty() || units == 0 {
            return Ok(None);
        }
        let overall = crate::pyfmt::py_sum(seconds) / units as f64;
        let latest = self
            .reads
            .last()
            .and_then(|last| last.seconds.map(|s| s / last.width.max(1) as f64));
        Ok(Some(
            latest.map_or(overall, |latest| py_max(overall, latest)),
        ))
    }

    /// When the time cap would make the next window narrower than the last and the estimate didn't
    /// say what planning costs: the rows or microseconds `seconds` allows by a fixed cost and a rate
    /// drawn through the narrowest and the widest window the walk timed. A rate over wide windows
    /// spreads the planning thin, so alone it would let a narrower window run over its time. None
    /// when the two windows show no fixed cost.
    fn narrowed(&self, width: i128, seconds: f64, per: Per) -> Result<Option<f64>, Fail> {
        let Some(last) = self.reads.last() else {
            return Ok(None);
        };
        if self.fixed_seconds.is_some() || width >= last.width {
            return Ok(None);
        }
        let timed = self.reads.iter().filter_map(|read| {
            let unit = match per {
                Per::Row => read.read_rows,
                Per::Microsecond => Some(read.width),
            };
            Some((unit? as f64, read.seconds?))
        });
        let mut low: Option<(f64, f64)> = None;
        let mut high: Option<(f64, f64)> = None;
        for (unit, secs) in timed {
            if low.is_none_or(|(u, _)| unit < u) {
                low = Some((unit, secs));
            }
            if high.is_none_or(|(u, _)| unit > u) {
                high = Some((unit, secs));
            }
        }
        let (Some((u1, s1)), Some((u2, s2))) = (low, high) else {
            return Ok(None);
        };
        let rate = (s2 - s1) / (u2 - u1);
        if u2 <= u1 || !rate.is_finite() || rate <= 0.0 {
            return Ok(None);
        }
        let fixed = s1 - rate * u1;
        if fixed <= 0.0 {
            return Ok(None);
        }
        Ok(Some((seconds - fixed).max(0.0) / rate))
    }

    /// `TimeWalk._rate`: `what` the walk read per `per` (a row read, or a microsecond of range): the
    /// higher of all its windows' and its last one's, over the windows ClickHouse reported; None when
    /// none did.
    fn rate(&self, what: What, per: Per) -> Result<Option<f64>, Fail> {
        // `getattr(read, per)`, which counts only when it is set and not zero.
        let unit = |read: &WindowRead| match per {
            Per::Row => read.read_rows.filter(|rows| *rows != 0),
            Per::Microsecond => Some(read.width).filter(|width| *width != 0),
        };
        let Some(last) = self.reads.last() else {
            return Ok(None);
        };
        match what {
            What::Bytes => {
                let (mut bytes, mut units, mut any) = (0i128, 0i128, false);
                for read in &self.reads {
                    if let (Some(value), Some(u)) = (read.read_bytes, unit(read)) {
                        bytes = bytes.checked_add(value).ok_or_else(too_large)?;
                        units = units.checked_add(u).ok_or_else(too_large)?;
                        any = true;
                    }
                }
                if !any {
                    return Ok(None);
                }
                let overall = true_div(bytes, units)?;
                Ok(Some(match (last.read_bytes, unit(last)) {
                    (Some(latest), Some(u)) => py_max(overall, true_div(latest, u)?),
                    _ => overall,
                }))
            }
            What::Seconds => {
                // Python's `sum` of the floats, compensated as Python 3.12's is
                // (`crate::pyfmt::py_sum`), over an int's sum.
                let (mut seconds, mut units) = (Vec::new(), 0i128);
                for read in &self.reads {
                    let work = read.seconds.and_then(|s| self.measured(s));
                    if let (Some(value), Some(u)) = (work, unit(read)) {
                        seconds.push(value);
                        units = units.checked_add(u).ok_or_else(too_large)?;
                    }
                }
                if seconds.is_empty() {
                    return Ok(None);
                }
                let overall = crate::pyfmt::py_sum(seconds) / units as f64;
                let latest = last.seconds.and_then(|s| self.measured(s));
                Ok(Some(match (latest, unit(last)) {
                    (Some(latest), Some(u)) => py_max(overall, latest / u as f64),
                    _ => overall,
                }))
            }
        }
    }
}

fn too_large() -> Fail {
    Refusal::invalid("a window's reads past 128 bits").into()
}

/// Python's `max(a, b)` of two floats: `a` unless `b` is greater.
fn py_max(a: f64, b: f64) -> f64 {
    if b > a {
        b
    } else {
        a
    }
}

/// Python's `min(a, b)` of two floats: `a` unless `b` is less.
fn py_min(a: f64, b: f64) -> f64 {
    if b < a {
        b
    } else {
        a
    }
}

/// `math.floor` or `math.ceil` (`round`) of a float, as an int. Past 127 bits it saturates: Python's
/// int would only be further from every width, which a `min` or `max` then leaves aside. One that
/// isn't finite is refused, as Python raises `OverflowError` or `ValueError` for it.
fn whole(x: f64, round: fn(f64) -> f64) -> Result<i128, Fail> {
    if !x.is_finite() {
        return Err(Refusal::invalid(
            "a window's size that isn't a finite number (Python raises OverflowError)",
        )
        .into());
    }
    Ok(round(x) as i128)
}

/// `windows._time`: the instant `us` microseconds after the epoch.
fn time(us: i128) -> Result<Timestamp, Fail> {
    i64::try_from(us)
        .ok()
        .and_then(Timestamp::from_unix_micros)
        .ok_or_else(|| {
            Refusal::invalid(
                "a window past the times Python can represent (Python raises OverflowError)",
            )
            .into()
        })
}

/// Python's `i <= x` for an int and a finite float: exact, whatever their magnitudes.
fn int_le_float(i: i128, x: f64) -> bool {
    const TWO_POW_127: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;
    if x.is_nan() {
        return false;
    }
    if x >= TWO_POW_127 {
        return true;
    }
    if x < -TWO_POW_127 {
        return false;
    }
    // An int is at most `x` exactly when it is at most `floor(x)`, an i128 here.
    i <= x.floor() as i128
}

/// `math.ceil` of a float that holds an integer of at most 127 bits once rounded up.
fn ceil(x: f64) -> i128 {
    x.ceil() as i128
}

/// Python's `n / d` for ints `n >= 0` and `d >= 1`: the exact quotient rounded once to the nearest
/// double, ties to even (CPython's `long_true_divide` is correctly rounded; dividing two casts would
/// round twice past 2^53).
pub(crate) fn true_div(n: i128, d: i128) -> Result<f64, Fail> {
    let (Ok(n), Ok(d)) = (u128::try_from(n), u64::try_from(d)) else {
        return Err(Refusal::invalid("a window's division out of range").into());
    };
    if d == 0 {
        return Err(
            Refusal::invalid("a division by zero (Python raises ZeroDivisionError)").into(),
        );
    }
    if n == 0 {
        return Ok(0.0);
    }
    let d = u128::from(d);
    let n_bits = 128 - n.leading_zeros() as i32;
    let d_bits = 128 - d.leading_zeros() as i32;
    // Scale `n` so the quotient has at least 56 bits: 53 kept, a rounding bit and more. `d` is below
    // 2^64, so the scaled `n` stays below 2^120.
    let shift = (d_bits + 56 - n_bits).max(0);
    let scaled = n << shift;
    let q = scaled / d;
    let sticky = !scaled.is_multiple_of(d);
    let extra = (128 - q.leading_zeros() as i32) - 53;
    let mut mantissa = q >> extra;
    let rest = q & ((1u128 << extra) - 1);
    let half = 1u128 << (extra - 1);
    let mut exponent = extra - shift;
    if rest > half || (rest == half && (sticky || mantissa & 1 == 1)) {
        mantissa += 1;
        if mantissa == 1u128 << 53 {
            mantissa >>= 1;
            exponent += 1;
        }
    }
    // At most 53 bits times a power of two: both conversions are exact.
    Ok((mantissa as f64) * 2f64.powi(exponent))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int_division_rounds_as_python_s() {
        // Python's `n / d`, `math.ceil(n / d)`.
        let cases: [(i128, i128, f64, i128); 10] = [
            (
                1_210_809_600_000_000,
                3,
                403_603_200_000_000.0,
                403_603_200_000_000,
            ),
            (480_000_000, 1, 480_000_000.0, 480_000_000),
            (3_000_000_000, 7, 428_571_428.571_428_6, 428_571_429),
            (
                1_152_921_504_606_846_977,
                3,
                3.843_071_682_022_823e17,
                384_307_168_202_282_304,
            ),
            (
                1_180_591_620_717_411_315_769,
                1999,
                5.905_911_059_116_614e17,
                590_591_105_911_661_440,
            ),
            (
                100_000_000_000_000_001,
                2001,
                49_975_012_493_753.125,
                49_975_012_493_754,
            ),
            (
                9_007_199_254_740_993,
                1,
                9_007_199_254_740_992.0,
                9_007_199_254_740_992,
            ),
            (
                9_007_199_254_740_995,
                2,
                4_503_599_627_370_498.0,
                4_503_599_627_370_498,
            ),
            (
                123_456_789_012_345_678_901,
                977,
                1.263_631_412_613_568_8e17,
                126_363_141_261_356_880,
            ),
            (7, 2, 3.5, 4),
        ];
        for (n, d, quotient, ceiling) in cases {
            let q = true_div(n, d).unwrap();
            assert_eq!(q.to_bits(), quotient.to_bits(), "{n} / {d}");
            assert_eq!(ceil(q), ceiling, "ceil({n} / {d})");
        }
    }

    #[test]
    fn ints_compare_with_floats_exactly() {
        assert!(int_le_float(90_000_000, 60_000_000.0 * 1.5));
        assert!(!int_le_float(90_000_001, 60_000_000.0 * 1.5));
        assert!(int_le_float(i128::MAX, f64::INFINITY));
        assert!(!int_le_float((1 << 53) + 1, (1u64 << 53) as f64));
    }

    fn at(text: &str) -> Timestamp {
        Timestamp::parse_iso(text).unwrap()
    }

    #[test]
    fn a_walk_grows_by_four_while_nothing_matches() {
        let span = Span::window(at("2026-10-28T12:00:00Z"), 3600).unwrap();
        let mut walk = TimeWalk::start(span, true, None);
        let mut windows = Vec::new();
        while let Some(w) = walk.next(0, 11, None).unwrap() {
            windows.push((w.start.iso_us(), w.end.iso_us(), w.lo_inc, w.hi_inc));
        }
        let expected = [
            (
                "2026-10-28T11:59:00.000000Z",
                "2026-10-28T12:00:00.000000Z",
                false,
                true,
            ),
            (
                "2026-10-28T11:55:00.000000Z",
                "2026-10-28T11:59:00.000000Z",
                false,
                true,
            ),
            (
                "2026-10-28T11:39:00.000000Z",
                "2026-10-28T11:55:00.000000Z",
                false,
                true,
            ),
            (
                "2026-10-28T11:00:00.000000Z",
                "2026-10-28T11:39:00.000000Z",
                false,
                true,
            ),
        ];
        assert_eq!(windows.len(), expected.len());
        for (got, (start, end, lo, hi)) in windows.iter().zip(expected) {
            assert_eq!(got, &(start.to_string(), end.to_string(), lo, hi));
        }
    }

    #[test]
    fn a_walk_oldest_first_reads_half_open_windows_from_the_start() {
        let span = Span::absolute(at("2026-10-28T11:30:00Z"), at("2026-10-28T12:00:00Z"));
        let mut walk = TimeWalk::start(span, false, None);
        let first = walk.next(0, 4, None).unwrap().unwrap();
        assert_eq!(
            (
                first.start.iso_us(),
                first.end.iso_us(),
                first.lo_inc,
                first.hi_inc
            ),
            (
                "2026-10-28T11:30:00.000000Z".to_string(),
                "2026-10-28T11:31:00.000000Z".to_string(),
                true,
                false
            )
        );
        // Two rows found in the first minute: twice the width they say holds the other two, at
        // least twice the last window.
        let second = walk.next(2, 4, None).unwrap().unwrap();
        assert_eq!(
            (second.start.iso_us(), second.end.iso_us()),
            (
                "2026-10-28T11:31:00.000000Z".to_string(),
                "2026-10-28T11:33:00.000000Z".to_string()
            )
        );
    }

    // ---- Python's walk tests, same vectors

    const T: &str = "2026-11-18T10:00:00Z";
    const HOUR: i64 = 3_600;
    const DAY: i64 = 86_400;

    /// A window's width in minutes, as hosted's tests read it: its bounds' nanoseconds apart over
    /// `60e9`.
    fn minutes_of(w: &Span) -> f64 {
        let ns = i128::from(w.end.unix_micros() - w.start.unix_micros()) * 1_000;
        ns as f64 / 60e9
    }

    /// `walk_all`: every window of `walk` when each holds `found` rows of the `need`.
    fn walk_all(mut walk: TimeWalk, found: i128, need: i128) -> Vec<Span> {
        let mut out = Vec::new();
        while let Some(w) = walk.next(found, need, None).unwrap() {
            out.push(w);
        }
        out
    }

    /// Whether `windows` cover `span` exactly once: in time order, each starting where the one
    /// before ends, exactly one of them holding that instant.
    fn tiles(windows: &[Span], span: &Span) -> bool {
        let mut sorted: Vec<&Span> = windows.iter().collect();
        sorted.sort_by_key(|w| (w.start.unix_micros(), w.end.unix_micros()));
        let (Some(first), Some(last)) = (sorted.first(), sorted.last()) else {
            return false;
        };
        first.start == span.start
            && first.lo_inc == span.lo_inc
            && last.end == span.end
            && last.hi_inc == span.hi_inc
            && sorted
                .windows(2)
                .all(|pair| pair[0].end == pair[1].start && pair[0].hi_inc != pair[1].lo_inc)
    }

    #[test]
    fn a_search_that_finds_nothing_reads_its_range_once_in_windows_four_times_wider_each_time() {
        let t = at(T);
        let cases: [(i64, &[f64]); 3] = [
            (HOUR, &[1.0, 4.0, 16.0, 39.0]),
            // The last takes the rest rather than leave 75 minutes for a seventh.
            (DAY, &[1.0, 4.0, 16.0, 64.0, 256.0, 1099.0]),
            (
                7 * DAY,
                &[1.0, 4.0, 16.0, 64.0, 256.0, 1024.0, 4096.0, 4619.0],
            ),
        ];
        for (length, expected) in cases {
            let start = Timestamp::from_unix_micros(t.unix_micros() - length * 1_000_000).unwrap();
            // (t - d, t] and [start, end).
            for span in [Span::window(t, length).unwrap(), Span::absolute(start, t)] {
                for newest_first in [true, false] {
                    let windows = walk_all(TimeWalk::start(span, newest_first, None), 0, 101);
                    let got: Vec<f64> = windows.iter().map(minutes_of).collect();
                    assert_eq!(got, expected, "{length} s, newest first {newest_first}");
                    assert!(tiles(&windows, &span));
                    // It starts where the order does: the range's newest minute, or its oldest.
                    let first = windows[0];
                    if newest_first {
                        assert_eq!(first.end, t);
                        assert_eq!(minutes_of(&first), 1.0);
                    } else {
                        assert_eq!(first.start, start);
                        assert_eq!(minutes_of(&first), 1.0);
                    }
                }
            }
        }
    }

    #[test]
    fn after_rows_match_the_next_window_is_sized_from_them_and_at_least_doubles() {
        let span = Span::window(at(T), 7 * DAY).unwrap();
        let mut dense = TimeWalk::start(span, true, None);
        dense.next(0, 1, None).unwrap();
        // 60 of the 101 rows the page needs were in the first minute: twice the width that holds
        // the other 41 at that rate is 1.4 minutes, under twice the last window.
        let w = dense.next(60, 101, None).unwrap().unwrap();
        assert_eq!(minutes_of(&w), 2.0);
        let mut sparse = TimeWalk::start(span, true, None);
        sparse.next(0, 1, None).unwrap();
        // One row in the first minute: 100 more would take 100 minutes at that rate; twice that.
        let w = sparse.next(1, 101, None).unwrap().unwrap();
        assert_eq!(minutes_of(&w), 200.0);
        // Nothing more in those 200 minutes: the rate is no guide any more, and the walk widens
        // fourfold again.
        let w = sparse.next(1, 101, None).unwrap().unwrap();
        assert_eq!(minutes_of(&w), 800.0);
    }

    #[test]
    fn a_window_is_sized_to_a_fifth_of_one_statement_s_caps_by_what_the_walk_read() {
        assert_eq!((WINDOW_BYTES, WINDOW_SECONDS), (2_000_000_000, 6.0)); // of 10 GB and 30 s
                                                                          // The walk sizes windows; it changes no cap.
        let max_bytes = crate::evaluate::monitor_query_settings()
            .into_iter()
            .find(|(name, _)| name == "max_bytes_to_read")
            .map(|(_, value)| value);
        assert_eq!(
            max_bytes,
            Some(crate::value::SettingValue::Int(MAX_BYTES_TO_READ as i64))
        );
        let span = Span::window(at(T), 7 * DAY).unwrap();
        let mut walk = TimeWalk::start(span, true, None);
        let width = |walk: &mut TimeWalk, remaining: Option<f64>| {
            minutes_of(&walk.next(0, 1, remaining).unwrap().unwrap())
        };
        assert_eq!(width(&mut walk, None), 1.0);
        walk.record(None, Some(800_000_000), Some(0.5)); // the first minute: 0.8 GB, half a second
        assert_eq!(width(&mut walk, None), 2.5); // four minutes would read 3.2 GB; 2 GB at 0.8 a minute
        walk.record(None, Some(1_250_000_000), Some(7.5)); // 0.5 GB and 3 s a minute now
                                                           // Bytes, at the walk's 0.59 GB a minute overall, would allow 3.4 minutes; 6 s at the last
                                                           // window's 3 s a minute (more than the walk's 2.3 overall) allow 2: the time decides.
        assert_eq!(width(&mut walk, None), 2.0);
        walk.record(None, Some(10_000_000), Some(6.0));
        // Half of the 9 s left in the document's budget, at 3 s a minute.
        assert_eq!(width(&mut walk, Some(9.0)), 1.5);
        walk.record(None, Some(10_000_000), Some(4.5));
        // A window is never narrower than the first, however little is left.
        assert_eq!(width(&mut walk, Some(2.0)), 1.0);
        // A window ClickHouse said nothing about: the rates before it stand.
        walk.record(None, None, None);
        assert_eq!(width(&mut walk, Some(2.0)), 1.0);
    }

    #[test]
    fn the_walk_s_seconds_are_summed_as_python_3_12_sums_them() {
        // Uneven windows (0.1, 1.0 and 1.3 s) put the time cap's floor on a whole microsecond.
        // Python 3.12's `sum()` is compensated, so its fourth window is 52.5 minutes, and 39.375
        // with 9 s left (half of them). Summed left to right, each is a microsecond narrower.
        for (remaining, fourth) in [(None, 52.5), (Some(9.0), 39.375)] {
            let mut walk = TimeWalk::start(Span::window(at(T), 7 * DAY).unwrap(), true, None);
            let mut widths = vec![minutes_of(&walk.next(0, 1, None).unwrap().unwrap())];
            for seconds in [0.1, 1.0, 1.3] {
                walk.record(None, None, Some(seconds));
                widths.push(minutes_of(&walk.next(0, 1, remaining).unwrap().unwrap()));
            }
            assert_eq!(widths, [1.0, 4.0, 16.0, fourth], "{remaining:?} s left");
        }
    }

    #[test]
    fn a_walk_after_a_cursor_starts_at_its_time_inside_the_range() {
        let t = at(T);
        let span = Span::window(t, HOUR).unwrap();
        let minute = 60_000_000i64;
        let ns = |us: i64| us * 1_000;
        // A nanosecond inside a microsecond.
        let cursor = ns(t.unix_micros() - 10 * minute) + 789;
        let newest = TimeWalk::start(span, true, Some(cursor))
            .next(0, 1, None)
            .unwrap()
            .unwrap();
        // From the cursor's microsecond back a minute, up to the range's own end: the seek leaves
        // out what is after it.
        let micros = |m: i64| Timestamp::from_unix_micros(t.unix_micros() - m * minute).unwrap();
        assert_eq!(
            (newest.start, newest.end, newest.lo_inc, newest.hi_inc),
            (micros(11), t, false, true)
        );
        let oldest = TimeWalk::start(span, false, Some(cursor))
            .next(0, 1, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            (oldest.start, oldest.end, oldest.lo_inc, oldest.hi_inc),
            (micros(60), micros(9), false, false)
        );
        // A cursor outside the range (a token isn't signed) starts the walk at the range's nearer
        // end.
        let before = TimeWalk::start(span, true, Some(ns(t.unix_micros() - 120 * minute)));
        assert_eq!(walk_all(before, 0, 101), vec![span]);
        let after = TimeWalk::start(span, true, Some(ns(t.unix_micros() + 60 * minute)))
            .next(0, 1, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            (after.start, after.end, after.lo_inc, after.hi_inc),
            (micros(1), t, false, true)
        );
    }

    /// Hosted's `_Transport` over stored rows that match nothing: a statement over `m` minutes reads
    /// `fixed` rows (the granules at its ends) plus `per_minute` rows a minute, each `row_bytes` long
    /// and read in `row_seconds`; its read summary says so, and `EXPLAIN ESTIMATE` of it answers that
    /// many rows. `typed`: the typed relation's (`fixed`, `per_minute`), read beside today's.
    struct Transport {
        fixed: i128,
        per_minute: i128,
        row_bytes: i128,
        row_seconds: f64,
        typed: Option<(i128, i128)>,
        /// What ClickHouse takes to plan a window's statements, whatever they read, and whether
        /// the estimate says how long it took.
        plan_seconds: f64,
        plan_said: bool,
        /// Seconds more the first window took than the rest would for its rows.
        first_slower: f64,
        /// The rows a minute `EXPLAIN ESTIMATE` answers, when it counts more than are read.
        estimated_per_minute: Option<i128>,
        /// The document's time left when the walk starts, and whether each window's seconds come
        /// off it.
        budget: f64,
        spends: bool,
    }

    /// What one walk read: each window's minutes and bytes (today's), the typed relation's bytes,
    /// and the minutes each estimate covered, a source at a time.
    #[derive(Default)]
    struct Walked {
        minutes: Vec<f64>,
        bytes: Vec<i128>,
        typed_bytes: Vec<i128>,
        estimates: Vec<f64>,
        /// Each window's seconds, and the document's time left when it was sized.
        seconds: Vec<f64>,
        left: Vec<f64>,
    }

    impl Walked {
        /// The minutes as hosted's tests round them (`round(minutes, 2)`).
        fn rounded(&self) -> Vec<f64> {
            self.minutes
                .iter()
                .map(|m| format!("{m:.2}").parse().unwrap())
                .collect()
        }
    }

    impl Transport {
        fn quiet() -> Transport {
            Transport::new(60_000, 1_200, 1_000, 0.000_000_5)
        }

        fn new(fixed: i128, per_minute: i128, row_bytes: i128, row_seconds: f64) -> Transport {
            Transport {
                fixed,
                per_minute,
                row_bytes,
                row_seconds,
                typed: None,
                plan_seconds: 0.0,
                plan_said: false,
                first_slower: 0.0,
                estimated_per_minute: None,
                budget: 60.0,
                spends: false,
            }
        }

        /// `fixed + int(per_minute * minutes)`.
        fn rows(fixed: i128, per_minute: i128, minutes: f64) -> i128 {
            fixed + (per_minute as f64 * minutes).trunc() as i128
        }

        /// `results._raw`'s walk over the last `length` seconds to T, newest first, no row matching
        /// (a page of 2 rows needs 3): each window recorded from its sources' summed summaries, and,
        /// after the first, the rest estimated once for every source when `window_estimates`
        /// (`None` from ClickHouse when `answers` is false).
        fn walk(&self, length: i64, window_estimates: bool, answers: bool) -> Walked {
            let span = Span::window(at(T), length).unwrap();
            let mut walk = TimeWalk::start(span, true, None);
            let mut walked = Walked::default();
            let mut left = self.budget;
            while let Some(w) = walk.next(0, 3, Some(left)).unwrap() {
                let m = minutes_of(&w);
                let today = Transport::rows(self.fixed, self.per_minute, m);
                let typed = self
                    .typed
                    .map(|(fixed, per_minute)| Transport::rows(fixed, per_minute, m));
                let rows = today + typed.unwrap_or(0);
                let elapsed = |rows: i128| (rows as f64 * self.row_seconds * 1e9).trunc() as i128;
                let ns = elapsed(today)
                    + typed.map_or(0, elapsed)
                    + (self.plan_seconds * 1e9).trunc() as i128
                    + if walk.windows() == 1 {
                        (self.first_slower * 1e9).trunc() as i128
                    } else {
                        0
                    };
                walked.minutes.push(m);
                walked.seconds.push(ns as f64 / 1e9);
                walked.left.push(left);
                if self.spends {
                    left -= ns as f64 / 1e9;
                }
                walked.bytes.push(today * self.row_bytes);
                walked
                    .typed_bytes
                    .push(typed.map_or(0, |rows| rows * self.row_bytes));
                walk.record(
                    Some(rows),
                    Some(rows * self.row_bytes),
                    (ns > 0).then(|| ns as f64 / 1e9),
                );
                if walk.windows() == 1 && window_estimates {
                    if let Some(rest) = walk.rest().unwrap() {
                        let m = minutes_of(&rest);
                        let per_minute = self.estimated_per_minute.unwrap_or(self.per_minute);
                        let mut rows = Transport::rows(self.fixed, per_minute, m);
                        walked.estimates.push(m);
                        if let Some((fixed, per_minute)) = self.typed {
                            rows += Transport::rows(fixed, per_minute, m);
                            walked.estimates.push(m);
                        }
                        let plan = (self.plan_said && answers).then_some(self.plan_seconds);
                        walk.estimated(answers.then_some(rows), plan).unwrap();
                    }
                }
                if left <= 0.0 {
                    break;
                }
            }
            walked
        }

        /// Whether every window but the first, a remainder and one held to the first's width was
        /// sized within the caps: 2 GB, and 6 seconds or half the time left, whichever is less.
        fn within_caps(&self, walked: &Walked) -> Result<(), String> {
            let last = walked.minutes.len() - 1;
            for (i, minutes) in walked.minutes.iter().enumerate() {
                let bytes = walked.bytes[i] + walked.typed_bytes[i];
                let allowed = WINDOW_SECONDS.min(walked.left[i] / 2.0);
                let held = (minutes - 1.0).abs() < 1e-9;
                if i == 0 || i == last || held {
                    continue;
                }
                if bytes > WINDOW_BYTES || walked.seconds[i] > allowed + 1e-4 {
                    return Err(format!(
                        "window {i} of {minutes} minutes: {bytes} bytes, {} s of {allowed} s",
                        walked.seconds[i]
                    ));
                }
            }
            Ok(())
        }
    }

    #[test]
    fn dense_data_takes_more_windows_each_sized_under_the_caps_from_clickhouse_s_read_summary() {
        // At 50 kB a row, 10,000 rows a statement and 7,000 a minute, a minute reads 0.85 GB, and
        // later windows target 2 GB, with up to 3 GB for the remainder.
        let walked = Transport::new(10_000, 7_000, 50_000, 0.000_001).walk(HOUR, true, true);
        assert_eq!(walked.estimates, [59.0]); // asked once, for the rest after the first window
        assert_eq!(walked.minutes[0], 1.0);
        assert!((walked.minutes.iter().sum::<f64>() - 60.0).abs() <= 0.1);
        assert!(walked.minutes.len() > 10);
        let (rest, sized) = walked.bytes.split_last().unwrap();
        assert!(sized.iter().all(|read| *read <= WINDOW_BYTES));
        assert!(*rest as f64 <= WINDOW_BYTES as f64 * REST_SLACK); // the rest takes half again
    }

    #[test]
    fn where_windows_would_cost_more_than_they_save_the_rest_is_read_at_once() {
        // Rows at half a microsecond each, 1 kB. A quiet installation, 60,000 rows of boundary
        // granules a statement and 1,200 rows a minute: an hour's rest reads about twice what its
        // first minute did, so it is one window; a day's rest reads 29 times as much, so windows go
        // on, none narrower than the 49 minutes whose rows cost what that first minute read.
        let model = |fixed, per_minute| Transport::new(fixed, per_minute, 1_000, 0.000_000_5);
        assert_eq!(
            model(60_000, 1_200).walk(HOUR, true, true).rounded(),
            [1.0, 59.0]
        );
        assert_eq!(
            model(60_000, 1_200).walk(DAY, true, true).rounded(),
            [1.0, 49.29, 197.15, 788.6, 403.96]
        );
        // A busy one, 10,000 and 7,000: an hour's rest would take a fifth of a second, so it is one
        // window; a day's walks fourfold until a window would read 2 GB, then holds there.
        assert_eq!(
            model(10_000, 7_000).walk(HOUR, true, true).rounded(),
            [1.0, 59.0]
        );
        let busy = model(10_000, 7_000).walk(DAY, true, true);
        assert_eq!(
            busy.rounded(),
            [1.0, 4.0, 16.0, 64.0, 256.0, 283.0, 283.0, 283.0, 249.99]
        );
        assert_eq!(busy.estimates, [1439.0]);
        assert!(busy.bytes.iter().all(|read| *read <= WINDOW_BYTES));
    }

    #[test]
    fn a_window_s_planning_time_is_not_counted_per_row() {
        // Statements that take 0.6 s to plan, then read 9 rows of boundary granules and 300,000
        // rows a minute at 3 microseconds each: 0.9 s a minute. Counted per row, the planning holds
        // the walk to narrower windows; with the estimate's 0.6 s taken off, each window is sized
        // for its rows' time alone, and an hour takes one window fewer.
        let mut model = Transport::new(9, 300_000, 1_000, 0.000_003);
        model.plan_seconds = 0.6;
        let walked = model.walk(HOUR, true, true).rounded();
        assert_eq!(
            walked,
            [1.0, 3.0, 4.0, 4.33, 4.48, 4.56, 4.62, 4.65, 4.68, 4.7, 4.71, 4.73, 4.74, 5.8]
        );
        model.plan_said = true;
        assert_eq!(
            model.walk(HOUR, true, true).rounded(),
            [1.0, 4.0, 5.0, 5.0, 5.0, 5.0, 5.0, 5.0, 5.0, 5.0, 5.0, 5.0, 5.0]
        );
    }

    #[test]
    fn a_window_whose_time_past_the_plan_is_within_its_variation_gives_no_rate() {
        // A quiet hour: 9 rows a window, the estimate counting the 868 rows a minute of whole
        // granules, 0.65 s of planning. The first window takes half a second more, as a statement
        // planned again may. Taken as 54 ms a row it would hold the walk to minute windows; within
        // the planning's own variation, it gives no rate, and the windows grow as with none.
        let mut model = Transport::new(9, 0, 1_000, 0.000_001);
        model.plan_seconds = 0.65;
        model.plan_said = true;
        model.estimated_per_minute = Some(868);
        model.first_slower = 0.49;
        assert_eq!(
            model.walk(HOUR, true, true).rounded(),
            [1.0, 4.0, 16.0, 39.0]
        );
    }

    #[test]
    fn an_estimate_slower_than_the_first_window_does_not_make_the_rest_cheap() {
        // An hour of 100,000 rows a minute at 100 bytes: the first minute took 1.1 s and the
        // estimate of the rest 1.2 s, so the minute's time past planning is nothing and gives no
        // rate. The rest is not read at once on that; with 17.7 s left, quiet windows grow
        // fourfold. An estimate of rows within four times the first's still reads the rest: the
        // estimate's 1.2 s of planning and no work past it fit the 6 s target.
        for (rest_rows, minutes) in [(5_900_000, 4.0), (400_000, 59.0)] {
            let mut walk = TimeWalk::start(Span::window(at(T), HOUR).unwrap(), true, None);
            walk.next(0, 3, Some(20.0)).unwrap().unwrap();
            walk.record(Some(100_000), Some(10_000_000), Some(1.1));
            walk.estimated(Some(rest_rows), Some(1.2)).unwrap();
            let next = walk.next(0, 3, Some(17.7)).unwrap().unwrap();
            assert_eq!(minutes_of(&next), minutes, "{rest_rows} rows");
        }
    }

    #[test]
    fn a_remainder_of_few_rows_is_still_bounded_by_the_time_the_first_window_took() {
        // An hour whose first minute read 100,000 rows and 10 MB in 16 s, and whose estimate of
        // the rest, 400,000 rows, took 9 s: the minute's time past planning is within its
        // variation, so it gives no rate. Read at once, 59 such minutes would take about 37 s,
        // past a statement's 30 s. With 35 s left, the rest is held to the 6 s target at the
        // 16 s a minute took, as its 9 s of planning and 7 s of work for each 100,000 rows, 37 s,
        // don't fit it; the next window is the one-minute minimum: 16 s, and the page
        // can still finish within the call's 60 s.
        let mut walk = TimeWalk::start(Span::window(at(T), HOUR).unwrap(), true, None);
        walk.next(0, 3, Some(60.0)).unwrap().unwrap();
        walk.record(Some(100_000), Some(10_000_000), Some(16.0));
        walk.estimated(Some(400_000), Some(9.0)).unwrap();
        let next = walk.next(0, 3, Some(35.0)).unwrap().unwrap();
        assert_eq!(minutes_of(&next), 1.0);
        assert!(16.0 * minutes_of(&next) <= 30.0);
        assert!(16.0 + 9.0 + 16.0 * minutes_of(&next) < 60.0);
    }

    #[test]
    fn short_of_time_a_window_all_planning_still_bounds_the_next() {
        // An hour of 100,000 rows a minute at 100 bytes: a window plans for 0.6 s and its rows take
        // 0.5 s a minute. The first minute, 1.1 s, is within its variation of the planning, so it
        // gives no rate per row. With 1.5 s left after it and the estimate, the next window may
        // take 0.75 s: no more than the first minute, the narrowest window. With a minute's
        // budget, quiet windows still grow fourfold.
        for (left, minutes) in [(1.5, 1.0), (57.7, 4.0)] {
            let mut walk = TimeWalk::start(Span::window(at(T), HOUR).unwrap(), true, None);
            assert_eq!(
                minutes_of(&walk.next(0, 3, Some(3.2)).unwrap().unwrap()),
                1.0
            );
            walk.record(Some(100_000), Some(10_000_000), Some(1.1));
            walk.estimated(Some(5_900_000), Some(0.6)).unwrap();
            let next = walk.next(0, 3, Some(left)).unwrap().unwrap();
            assert_eq!(minutes_of(&next), minutes, "{left} s left");
        }
    }

    #[test]
    fn a_window_whose_time_gives_no_rate_is_bounded_at_exactly_its_six_seconds() {
        // An hour of 100,000 rows a minute at 100 bytes, each minute 0.1 s of planning and 7.9 s
        // of rows. The first minute took 8 s, and the estimate of the rest 6 s, so the minute's time
        // past planning gives no rate. Whether the next window may take a little under 6 s, exactly
        // 6 s or 6 s of more time left, the time per microsecond the minute took holds it to a
        // minute, under 30 s; four minutes would take 31.7 s.
        for left in [11.9, 12.0, 12.1, 46.0] {
            let mut walk = TimeWalk::start(Span::window(at(T), HOUR).unwrap(), true, None);
            walk.next(0, 3, Some(60.0)).unwrap().unwrap();
            walk.record(Some(100_000), Some(10_000_000), Some(8.0));
            walk.estimated(Some(5_900_000), Some(6.0)).unwrap();
            let next = walk.next(0, 3, Some(left)).unwrap().unwrap();
            let minutes = minutes_of(&next);
            assert_eq!(minutes, 1.0, "{left} s left");
            assert!(0.1 + 7.9 * minutes < CLICKHOUSE_MAX_EXECUTION_TIME_SECONDS);
        }
    }

    #[test]
    fn with_planning_time_dense_windows_stay_within_the_time_and_byte_caps() {
        // 0.6 s to plan a window's statements. Each case reads past that in its first minute, so
        // the planning comes off a real rate.
        let planned = |fixed, per_minute, row_bytes, row_seconds| {
            let mut model = Transport::new(fixed, per_minute, row_bytes, row_seconds);
            model.plan_seconds = 0.6;
            model.plan_said = true;
            model
        };
        let mut cases: Vec<(&str, Transport, i64)> = Vec::new();
        // The time cap: 200,000 rows a minute of 100 bytes at 5 µs each, a second a minute.
        cases.push(("time", planned(10_000, 200_000, 100, 0.000_005), HOUR));
        // The byte cap: 7,000 rows a minute of 50 kB at a microsecond each.
        cases.push(("bytes", planned(10_000, 7_000, 50_000, 0.000_001), HOUR));
        // The time cap over a day, with 20 seconds left that each window's time comes off.
        let mut shrinking = planned(10_000, 50_000, 100, 0.000_005);
        shrinking.budget = 20.0;
        shrinking.spends = true;
        cases.push(("shrinking", shrinking, DAY));
        let mut shrinking_unsaid = planned(10_000, 50_000, 100, 0.000_005);
        shrinking_unsaid.budget = 20.0;
        shrinking_unsaid.spends = true;
        shrinking_unsaid.plan_said = false;
        cases.push(("shrinking, unsaid", shrinking_unsaid, DAY));
        let mut shrinking_typed = planned(5_000, 25_000, 100, 0.000_005);
        shrinking_typed.typed = Some((5_000, 25_000));
        shrinking_typed.budget = 20.0;
        shrinking_typed.spends = true;
        cases.push(("shrinking, typed", shrinking_typed, DAY));
        // Typed records read beside today's, each half the rows.
        let mut typed = planned(5_000, 100_000, 100, 0.000_005);
        typed.typed = Some((5_000, 100_000));
        cases.push(("typed", typed, HOUR));
        let mut typed_bytes = planned(5_000, 3_500, 50_000, 0.000_001);
        typed_bytes.typed = Some((5_000, 3_500));
        cases.push(("typed bytes", typed_bytes, HOUR));
        // An estimate that doesn't say how long it took: the planning counts per row, as before.
        let mut unsaid = planned(10_000, 200_000, 100, 0.000_005);
        unsaid.plan_said = false;
        cases.push(("unsaid", unsaid, HOUR));
        for (what, model, length) in &cases {
            for answers in [true, false] {
                let walked = model.walk(*length, true, answers);
                assert!(walked.minutes.len() > 2, "{what}: {:?}", walked.rounded());
                if let Err(why) = model.within_caps(&walked) {
                    panic!("{what}, answers {answers}: {why}: {:?}", walked.rounded());
                }
            }
        }
    }

    #[test]
    fn a_read_without_window_estimates_asks_for_none_and_walks_as_when_the_estimate_gives_no_answer(
    ) {
        // 1, 4 and 16 minutes, then the rest, the windows a read takes when ClickHouse's estimate
        // gives no answer; the summaries still size them. With the estimate, the quiet hour's rest
        // would be one window.
        let marked = Transport::quiet().walk(HOUR, false, true);
        let unanswered = Transport::quiet().walk(HOUR, true, false);
        assert_eq!(marked.rounded(), [1.0, 4.0, 16.0, 39.0]);
        assert_eq!(unanswered.rounded(), marked.rounded());
        assert!(marked.estimates.is_empty());
        assert_eq!(
            Transport::quiet().walk(HOUR, true, true).rounded(),
            [1.0, 59.0]
        );
        let busy = Transport::new(10_000, 7_000, 50_000, 0.000_001).walk(DAY, false, true);
        assert!(busy.estimates.is_empty());
        assert!((busy.minutes.iter().sum::<f64>() - 1440.0).abs() <= 0.1);
        let (rest, sized) = busy.bytes.split_last().unwrap();
        assert!(sized.iter().all(|read| *read <= WINDOW_BYTES));
        assert!(*rest as f64 <= WINDOW_BYTES as f64 * REST_SLACK);
    }

    #[test]
    fn the_estimate_counts_every_source_the_first_window_read() {
        // Typed records dense (50,000 rows a minute) and ordinary spans sparse (10): the rest is
        // estimated for both sources, as the first window's read summary counted both, so the typed
        // relation's windows stay sized to the 2 GB target instead of one statement over the rest
        // of the day.
        let transport = Transport {
            typed: Some((10_000, 50_000)),
            ..Transport::new(1_000, 10, 1_000, 0.000_000_5)
        };
        let walked = transport.walk(DAY, true, true);
        assert_eq!(walked.estimates, [1439.0, 1439.0]); // today's view and the typed relation
        assert!((walked.minutes.iter().sum::<f64>() - 1440.0).abs() <= 0.1);
        assert!(walked.minutes.len() > 10);
        let (rest, sized) = walked.typed_bytes.split_last().unwrap();
        assert!(sized.iter().all(|read| *read <= WINDOW_BYTES));
        assert!(*rest as f64 <= WINDOW_BYTES as f64 * REST_SLACK);
    }
}
