//! Struct's alert card in Slack, hosted on the delivery queue: the hosted service's standard card,
//! posted once and edited over its firing's life. [`cards::step`] says what to do, one answer at a
//! time; this host does it and passes each answer back.
//!
//! - **The card's state** is the hosted service's own JSON, on the firing it belongs to
//!   (`evaluation_details.slack_cards.<channel>`), in the installation's tables: claimed under a
//!   60-second lease ([`cards::LEASE_SECONDS`]) by every change to the card, and merged one patch
//!   at a time, by the statements the hosted service runs (`claim_slack_card`,
//!   `merge_slack_card_state`). A save that records the card's message also records it as the
//!   receiver's thread (`dispatch_threads.slack.<channel>`), in the same statement.
//! - **Slack's calls** go through `struct-notify` ([`struct_notify::SlackSender::post_message`] and
//!   [`struct_notify::SlackSender::update_message`]) with the receiver's bot token, each answer
//!   classified as a plain message's is.
//! - **Which firings get a card** ([`takes_card`]): the hosted service's rule ([`cards::handles`]),
//!   for the families this release posts ([`CARD_FAMILIES`]: the threshold family, A, a value
//!   unusual for its time, C, an anomaly monitor's, and "went quiet", E: a monitor that alerts when
//!   nothing arrives or the newest is too old, and any monitor's no-data alert). A monitor
//!   whose cards roll up into one per channel (`rollup.rolls_up`: a threshold or template monitor
//!   that groups) posts one card for its groups ([`ROLLUP_FAMILIES`]: A while one group fires, B's
//!   several-groups card from the second, and E's), whose episode the card machine runs: this host
//!   answers its reads of the monitor's firings from the installation's tables, and of its groups'
//!   series from [`ChartSeries::read_groups`] (`GET /monitors/{id}/timeseries` with `end`).
//!   Unlike the hosted service's, the monitor's no-data alert never shares that card, which would
//!   count it with the groups over the limit ([`shares_card`]): it keeps the plain message while
//!   the groups' card is open, and otherwise gets a card of its own. The card's join events are
//!   logged, and it spaces and records its own reminders, so the ledger's check for a reminder
//!   already replied with is left to it. A monitor made from a template is in the
//!   threshold family when the sender knows its template's display name
//!   ([`NativeSender::with_template_names`], the installation's template catalog), which its card
//!   is worded with, as the hosted card is; a template not there keeps the plain message. Every
//!   other firing keeps the plain message. A
//!   firing that already has a card in the channel keeps it for its life, and one whose page went
//!   out as the plain message (`slack_threads`, which every page posted before this release
//!   wrote) keeps that for its life: its reminders and all-clear reply in its thread.
//! - **What the card shows** is the hosted service's card with no mute menu, and with its chart
//!   where the installation can draw and upload one ([`Charts`]). An A card's chart is the hosted
//!   service's alert trend chart: its series read as the API's monitor chart reads it
//!   ([`ChartSeries`], `GET /monitors/{id}/timeseries`), drawn by `struct-alerts-png` in the chart
//!   font, uploaded to Slack as a file shared nowhere, and edited into the card once Slack can show
//!   it, all within [`cards::CHART_BUDGET_SECONDS`]. A card gets no chart, and reads as it did
//!   before charts, when the chart font couldn't be loaded, when no series source is given, or when
//!   the receiver's bot token lacks `files:write` or `files:read` ([`CHART_SCOPES`]); each is
//!   logged once. B's several-groups chart is drawn and uploaded the same way, under the same
//!   conditions; without them its upload is answered "nothing drawn". So is C's chart, the value
//!   against its learned band, from the evidence the card reads under the same conditions
//!   ([`ChartSeries::read_band`]): once when the card opens, within [`EVIDENCE_WAIT`], and again for
//!   a redraw. E's evidence, the last hour's columns and the last log line, comes from query
//!   documents ([`ChartSeries::read_document`]). Its words use it too, so it is read when the card
//!   opens whether or not the card may have a chart. The
//!   mute menu's entries (Unmute and the menu, [`CARD_ACTIONS`]) are shown only to a destination
//!   that holds its Slack app's signing secret ([`offers_mutes`]), whose clicks Struct takes
//!   ([`super::clicks`]); every other destination's posts and edits leave them out, as the hosted
//!   service draws a card it doesn't offer mutes on. Without a web address
//!   (`STRUCT_WEB_URL`), Open in Struct is taken out too, since it would link nowhere; an actions
//!   block left with no button is left out.
//! - **No metric or model catalog, no time zone.** The card names a metric by its own name, says
//!   nothing of a deprecated model, and reads times as UTC, as the hosted card does when its
//!   catalogs have nothing to say.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use futures::future::{join_all, BoxFuture};
use sqlx::postgres::PgRow;
use sqlx::Row;
use struct_alerts::cards::{
    self, Action, Buckets, CardEvent, CardFiring, CardMonitor, CardState, ChartImage, Context,
    Dispatch, EvidenceRead, Facts, OpenFiring, SeriesRead, StoredFiring,
};
use struct_alerts::cards_bgh::{self, BCard};
use struct_alerts::chart_layout::{Ink, Measure};
use struct_alerts::render::{FiringButtonValues, CARD_ACTIONS, OPEN_ACTION_ID};
use struct_alerts::rollup::{self, GroupSeries, GroupSeriesRead, RollupMonitor};
use struct_alerts::shared::{self, MonitorSource};
use struct_alerts::{py, seams};
use struct_alerts_png::Font;
use struct_notify::{Delivery, Destination, Outcome, Post, Receiver, Secret, Sent, Update};
use struct_ql::json::Json;
use struct_ql::parser::TextParser;
use tokio::sync::Semaphore;
use tokio::time::Instant;

use super::{q, NativeSender, Planned};

/// The families whose card this release posts: the threshold family's, the anomaly's and "went
/// quiet".
pub const CARD_FAMILIES: [&str; 3] = ["A", "C", "E"];
/// The families whose card this release posts on a monitor whose cards roll up: the threshold
/// family's while one group fires, from the second the several-groups card (B), and "went quiet"
/// (E) for its no-data alert.
pub const ROLLUP_FAMILIES: [&str; 3] = ["A", "B", "E"];
/// How often a held lease is tried again while a claim waits (Python's `LEASE_POLL_SECONDS`).
const LEASE_POLL: Duration = Duration::from_millis(500);
/// The zone of a mute until tomorrow 9 AM: the hosted service's for a workspace without a zone of
/// its own (`DEFAULT_TIME_ZONE`), since an installation has none.
pub(super) const DEFAULT_ZONE: &str = "America/Los_Angeles";
const RETRY_AFTER_KEY: &str = "retry_after_until";

/// The scopes a bot token needs for the card's chart: to upload it and to see when Slack can show
/// it.
pub const CHART_SCOPES: [&str; 2] = ["files:write", "files:read"];
/// How long a token's scopes are trusted before Slack is asked again.
const SCOPES_FOR: Duration = Duration::from_secs(600);
/// How long Slack is given to name a token's scopes.
const SCOPES_WAIT: Duration = Duration::from_secs(3);
/// How long Slack is given to delete a chart the card doesn't show (best-effort).
const DELETE_WAIT: Duration = Duration::from_secs(5);
/// How long the card waits for Slack to show an upload when the card says nothing (Python's
/// `wait_for_image_file` default), and how often it asks.
const IMAGE_WAIT_SECONDS: f64 = 12.0;
const IMAGE_POLL: Duration = Duration::from_millis(400);
/// How long a roll-up card's series per group may take (Python's `READ_BUDGET_SECONDS`).
const GROUP_SERIES_WAIT: Duration = Duration::from_secs(8);
/// How long a family's evidence may take when its card opens (Python's `EVIDENCE_BUDGET_SECONDS`).
pub const EVIDENCE_WAIT: Duration = Duration::from_secs(3);

/// Where an A card's chart reads its series: the monitor's live chart, as the API's
/// `GET /monitors/{monitor_id}/timeseries` answers it with `window_seconds` and `bucket_seconds`
/// (its JSON: `buckets` of `at` and `value`, `groups` of `groupDimensions` and `buckets`), or why
/// not.
pub trait ChartSeries: Send + Sync {
    fn read(
        &self,
        monitor_id: &str,
        window_seconds: i64,
        bucket_seconds: i64,
    ) -> BoxFuture<'static, Result<serde_json::Value, String>>;

    /// The monitor's live chart per group, as the same route answers it with `end` alone (none:
    /// neither `start` nor `end`), which a roll-up card's groups are read from: the same JSON.
    fn read_groups(
        &self,
        monitor_id: &str,
        end: Option<DateTime<Utc>>,
    ) -> BoxFuture<'static, Result<serde_json::Value, String>>;

    /// What an anomaly card's chart is drawn from, read for the firing's `group`, opened at
    /// `started_at`, up to `end`, within `budget_seconds`: the anomaly's points over the chart's
    /// window and the group's learned bands, as the card keeps them (`kind`, `window`, `series`,
    /// `bands`, `model`); an empty object for a monitor that isn't one anomaly.
    fn read_band(
        &self,
        monitor_id: &str,
        group: &[(String, serde_json::Value)],
        started_at: DateTime<Utc>,
        end: DateTime<Utc>,
        budget_seconds: f64,
    ) -> BoxFuture<'static, Result<serde_json::Value, String>>;

    /// What a query `document` the card makes from its monitor's condition reads at `at`, within
    /// `budget_seconds`: its result, as the API's query route answers it.
    fn read_document(
        &self,
        document: serde_json::Value,
        at: DateTime<Utc>,
        budget_seconds: f64,
    ) -> BoxFuture<'static, Result<serde_json::Value, String>>;
}

/// What the card's chart is drawn and read with, and which bot tokens may upload it.
pub struct Charts {
    font: Arc<Font>,
    series: Arc<dyn ChartSeries>,
    /// Per token (its SHA-256), whether it holds [`CHART_SCOPES`], and since when that is known.
    scopes: Mutex<HashMap<String, (Instant, bool)>>,
}

impl Charts {
    pub fn new(font: Font, series: Arc<dyn ChartSeries>) -> Charts {
        Charts {
            font: Arc::new(font),
            series,
            scopes: Mutex::new(HashMap::new()),
        }
    }
}

/// When a chart's time ([`cards::CHART_BUDGET_SECONDS`]) runs out, if it starts now.
fn chart_budget() -> Instant {
    Instant::now() + Duration::from_secs_f64(cards::CHART_BUDGET_SECONDS)
}

/// A token's key in [`Charts`]'s memory of scopes: never the token itself.
fn token_key(token: &Secret) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, token.expose().as_bytes());
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The answer of [`ChartSeries::read`] as the card reads it: each bucket's time and its value when
/// it is a number; a bucket whose time doesn't read is left out.
pub fn series_read(answer: &serde_json::Value) -> SeriesRead {
    let buckets = |list: Option<&serde_json::Value>| -> Buckets {
        list.and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|bucket| {
                        let at = bucket.get("at").and_then(serde_json::Value::as_str)?;
                        let at = DateTime::parse_from_rfc3339(at).ok()?.with_timezone(&Utc);
                        let value = bucket.get("value").and_then(serde_json::Value::as_f64);
                        Some((at, value))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let groups = answer
        .get("groups")
        .and_then(serde_json::Value::as_array)
        .map(|groups| {
            groups
                .iter()
                .map(|group| {
                    let dimensions = match group.get("groupDimensions") {
                        Some(serde_json::Value::Object(fields)) => fields
                            .iter()
                            .map(|(key, value)| {
                                let value = Json::parse(&value.to_string()).unwrap_or(Json::Null);
                                (key.clone(), value)
                            })
                            .collect(),
                        _ => Vec::new(),
                    };
                    (dimensions, buckets(group.get("buckets")))
                })
                .collect()
        })
        .unwrap_or_default();
    SeriesRead {
        buckets: buckets(answer.get("buckets")),
        groups,
    }
}

/// The answer of [`ChartSeries::read_groups`] as a roll-up card reads it: each group's dimensions
/// and buckets as [`series_read`] reads them, how many groups the read left out, and the unit it
/// names.
pub fn group_series_read(answer: &serde_json::Value) -> GroupSeriesRead {
    let groups = series_read(answer)
        .groups
        .into_iter()
        .map(|(group_dimensions, buckets)| GroupSeries {
            group_dimensions,
            buckets,
        })
        .collect();
    GroupSeriesRead {
        groups,
        groups_truncated: answer
            .get("groupsTruncated")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0),
        unit_label: answer
            .get("unitLabel")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
    }
}

/// What a card reads of a delivery's monitor and firing, from their rows.
#[derive(Clone, Debug)]
pub(super) struct CardRead {
    pub monitor: CardMonitor,
    pub firing: CardFiring,
    /// Why the firing's row couldn't be read as the card reads it, when it couldn't: its Slack
    /// receivers then get nothing ([`route`]), since whether the firing has a card can't be told.
    pub unreadable: Option<String>,
}

/// The JSON text PostgreSQL wrote, read as Python reads it (integers apart from floats, objects in
/// their stored order), or why not. `jsonb` prints a large float by its digits (`1e100` as a 1 and
/// a hundred zeros), an integer past 128 bits, which [`Json::parse`] refuses where Python keeps it:
/// such a number is read as the nearest float instead, so one large number can't hide the rest of
/// a firing's details, its card among them.
fn read_json(text: &str) -> Result<Json, String> {
    Json::parse(text)
        .or_else(|refused| Json::parse(&wide_integers_as_floats(text)).map_err(|_| refused))
}

/// [`read_json`], or JSON null: for the monitor's columns, where what doesn't read keeps the plain
/// message (the card can't word the monitor).
fn json(text: &str) -> Json {
    read_json(text).unwrap_or(Json::Null)
}

/// `text` with each integer outside a string that doesn't fit 128 bits written as a float (`.0`
/// added). Every byte the scan looks for is ASCII, which never occurs inside a longer UTF-8
/// character, so the cuts fall between characters.
fn wide_integers_as_floats(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len().saturating_add(16));
    let (mut at, mut copied) = (0, 0);
    let (mut in_string, mut escaped) = (false, false);
    while let Some(&byte) = bytes.get(at) {
        if in_string {
            match (escaped, byte) {
                (true, _) => escaped = false,
                (false, b'\\') => escaped = true,
                (false, b'"') => in_string = false,
                _ => {}
            }
            at += 1;
        } else if byte == b'"' {
            in_string = true;
            at += 1;
        } else if byte == b'-' || byte.is_ascii_digit() {
            let start = at;
            at += 1;
            while bytes.get(at).is_some_and(|b| {
                b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-')
            }) {
                at += 1;
            }
            let token = text.get(start..at).unwrap_or_default();
            let digits = token.strip_prefix('-').unwrap_or(token);
            if !digits.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
                && token.parse::<i128>().is_err()
            {
                out.push_str(text.get(copied..at).unwrap_or_default());
                out.push_str(".0");
                copied = at;
            }
        } else {
            at += 1;
        }
    }
    out.push_str(text.get(copied..).unwrap_or_default());
    out
}

/// `text` from the row's column `name`, as JSON.
fn json_at(row: &PgRow, name: &str) -> Result<Json, sqlx::Error> {
    Ok(json(&row.try_get::<String, _>(name)?))
}

/// The card's firing from a row of `monitor_firings` (`details` and `grouped` its JSON as text),
/// and why its JSON couldn't be read, when it couldn't (that part read as null then).
pub(super) fn card_firing(
    row: &PgRow,
    id: &str,
) -> Result<(CardFiring, Option<String>), sqlx::Error> {
    let mut unreadable = None;
    let mut read = |name: &str, what: &str| -> Result<Json, sqlx::Error> {
        Ok(match read_json(&row.try_get::<String, _>(name)?) {
            Ok(json) => json,
            Err(why) => {
                unreadable.get_or_insert(format!("the firing's {what} couldn't be read: {why}"));
                Json::Null
            }
        })
    };
    let evaluation_details = read("details", "details")?;
    let group = match read("grouped", "group")? {
        Json::Object(pairs) => pairs,
        _ => Vec::new(),
    };
    let firing = CardFiring {
        id: row.try_get(id)?,
        state: row.try_get("state")?,
        started_at: row.try_get("started_at")?,
        ended_at: row.try_get("ended_at")?,
        query_value: row.try_get("query_value")?,
        evaluation_details,
        group,
    };
    Ok((firing, unreadable))
}

/// The card's monitor from the delivery's row. Its template's name is not read here:
/// [`NativeSender::card_facts`] gives it from the sender's template names.
pub(super) fn card_monitor(row: &PgRow) -> Result<CardMonitor, sqlx::Error> {
    let group_by_keys = match json_at(row, "group_by_keys_text")? {
        Json::Array(keys) => keys
            .into_iter()
            .filter_map(|key| match key {
                Json::Str(key) => Some(key),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let seconds =
        |name: &str| -> Result<i64, sqlx::Error> { Ok(i64::from(row.try_get::<i32, _>(name)?)) };
    Ok(CardMonitor {
        id: row.try_get("monitor_id")?,
        name: row.try_get("name")?,
        severity: row.try_get("severity")?,
        source: MonitorSource {
            source_type: row.try_get("source_type")?,
            source_config: json_at(row, "source_config_text")?,
        },
        evaluation_window_seconds: seconds("evaluation_window_seconds")?,
        cadence_seconds: seconds("cadence_seconds")?,
        for_seconds: seconds("for_seconds")?,
        no_data_threshold_seconds: seconds("no_data_threshold_seconds")?,
        threshold: json_at(row, "threshold_text")?,
        group_by_keys,
        last_evaluated_at: row.try_get("last_evaluated_at")?,
        template_name: None,
    })
}

/// Chart text measured by its length, for the chart this release never draws: a family's chart is
/// laid out by the card, then answered "nothing drawn".
struct NoChart;

impl Measure for NoChart {
    fn ink(&self, text: &str, size: u32) -> Ink {
        let size = f64::from(size);
        Ink {
            left: 0.0,
            top: 0.0,
            right: text.chars().count() as f64 * size * 0.6,
            bottom: size,
        }
    }
}

/// What the card is told when an operation starts, made fresh for each step (it holds no clock).
pub(super) struct Setting<'a> {
    pub now: DateTime<Utc>,
    pub site: &'a str,
    pub parser: &'a TextParser,
}

impl Setting<'_> {
    fn context<'s>(&'s self, nouns: &'s BTreeMap<String, String>) -> Context<'s> {
        Context {
            now: self.now,
            site: self.site,
            extra_nouns: nouns,
            values: &FiringButtonValues,
            measure: &NoChart,
            parser: self.parser,
            default_zone: DEFAULT_ZONE,
        }
    }
}

/// The facts of a card operation: the monitor and firing as the delivery read them, its open
/// firings (read only for a monitor that groups), and no catalog, zone or series.
pub(super) fn facts(read: &CardRead, open_firings: Option<Vec<OpenFiring>>) -> Facts {
    Facts {
        monitor: read.monitor.clone(),
        firing: read.firing.clone(),
        open_firings,
        zone: None,
        metric_display: seams::no_metric_display(),
        deprecation: Vec::new(),
        series: false,
    }
}

/// The display name `names` gives a template monitor's template (Python's
/// `get_template(str(config.get("template_id") or "")).metadata().display_name`); `None` for
/// another monitor, or a template `names` doesn't hold, whose card is then the plain message.
fn template_name(source: &MonitorSource, names: &BTreeMap<String, String>) -> Option<String> {
    if source.source_type != "template" {
        return None;
    }
    match source.source_config.get("template_id") {
        Some(Json::Str(id)) => names.get(id).cloned(),
        _ => None,
    }
}

/// Whether a monitor's cards roll up into one per channel (`rollup.rolls_up`); `None` where that
/// can't be told.
pub(super) fn rolls_up(monitor: &CardMonitor, parser: &TextParser) -> Option<bool> {
    let monitor = RollupMonitor {
        name: monitor.name.clone(),
        severity: monitor.severity.clone(),
        source: monitor.source.clone(),
        group_by_keys: monitor.group_by_keys.clone(),
        threshold: monitor.threshold.clone(),
        evaluation_window_seconds: monitor.evaluation_window_seconds,
    };
    rollup::rolls_up(&monitor, parser)
}

/// Whether the firing has a card in `channel` already.
pub(super) fn has_card(firing: &CardFiring, channel: &str) -> bool {
    matches!(
        cards::card_state(&firing.evaluation_details, channel),
        Some(Some(_))
    )
}

/// Whether `details` are a no-data alert's: the monitor's own firing, not one of its groups'.
fn is_no_data(details: &Json) -> bool {
    details.get("no_data_alert").is_some_and(Json::truthy)
}

/// Whether `other` can be on the card of `own`, both open firings of one monitor whose cards roll
/// up: its groups share a card, and its no-data alert is only ever on its own.
fn shares_card(own: &CardFiring, other: &CardFiring) -> bool {
    own.id == other.id
        || !(is_no_data(&own.evaluation_details) || is_no_data(&other.evaluation_details))
}

/// Whether the card of the monitor's groups is open in `channel`: a group that still fires is on it.
fn groups_card_open(facts: &Facts, channel: &str) -> bool {
    facts.open_firings.iter().flatten().any(|other| {
        !is_no_data(&other.evaluation_details)
            && matches!(cards::card_state(&other.evaluation_details, channel), Some(Some(_)))
    })
}

/// Whether the card in `channel` replied with a reminder less than `window_seconds` before `now`,
/// by the card's own record (`reminded_at`, saved right after the reply and before the card is
/// edited). A reminder tried again after its reply went out, because its edit failed or the
/// sender stopped, then refreshes the card instead of replying a second time.
pub(super) fn reminded_within(
    firing: &CardFiring,
    channel: &str,
    now: DateTime<Utc>,
    window_seconds: i64,
) -> bool {
    let Some(Some(state)) = cards::card_state(&firing.evaluation_details, channel) else {
        return false;
    };
    let reminded = state
        .get("reminded_at")
        .and_then(Json::as_str)
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok());
    reminded.is_some_and(|at| at.with_timezone(&Utc) > now - TimeDelta::seconds(window_seconds))
}

fn latest_wait_end() -> DateTime<Utc> {
    NaiveDate::from_ymd_opt(9999, 12, 31)
        .and_then(|day| day.and_hms_opt(23, 59, 59))
        .map_or(DateTime::<Utc>::MAX_UTC, |at| at.and_utc())
}

fn retry_after_until(firing: &CardFiring, channel: &str) -> Option<DateTime<Utc>> {
    let Some(Some(state)) = cards::card_state(&firing.evaluation_details, channel) else {
        return None;
    };
    state
        .get(RETRY_AFTER_KEY)
        .and_then(Json::as_str)
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc))
}

fn slack_wait(firing: &CardFiring, channel: &str, now: DateTime<Utc>) -> Option<Duration> {
    let left = retry_after_until(firing, channel)? - now;
    left.to_std().ok().filter(|left| !left.is_zero())
}

fn waited_until(
    now: DateTime<Utc>,
    wait: Duration,
    before: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    if wait.is_zero() {
        return None;
    }
    let latest = latest_wait_end();
    let until = TimeDelta::from_std(wait)
        .ok()
        .and_then(|wait| now.checked_add_signed(wait))
        .map_or(latest, |until| until.min(latest));
    Some(before.map_or(until, |before| before.max(until)))
}

fn waiting_for_slack(receiver: &Receiver, wait: Duration) -> Sent {
    Sent {
        receiver_id: receiver.id.clone(),
        kind: receiver.destination.kind(),
        outcome: Outcome::Retriable {
            kind: "slack_ratelimited".into(),
            error: "Slack asked this alert card to wait before its next call".into(),
            retry_after: Some(wait),
        },
        took: Duration::ZERO,
    }
}

/// Whether the receiver of `channel` gets this delivery as the card: one the firing has already
/// stays (a firing that joined a roll-up card points at it); a page the firing posted as the plain
/// message (`plain_thread`) stays that, and so does a no-data alert while the groups' card is open
/// ([`groups_card_open`]); otherwise the hosted service's rule, for the families this release posts
/// ([`CARD_FAMILIES`], or [`ROLLUP_FAMILIES`] on a monitor whose cards roll up, B only as its
/// several-groups card). Anything that can't be told keeps the plain message.
pub(super) fn takes_card(
    facts: &Facts,
    channel: &str,
    action: Dispatch,
    plain_thread: bool,
    setting: &Setting<'_>,
) -> bool {
    if has_card(&facts.firing, channel) {
        return true;
    }
    let Some(rolls) = rolls_up(&facts.monitor, setting.parser) else {
        return false;
    };
    let no_data = is_no_data(&facts.firing.evaluation_details);
    if plain_thread || (rolls && no_data && groups_card_open(facts, channel)) {
        return false;
    }
    let nouns = BTreeMap::new();
    let ctx = setting.context(&nouns);
    if cards::handles(facts, channel, action, &ctx) != Some(true) {
        return false;
    }
    cards::family(facts, setting.parser).is_some_and(|family| {
        let letter = family.letter.as_str();
        if rolls {
            ROLLUP_FAMILIES.contains(&letter)
                && (letter != "B" || cards_bgh::b_card(&family) == BCard::SeveralGroups)
        } else {
            CARD_FAMILIES.contains(&letter)
        }
    })
}

/// Where each receiver of a delivery goes ([`route`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Routes {
    /// Sent the plain message, by the notifier.
    pub plain: Vec<Receiver>,
    /// A card operation that is the delivery's send: its page, reminder or all-clear.
    pub sends: Vec<(Receiver, Option<i64>)>,
    /// A card operation that only refreshes the card, and never fails the delivery.
    pub refreshes: Vec<Receiver>,
    /// A Slack receiver sent nothing, because the firing's row couldn't be read as the card reads
    /// it: its send fails ([`refused`]).
    pub refused: Vec<Receiver>,
}

/// What [`route`] is told of a delivery.
pub(super) struct Routing<'a> {
    /// A reminder offer (`DISPATCH_REPEAT`).
    pub repeat: bool,
    /// A recovery hold: a card's reminder only refreshes the card.
    pub hold: bool,
    /// The receivers that get the card ([`takes_card`]).
    pub takes: &'a BTreeSet<String>,
    /// The receivers whose channel holds the firing's card.
    pub cards: &'a BTreeSet<String>,
    /// The card receivers whose card replied with this reminder already ([`reminded_within`]).
    pub reminded: &'a BTreeSet<String>,
    /// Every Slack receiver of the delivery.
    pub slack: &'a [Receiver],
    /// Each receiver's `repeat_interval_seconds`.
    pub intervals: &'a BTreeMap<String, Option<i64>>,
    /// The firing's row couldn't be read as the card reads it.
    pub unreadable: bool,
}

/// Where each receiver the ledger lets through goes: the plain message, a card send, a refresh of
/// the card, or (a Slack receiver of a firing whose row couldn't be read) nothing, its send failing.
/// A card's reminder becomes a refresh during a recovery hold, and when the card replied with it
/// already. A reminder offer also refreshes each card whose receiver the ledger held back.
pub(super) fn route(planned: Vec<Planned>, how: &Routing<'_>) -> Routes {
    let mut routes = Routes::default();
    let planned_ids: BTreeSet<String> = planned.iter().map(|p| p.receiver.id.clone()).collect();
    let is_slack = |id: &str| how.slack.iter().any(|receiver| receiver.id == id);
    for p in planned {
        let id = p.receiver.id.clone();
        if how.unreadable && is_slack(&id) {
            routes.refused.push(p.receiver);
        } else if !how.takes.contains(&id) {
            routes.plain.push(p.receiver);
        } else if how.hold || (how.repeat && how.reminded.contains(&id)) {
            routes.refreshes.push(p.receiver);
        } else {
            let interval = how.intervals.get(&id).copied().flatten();
            routes.sends.push((p.receiver, interval));
        }
    }
    if how.repeat && !how.unreadable {
        for receiver in how.slack {
            if how.cards.contains(&receiver.id) && !planned_ids.contains(&receiver.id) {
                routes.refreshes.push(receiver.clone());
            }
        }
    }
    routes
}

/// The failed send of a Slack receiver sent nothing because the firing's row couldn't be read
/// (`why`): tried again, and logged as a plain send's failure is.
pub(super) fn refused(delivery: &Delivery, receiver: &Receiver, why: &str) -> Sent {
    let sent = Sent {
        receiver_id: receiver.id.clone(),
        kind: receiver.destination.kind(),
        outcome: Outcome::Retriable {
            kind: "slack_card_state".into(),
            error: why.to_string(),
            retry_after: None,
        },
        took: Duration::ZERO,
    };
    log(delivery, &sent, Operation::Send);
    sent
}

/// What the card shows of `blocks` (or of attachments, whose own blocks are looked into): the mute
/// menu's entries taken out unless the destination offers it (`mutes`), and Open in Struct without
/// a web address (`open` false). An actions block left with no element is left out.
pub fn shown(blocks: &[Json], open: bool, mutes: bool) -> Vec<Json> {
    blocks
        .iter()
        .filter_map(|block| {
            let Json::Object(fields) = block else {
                return Some(block.clone());
            };
            let actions = block.get("type").and_then(Json::as_str) == Some("actions");
            let mut kept = Vec::with_capacity(fields.len());
            for (key, value) in fields {
                let value = match (key.as_str(), value) {
                    ("blocks", Json::Array(inner)) => Json::Array(shown(inner, open, mutes)),
                    ("elements", Json::Array(elements)) if actions => {
                        let elements: Vec<Json> = elements
                            .iter()
                            .filter(|element| {
                                let id = element.get("action_id").and_then(Json::as_str);
                                !id.is_some_and(|id| {
                                    (!mutes && CARD_ACTIONS.contains(&id))
                                        || (!open && id == OPEN_ACTION_ID)
                                })
                            })
                            .cloned()
                            .collect();
                        if elements.is_empty() {
                            return None;
                        }
                        Json::Array(elements)
                    }
                    _ => value.clone(),
                };
                kept.push((key.clone(), value));
            }
            Some(Json::Object(kept))
        })
        .collect()
}

/// JSON as `struct-notify` sends it.
fn value(json: &Json) -> serde_json::Value {
    json.python_dumps(false, false, true)
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(serde_json::Value::Null)
}

fn values(items: &[Json]) -> Vec<serde_json::Value> {
    items.iter().map(value).collect()
}

/// What went wrong last in an operation: a Slack call (its own outcome, which says how a failed
/// delivery is retried) or the card's state (a statement that failed, in a sentence).
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Failure {
    Slack(Outcome),
    State(String),
}

impl Failure {
    /// The failure as a send's outcome: the Slack call's own, or a retriable one for the state.
    pub fn outcome(&self) -> Outcome {
        match self {
            Failure::Slack(outcome) => outcome.clone(),
            Failure::State(error) => Outcome::Retriable {
                kind: "slack_card_state".into(),
                error: error.clone(),
                retry_after: None,
            },
        }
    }
}

/// How an operation ended: the step's outcome (`None` where the hosted service raises), and the
/// last failure on the way.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Ended {
    pub outcome: Option<cards::Outcome>,
    pub failure: Option<Failure>,
}

impl Ended {
    /// The delivery's outcome for this receiver: delivered when the operation ended well; when
    /// someone else holds the card, retried (Python's `CardBusy`); when it failed, its failed Slack
    /// call's own outcome (a missing channel or a refused token is permanent, a rate limit waits
    /// for its `Retry-After`), else retried.
    pub fn outcome(&self) -> Outcome {
        match (&self.outcome, &self.failure) {
            (
                Some(cards::Outcome::Done | cards::Outcome::Changed(_) | cards::Outcome::Kept(_)),
                _,
            ) => Outcome::Delivered { thread: None },
            (Some(cards::Outcome::Busy), _) => Outcome::Retriable {
                kind: "slack_card_busy".into(),
                error: "another change to the alert card holds it".into(),
                retry_after: None,
            },
            (_, Some(failure)) => failure.outcome(),
            _ => Outcome::Retriable {
                kind: "slack_card_failed".into(),
                error: "the alert card couldn't be made".into(),
                retry_after: None,
            },
        }
    }
}

/// One card operation's host: the sender's store and Slack, statements ending by `until`.
pub(super) struct Host<'a> {
    pub sender: &'a NativeSender,
    pub until: DateTime<Utc>,
    pub token: Secret,
    /// Whether the destination offers the mute menu: it holds its Slack app's signing secret.
    pub mutes: bool,
}

impl Host<'_> {
    /// Run one operation, from `start` to its end: each step's actions done in order, and the last
    /// one's answer passed back.
    pub async fn operate(&self, start: CardEvent, facts: &Facts, setting: &Setting<'_>) -> Ended {
        let charted;
        let facts = if self.charts_ready().await {
            charted = Facts {
                series: true,
                ..facts.clone()
            };
            &charted
        } else {
            facts
        };
        let mut chart_until: Option<Instant> = None;
        let nouns = BTreeMap::new();
        let refresh = matches!(start, CardEvent::Refresh { .. });
        let mut claimed = None;
        let mut prior: Option<CardState> = None;
        let mut event = start;
        let mut ended = Ended::default();
        let open = !setting.site.trim().is_empty();
        let mut firing = facts.firing.clone();
        loop {
            let step = {
                let ctx = setting.context(&nouns);
                cards::step(prior.as_ref(), &event, facts, &ctx)
            };
            let Some(step) = step else {
                tracing::warn!(firing = %facts.firing.id, "the alert card couldn't be made");
                return ended;
            };
            let count = step.actions.len();
            let mut reply = None;
            for (index, action) in step.actions.iter().enumerate() {
                let asks = index + 1 == count && step.outcome == cards::Outcome::Waiting;
                let answer = self
                    .perform(
                        action,
                        open,
                        &mut ended,
                        facts,
                        &firing,
                        setting,
                        &mut chart_until,
                    )
                    .await;
                if let Some(CardEvent::Claimed(claimed)) = &answer {
                    firing = claimed.clone();
                }
                if refresh {
                    self.keep_slack_wait(action, answer.as_ref(), &ended, &mut claimed)
                        .await;
                }
                if asks {
                    reply = answer;
                }
            }
            if step.outcome != cards::Outcome::Waiting {
                ended.outcome = Some(step.outcome);
                return ended;
            }
            prior = step.state;
            match reply {
                Some(answer) => event = answer,
                None => return ended,
            }
        }
    }

    /// Do `action`, and give the answer the card reads, when it reads one.
    #[allow(clippy::too_many_arguments)]
    async fn perform(
        &self,
        action: &Action,
        open: bool,
        ended: &mut Ended,
        facts: &Facts,
        firing: &CardFiring,
        setting: &Setting<'_>,
        chart_until: &mut Option<Instant>,
    ) -> Option<CardEvent> {
        let slack = self.sender.notifier.slack();
        match action {
            Action::Claim {
                firing_id,
                key,
                wait_seconds,
            } => Some(self.claim(firing_id, key, *wait_seconds, ended).await),
            Action::Save {
                firing_id,
                key,
                patch,
                thread_ts,
                critical,
                attempt,
            } => {
                if *critical && *attempt > 1 {
                    let wait = 0.5 * f64::from(attempt - 1);
                    tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                }
                let saved = self.save(firing_id, key, patch, thread_ts.as_deref()).await;
                if let Err(error) = &saved {
                    let error = format!("the alert card's state wasn't stored: {error}");
                    tracing::warn!(firing = %firing_id, attempt, critical, "{error}");
                    ended.failure = Some(Failure::State(error));
                }
                critical.then_some(if saved.is_ok() {
                    CardEvent::Done
                } else {
                    CardEvent::Failed
                })
            }
            Action::Post {
                channel,
                text,
                blocks,
                attachments,
                metadata,
            } => {
                let post = Post {
                    channel: channel.clone(),
                    text: text.clone(),
                    blocks: values(&shown(blocks, open, self.mutes)),
                    attachments: values(&shown(attachments, open, self.mutes)),
                    thread_ts: None,
                    reply_broadcast: false,
                    metadata: Some(value(metadata)),
                };
                Some(match slack.post_message(&self.token, &post).await {
                    Outcome::Delivered { thread } => {
                        CardEvent::Posted(thread.map(|thread| thread.ts))
                    }
                    failed => {
                        ended.failure = Some(Failure::Slack(failed));
                        CardEvent::Failed
                    }
                })
            }
            Action::Edit {
                channel,
                ts,
                text,
                blocks,
                attachments,
                metadata,
            } => {
                let update = Update {
                    channel: channel.clone(),
                    ts: ts.clone(),
                    text: text.clone(),
                    blocks: values(&shown(blocks, open, self.mutes)),
                    attachments: values(&shown(attachments, open, self.mutes)),
                    metadata: Some(value(metadata)),
                };
                Some(self.done(slack.update_message(&self.token, &update).await, ended))
            }
            Action::Reply {
                channel,
                ts,
                text,
                blocks,
                broadcast,
                metadata,
            } => {
                let post = Post {
                    channel: channel.clone(),
                    text: text.clone(),
                    blocks: values(&shown(blocks, open, self.mutes)),
                    attachments: Vec::new(),
                    thread_ts: Some(ts.clone()),
                    reply_broadcast: *broadcast,
                    metadata: metadata.as_ref().map(value),
                };
                Some(self.done(slack.post_message(&self.token, &post).await, ended))
            }
            // An A card's chart; a family's own chart is answered "nothing drawn".
            Action::Read(EvidenceRead::Series {
                window_seconds,
                bucket_seconds,
            }) => Some(
                self.read_series(&facts.monitor.id, *window_seconds, *bucket_seconds, chart_until)
                    .await,
            ),
            // A family's evidence is read only for C, and only where the card may have a chart.
            Action::Read(EvidenceRead::Gather { family }) if family.letter == "C" && facts.series => {
                Some(self.read_band(&facts.monitor.id, firing, EVIDENCE_WAIT).await)
            }
            Action::Read(EvidenceRead::Redraw { family, .. })
                if family.letter == "C" && facts.series =>
            {
                let wait = Duration::from_secs_f64(cards::CHART_BUDGET_SECONDS);
                Some(self.read_band(&facts.monitor.id, firing, wait).await)
            }
            // E's words are read from its evidence too, so a card that can have no chart reads it as
            // it opens. The firing opening a card is the one dispatched: on a monitor whose cards
            // roll up, the lease claimed last may be another group's.
            Action::Read(read @ EvidenceRead::Gather { family }) if family.letter == "E" => {
                let opening = if firing.id == facts.firing.id {
                    firing
                } else {
                    &facts.firing
                };
                Some(self.read_documents(facts, opening, read, setting).await)
            }
            Action::Read(read @ EvidenceRead::Redraw { family, .. })
                if family.letter == "E" && facts.series =>
            {
                Some(self.read_documents(facts, firing, read, setting).await)
            }
            Action::Read(EvidenceRead::Gather { .. } | EvidenceRead::Redraw { .. }) => {
                Some(CardEvent::Evidence(None))
            }
            Action::Read(EvidenceRead::GroupSeries { end }) => {
                Some(self.read_groups(&facts.monitor.id, *end).await)
            }
            // A chart is drawn only where the card may have one: a roll-up card's asks either way.
            Action::Upload {
                filename, chart, ..
            } if facts.series => Some(self.upload(filename, chart.clone(), chart_until).await),
            Action::Upload { .. } => Some(CardEvent::Uploaded(None)),
            Action::WaitForImage {
                file,
                timeout_seconds,
                ..
            } => Some(self.wait_for_image(file, *timeout_seconds, *chart_until).await),
            Action::Delete { file, .. } => {
                let deleted = tokio::time::timeout(DELETE_WAIT, slack.delete_file(&self.token, file));
                match deleted.await {
                    Ok(Outcome::Delivered { .. }) => {}
                    Ok(outcome) => {
                        tracing::warn!(file = %file, ?outcome, "an alert card's chart upload wasn't deleted")
                    }
                    Err(_) => {
                        tracing::warn!(file = %file, "an alert card's chart upload wasn't deleted in time")
                    }
                }
                None
            }
            Action::OpenFirings => Some(
                self.firings(Firings::Open(&facts.monitor.id), ended)
                    .await
                    .map_or(CardEvent::Failed, |mut found| {
                        found.retain(|other| shares_card(&facts.firing, &other.firing));
                        CardEvent::Firings(found)
                    }),
            ),
            Action::Firing { firing_id } => Some(
                self.firings(Firings::Ids(std::slice::from_ref(firing_id)), ended)
                    .await
                    .map_or(CardEvent::Failed, |found| {
                        CardEvent::Firing(found.into_iter().next())
                    }),
            ),
            Action::Firings { ids } => Some(
                self.firings(Firings::Ids(ids), ended)
                    .await
                    .map_or(CardEvent::Failed, CardEvent::Firings),
            ),
            Action::AppEvent { name, fields } => {
                let failed = fields.get("stage").and_then(Json::as_str) == Some("failed");
                match ended.failure.as_ref().filter(|_| failed) {
                    Some(error) => {
                        tracing::info!(event = %name, fields = %value(fields), ?error, "alert card")
                    }
                    None => tracing::info!(event = %name, fields = %value(fields), "alert card"),
                }
                None
            }
        }
    }

    /// Whether this operation's card may have a chart: charts are set up and the receiver's token
    /// holds [`CHART_SCOPES`], as Slack last said within [`SCOPES_FOR`]. A token found without them
    /// is logged once, and again only after it has had them.
    async fn charts_ready(&self) -> bool {
        let Some(charts) = self.sender.charts.as_deref() else {
            return false;
        };
        let key = token_key(&self.token);
        let known = match charts.scopes.lock() {
            Ok(scopes) => scopes.get(&key).copied(),
            Err(poisoned) => poisoned.into_inner().get(&key).copied(),
        };
        if let Some((since, ready)) = known {
            if since.elapsed() < SCOPES_FOR {
                return ready;
            }
        }
        let slack = self.sender.notifier.slack();
        let ready = match tokio::time::timeout(SCOPES_WAIT, slack.token_scopes(&self.token)).await {
            Ok(Ok(scopes)) => {
                let ready = CHART_SCOPES
                    .iter()
                    .all(|wanted| scopes.iter().any(|scope| scope == wanted));
                if !ready && known.is_none_or(|(_, was)| was) {
                    tracing::warn!(
                        "alert cards in this Slack get no chart: the app's bot token lacks the {} scopes",
                        CHART_SCOPES.join(" and ")
                    );
                }
                ready
            }
            Ok(Err(outcome)) => {
                tracing::warn!(?outcome, "Slack didn't name the bot token's scopes; this card gets no chart");
                return false;
            }
            Err(_) => {
                tracing::warn!("Slack didn't name the bot token's scopes in time; this card gets no chart");
                return false;
            }
        };
        let mut scopes = match charts.scopes.lock() {
            Ok(scopes) => scopes,
            Err(poisoned) => poisoned.into_inner(),
        };
        scopes.insert(key, (Instant::now(), ready));
        ready
    }

    /// The chart's series ([`ChartSeries`]), read within the chart's time, which starts here.
    async fn read_series(
        &self,
        monitor_id: &str,
        window_seconds: i128,
        bucket_seconds: i128,
        chart_until: &mut Option<Instant>,
    ) -> CardEvent {
        let Some(charts) = self.sender.charts.as_deref() else {
            return CardEvent::Series(None);
        };
        let until = *chart_until.get_or_insert_with(chart_budget);
        let (Ok(window), Ok(bucket)) = (i64::try_from(window_seconds), i64::try_from(bucket_seconds))
        else {
            return CardEvent::Series(None);
        };
        match tokio::time::timeout_at(until, charts.series.read(monitor_id, window, bucket)).await {
            Ok(Ok(answer)) => CardEvent::Series(Some(series_read(&answer))),
            Ok(Err(error)) => {
                tracing::warn!(monitor = %monitor_id, "the alert card's chart series wasn't read: {error}");
                CardEvent::Series(None)
            }
            Err(_) => {
                tracing::warn!(monitor = %monitor_id, "the alert card's chart series wasn't read in time");
                CardEvent::TimedOut
            }
        }
    }

    /// A roll-up card's series per group (Python's `read_group_series`), ending at `end`, within
    /// [`GROUP_SERIES_WAIT`]: none without a series source, or when the read fails or runs out of
    /// time.
    async fn read_groups(&self, monitor_id: &str, end: Option<DateTime<Utc>>) -> CardEvent {
        let Some(series) = self.sender.series.as_deref() else {
            return CardEvent::GroupSeries(None);
        };
        match tokio::time::timeout(GROUP_SERIES_WAIT, series.read_groups(monitor_id, end)).await {
            Ok(Ok(answer)) => CardEvent::GroupSeries(Some(group_series_read(&answer))),
            Ok(Err(error)) => {
                tracing::warn!(monitor = %monitor_id, "the alert card's group series weren't read: {error}");
                CardEvent::GroupSeries(None)
            }
            Err(_) => {
                tracing::warn!(monitor = %monitor_id, "the alert card's group series weren't read in time");
                CardEvent::GroupSeries(None)
            }
        }
    }

    /// An anomaly card's evidence for `firing`, read up to its end or now, within `wait`: `None`
    /// without a reader, when it fails or runs out of time, or when it isn't JSON the card keeps.
    async fn read_band(&self, monitor_id: &str, firing: &CardFiring, wait: Duration) -> CardEvent {
        let Some(series) = self.sender.series.as_deref() else {
            return CardEvent::Evidence(None);
        };
        let end = firing.ended_at.unwrap_or_else(|| (self.sender.clock)());
        let group: Vec<(String, serde_json::Value)> = firing
            .group
            .iter()
            .map(|(key, item)| (key.clone(), value(item)))
            .collect();
        let read = series.read_band(
            monitor_id,
            &group,
            firing.started_at,
            end,
            wait.as_secs_f64(),
        );
        match tokio::time::timeout(wait, read).await {
            Ok(Ok(answer)) => match Json::parse(&answer.to_string()) {
                Ok(evidence) => CardEvent::Evidence(Some(evidence)),
                Err(error) => {
                    tracing::warn!(firing = %firing.id, "the alert card's evidence isn't JSON it keeps: {error}");
                    CardEvent::Evidence(None)
                }
            },
            Ok(Err(error)) => {
                tracing::warn!(firing = %firing.id, "the alert card's evidence wasn't read: {error}");
                CardEvent::Evidence(None)
            }
            Err(_) => {
                tracing::warn!(firing = %firing.id, "the alert card's evidence wasn't read in time");
                CardEvent::Evidence(None)
            }
        }
    }

    /// The evidence `read` of the card on `firing`, from its query documents, all run at once within
    /// [`EVIDENCE_WAIT`]. One that fails or runs out of time is left out, and the card is worded
    /// without it; so is every one without a reader.
    async fn read_documents(
        &self,
        facts: &Facts,
        firing: &CardFiring,
        read: &EvidenceRead,
        setting: &Setting<'_>,
    ) -> CardEvent {
        let nouns = BTreeMap::new();
        let documents =
            cards::evidence_documents(facts, firing, read, &setting.context(&nouns));
        let Some(documents) = documents else {
            tracing::warn!(firing = %firing.id, "the alert card's evidence queries couldn't be made");
            return CardEvent::Evidence(None);
        };
        let until = Instant::now() + EVIDENCE_WAIT;
        let series = self.sender.series.as_deref();
        let reads = documents.iter().filter_map(|(name, document)| {
            let read = series?.read_document(
                value(document),
                setting.now,
                EVIDENCE_WAIT.as_secs_f64(),
            );
            Some(async move {
                let error = match tokio::time::timeout_at(until, read).await {
                    Ok(Ok(answer)) => match Json::parse(&answer.to_string()) {
                        Ok(result) => return Some((*name, result)),
                        Err(error) => error.to_string(),
                    },
                    Ok(Err(error)) => error,
                    Err(_) => "it ran out of time".to_string(),
                };
                tracing::warn!(firing = %firing.id, read = *name, "the alert card's evidence wasn't read: {error}");
                None
            })
        });
        let results: Vec<(&'static str, Json)> =
            join_all(reads).await.into_iter().flatten().collect();
        let ctx = setting.context(&nouns);
        CardEvent::Evidence(cards::evidence_from(facts, firing, read, &results, &ctx))
    }

    /// The firings a roll-up card reads, as stored now; a failed read is the operation's last
    /// failure.
    async fn firings(&self, which: Firings<'_>, ended: &mut Ended) -> Option<Vec<StoredFiring>> {
        match self.sender.stored_firings(which, self.until).await {
            Ok(found) => Some(found),
            Err(error) => {
                let error = format!("the alert card's firings weren't read: {error}");
                tracing::warn!("{error}");
                ended.failure = Some(Failure::State(error));
                None
            }
        }
    }

    /// The chart drawn and uploaded as `filename`, shared nowhere, within the chart's time.
    async fn upload(
        &self,
        filename: &str,
        image: ChartImage,
        chart_until: &mut Option<Instant>,
    ) -> CardEvent {
        let Some(charts) = self.sender.charts.as_deref() else {
            return CardEvent::Uploaded(None);
        };
        let until = *chart_until.get_or_insert_with(chart_budget);
        let font = charts.font.clone();
        let drawing = tokio::task::spawn_blocking(move || struct_alerts_png::draw_image(&image, &font));
        let png = match tokio::time::timeout_at(until, drawing).await {
            Ok(Ok(Some(png))) => png,
            Ok(Ok(None)) => return CardEvent::Uploaded(None),
            Ok(Err(error)) => {
                tracing::warn!("the alert card's chart wasn't drawn: {error}");
                return CardEvent::Uploaded(None);
            }
            Err(_) => return CardEvent::TimedOut,
        };
        let slack = self.sender.notifier.slack();
        let upload = slack.upload_private_file(&self.token, filename, png);
        match tokio::time::timeout_at(until, upload).await {
            Ok(Ok(file)) => CardEvent::Uploaded(Some(file)),
            Ok(Err(outcome)) => {
                tracing::warn!(?outcome, "the alert card's chart wasn't uploaded");
                CardEvent::Failed
            }
            Err(_) => CardEvent::TimedOut,
        }
    }

    /// Asks Slack about `file` every [`IMAGE_POLL`] until it is an image (`Ready`), for
    /// `timeout_seconds` (or [`IMAGE_WAIT_SECONDS`]; then `NotReady`), and within the chart's time
    /// when one runs (then `TimedOut`). Slack's refusing to answer is `NotReady`, as Python's
    /// `wait_for_image_file` answers nothing then.
    async fn wait_for_image(
        &self,
        file: &str,
        timeout_seconds: Option<f64>,
        chart_until: Option<Instant>,
    ) -> CardEvent {
        let own = timeout_seconds.unwrap_or(IMAGE_WAIT_SECONDS).clamp(0.0, 60.0);
        let gives_up = Instant::now() + Duration::from_secs_f64(own);
        let slack = self.sender.notifier.slack();
        loop {
            let now = Instant::now();
            if chart_until.is_some_and(|until| now >= until) {
                return CardEvent::TimedOut;
            }
            if now >= gives_up {
                return CardEvent::NotReady;
            }
            let ends = chart_until.map_or(gives_up, |until| until.min(gives_up));
            match tokio::time::timeout_at(ends, slack.file_info(&self.token, file)).await {
                Ok(Ok(info)) => {
                    let mimetype = info.get("mimetype").and_then(serde_json::Value::as_str);
                    if mimetype.is_some_and(|m| m.starts_with("image/")) {
                        return CardEvent::Ready;
                    }
                }
                Ok(Err(outcome)) => {
                    tracing::warn!(file = %file, ?outcome, "Slack didn't say whether the alert card's chart is ready");
                    return CardEvent::NotReady;
                }
                Err(_) => continue,
            }
            let next = (Instant::now() + IMAGE_POLL).min(ends);
            tokio::time::sleep_until(next).await;
        }
    }

    async fn keep_slack_wait(
        &self,
        action: &Action,
        answer: Option<&CardEvent>,
        ended: &Ended,
        claimed: &mut Option<(String, String, Option<DateTime<Utc>>)>,
    ) {
        match (action, answer, &ended.failure) {
            (Action::Claim { firing_id, key, .. }, Some(CardEvent::Claimed(firing)), _) => {
                *claimed = Some((
                    firing_id.clone(),
                    key.clone(),
                    retry_after_until(firing, key),
                ));
            }
            (
                Action::Post { .. } | Action::Edit { .. } | Action::Reply { .. },
                Some(CardEvent::Failed),
                Some(Failure::Slack(Outcome::Retriable {
                    retry_after: Some(wait),
                    ..
                })),
            ) => {
                let Some((firing_id, key, before)) = claimed.as_ref() else {
                    return;
                };
                let Some(until) = waited_until((self.sender.clock)(), *wait, *before) else {
                    return;
                };
                let patch = Json::Object(vec![(
                    RETRY_AFTER_KEY.to_string(),
                    Json::Str(shared::iso(until)),
                )]);
                if let Err(error) = self.save(firing_id, key, &patch, None).await {
                    tracing::warn!(firing = %firing_id, "the alert card's wait for Slack wasn't stored: {error}");
                }
            }
            _ => {}
        }
    }

    /// `Done` for a Slack call that went through; else `Failed`, its outcome kept.
    fn done(&self, outcome: Outcome, ended: &mut Ended) -> CardEvent {
        match outcome {
            Outcome::Delivered { .. } => CardEvent::Done,
            failed => {
                ended.failure = Some(Failure::Slack(failed));
                CardEvent::Failed
            }
        }
    }

    /// Claim the card's lease, trying again every half second for `wait_seconds` while someone
    /// else holds it (Python's `_lease`).
    async fn claim(
        &self,
        firing_id: &str,
        key: &str,
        wait_seconds: f64,
        ended: &mut Ended,
    ) -> CardEvent {
        let owner = uuid::Uuid::new_v4().simple().to_string();
        let clock = &self.sender.clock;
        let wait = TimeDelta::milliseconds((wait_seconds.max(0.0) * 1000.0) as i64);
        let deadline = clock() + wait;
        loop {
            match self.claim_once(firing_id, key, &owner, clock()).await {
                Ok(Some(firing)) => return CardEvent::Claimed(firing),
                Ok(None) if wait_seconds <= 0.0 || clock() >= deadline => return CardEvent::Busy,
                Ok(None) => tokio::time::sleep(LEASE_POLL).await,
                Err(error) => {
                    let error = format!("the alert card's lease wasn't claimed: {error}");
                    tracing::warn!(firing = %firing_id, "{error}");
                    ended.failure = Some(Failure::State(error));
                    return CardEvent::Failed;
                }
            }
        }
    }

    /// `claim_slack_card`: the lease taken unless someone else's holds it, and the firing as stored
    /// now; `None` when it is held or the firing is gone.
    async fn claim_once(
        &self,
        firing_id: &str,
        key: &str,
        owner: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<CardFiring>, String> {
        let s = &self.sender.schema;
        let until = now + TimeDelta::milliseconds((cards::LEASE_SECONDS * 1000.0) as i64);
        let lease = Json::Object(vec![
            ("owner".into(), Json::Str(owner.to_string())),
            (
                "until".into(),
                Json::Str(py::isoformat(&py::PyDateTime::from_utc(until))),
            ),
        ]);
        let sql = format!(
            "UPDATE {s}.monitor_firings SET evaluation_details = coalesce(evaluation_details, '{{}}'::jsonb) || \
             jsonb_build_object('slack_cards', coalesce(evaluation_details -> 'slack_cards', '{{}}'::jsonb) || \
             jsonb_build_object($2::text, coalesce(evaluation_details -> 'slack_cards' -> $2::text, '{{}}'::jsonb) || \
             jsonb_build_object('lease', $3::jsonb))), updated_at = $4 \
             WHERE id = $1 AND (jsonb_typeof(evaluation_details -> 'slack_cards' -> $2::text -> 'lease') \
             IS DISTINCT FROM 'object' \
             OR (evaluation_details -> 'slack_cards' -> $2::text -> 'lease' ->> 'until')::timestamptz < $4) \
             RETURNING id AS firing_id, state, started_at, ended_at, query_value, \
             evaluation_details::text AS details, group_dimensions::text AS grouped"
        );
        let mut tx = self.sender.begin_until(self.until).await?;
        let claimed = q(&sql)
            .bind(firing_id)
            .bind(key)
            .bind(lease.to_text())
            .bind(now)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        let firing = match &claimed {
            Some(row) => match card_firing(row, "firing_id").map_err(|e| e.to_string())? {
                (firing, None) => Some(firing),
                // Nothing is done from a state that doesn't read; the lease runs out.
                (_, Some(why)) => return Err(why),
            },
            None => None,
        };
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(firing)
    }

    /// `merge_slack_card_state`: `patch` merged into the card's state, and `thread_ts` recorded as
    /// the receiver's thread when given, in one statement. A firing that is gone changes nothing,
    /// as for the hosted service.
    async fn save(
        &self,
        firing_id: &str,
        key: &str,
        patch: &Json,
        thread_ts: Option<&str>,
    ) -> Result<(), String> {
        let s = &self.sender.schema;
        let anchor = if thread_ts.is_some() {
            " || jsonb_build_object('dispatch_threads', coalesce(evaluation_details -> 'dispatch_threads', '{}'::jsonb) || \
             jsonb_build_object('slack', coalesce(evaluation_details -> 'dispatch_threads' -> 'slack', '{}'::jsonb) || \
             jsonb_build_object($2::text, $4::text)))"
        } else {
            ""
        };
        let sql = format!(
            "UPDATE {s}.monitor_firings SET evaluation_details = coalesce(evaluation_details, '{{}}'::jsonb) || \
             jsonb_build_object('slack_cards', coalesce(evaluation_details -> 'slack_cards', '{{}}'::jsonb) || \
             jsonb_build_object($2::text, coalesce(evaluation_details -> 'slack_cards' -> $2::text, '{{}}'::jsonb) || \
             $3::jsonb)){anchor}, updated_at = clock_timestamp() WHERE id = $1"
        );
        let patch = patch
            .python_dumps(false, false, false)
            .ok_or_else(|| "the patch holds a number JSON can't write".to_string())?;
        let mut tx = self.sender.begin_until(self.until).await?;
        let mut statement = q(&sql).bind(firing_id).bind(key).bind(patch);
        if let Some(thread_ts) = thread_ts {
            statement = statement.bind(thread_ts);
        }
        statement
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())
    }
}

/// A delivery's card operations: a send to each receiver that takes the card, and a refresh of
/// each card a held-back reminder leaves to edit.
pub(super) struct Jobs<'a> {
    pub facts: Option<&'a Facts>,
    pub sends: Vec<(Receiver, Option<i64>)>,
    pub refreshes: Vec<Receiver>,
    pub dispatch: Dispatch,
    pub setting: &'a Setting<'a>,
    /// No operation starts after this, less a send's time.
    pub deadline: Instant,
    /// The statements end by then.
    pub until: DateTime<Utc>,
    /// For the log lines.
    pub delivery: &'a Delivery,
    pub permits: &'a Semaphore,
}

impl NativeSender {
    /// The facts a delivery's card operations start from: the monitor's open firings are read for
    /// a monitor that groups, whose groups firing tell its family (two or more is B), and when that
    /// read fails the family can't be told, which keeps the plain message.
    pub(super) async fn card_facts(&self, read: &CardRead, until: DateTime<Utc>) -> Facts {
        let own = OpenFiring {
            id: read.firing.id.clone(),
            state: read.firing.state.clone(),
            evaluation_details: read.firing.evaluation_details.clone(),
        };
        let open = if read.monitor.group_by_keys.is_empty() {
            Some(vec![own])
        } else {
            match self.open_firings(&read.monitor.id, until).await {
                Ok(open) => Some(open),
                Err(error) => {
                    tracing::warn!(
                        monitor = %read.monitor.id,
                        "the monitor's open firings weren't read; its alert goes as the plain message: {error}"
                    );
                    None
                }
            }
        };
        let mut facts = facts(read, open);
        facts.monitor.template_name = template_name(&facts.monitor.source, &self.template_names);
        facts
    }

    /// Run a delivery's card operations, each bounded by a send's time and none started after the
    /// deadline less that time: one [`Sent`] for each send; refreshes answer nothing, since a
    /// check that edits a card is not a delivery and never fails one.
    pub(super) async fn card_sends(&self, jobs: Jobs<'_>) -> Vec<Sent> {
        let per_send = self.notifier.limits().per_send;
        let Some(facts) = jobs.facts else {
            return Vec::new();
        };
        let operate = |receiver: &Receiver, start: CardEvent| {
            let token = match &receiver.destination {
                Destination::Slack(slack) => slack.token.clone(),
                _ => Secret::new(""),
            };
            let mutes = offers_mutes(receiver);
            async move {
                if Instant::now() + per_send > jobs.deadline {
                    return Err("deferred: too little time was left to send before the deadline");
                }
                let host = Host {
                    sender: self,
                    until: jobs.until,
                    token,
                    mutes,
                };
                tokio::time::timeout(per_send, host.operate(start, facts, jobs.setting))
                    .await
                    .map_err(|_| "the alert card's operation ran out of time")
            }
        };
        let sends = jobs.sends.iter().map(|(receiver, interval)| {
            let channel = channel_of(receiver);
            let waits = slack_wait(&facts.firing, &channel, jobs.setting.now);
            let start = CardEvent::Send {
                channel: channel.clone(),
                destination: channel,
                action: jobs.dispatch,
                interval: *interval,
            };
            let run = operate(receiver, start);
            async move {
                if let Some(wait) = waits {
                    let sent = waiting_for_slack(receiver, wait);
                    log(jobs.delivery, &sent, Operation::Send);
                    return sent;
                }
                let _permit = jobs.permits.acquire().await;
                let started = std::time::Instant::now();
                let outcome = match run.await {
                    Ok(ended) => ended.outcome(),
                    Err(why) if why.starts_with("deferred") => Outcome::Retriable {
                        kind: "deferred".into(),
                        error: why.into(),
                        retry_after: None,
                    },
                    Err(why) => Outcome::Retriable {
                        kind: "send_timeout".into(),
                        error: format!("{why}: send timed out after {}s", per_send.as_secs_f64()),
                        retry_after: None,
                    },
                };
                let sent = Sent {
                    receiver_id: receiver.id.clone(),
                    kind: receiver.destination.kind(),
                    outcome,
                    took: started.elapsed(),
                };
                log(jobs.delivery, &sent, Operation::Send);
                sent
            }
        });
        let refreshes = jobs.refreshes.iter().map(|receiver| {
            let channel = channel_of(receiver);
            let waits = slack_wait(&facts.firing, &channel, jobs.setting.now);
            let start = CardEvent::Refresh { channel };
            let run = operate(receiver, start);
            async move {
                if let Some(wait) = waits {
                    log(
                        jobs.delivery,
                        &waiting_for_slack(receiver, wait),
                        Operation::Refresh,
                    );
                    return;
                }
                let _permit = jobs.permits.acquire().await;
                let started = std::time::Instant::now();
                let failed = match run.await {
                    Ok(ended) => match (&ended.outcome, &ended.failure) {
                        (_, Some(failure)) => Some(failure.outcome()),
                        (None, None) => Some(ended.outcome()),
                        _ => None,
                    },
                    Err(why) if why.starts_with("deferred") => Some(Outcome::Retriable {
                        kind: "deferred".into(),
                        error: why.into(),
                        retry_after: None,
                    }),
                    Err(why) => Some(Outcome::Retriable {
                        kind: "send_timeout".into(),
                        error: format!(
                            "{why}: refresh timed out after {}s",
                            per_send.as_secs_f64()
                        ),
                        retry_after: None,
                    }),
                };
                // A refresh never fails the delivery, but a failed one is logged as a send's is.
                if let Some(outcome) = failed {
                    let sent = Sent {
                        receiver_id: receiver.id.clone(),
                        kind: receiver.destination.kind(),
                        outcome,
                        took: started.elapsed(),
                    };
                    log(jobs.delivery, &sent, Operation::Refresh);
                }
            }
        });
        let (sent, _) = tokio::join!(join_all(sends), join_all(refreshes));
        sent
    }

    /// The firings `which` names as a roll-up card reads them, as stored now; a row whose JSON
    /// doesn't read fails the read, as nothing can be done from it.
    pub(super) async fn stored_firings(
        &self,
        which: Firings<'_>,
        until: DateTime<Utc>,
    ) -> Result<Vec<StoredFiring>, String> {
        let s = &self.schema;
        let columns = "id, state, started_at, ended_at, query_value, \
             evaluation_details::text AS details, group_dimensions::text AS grouped";
        let sql = match which {
            Firings::Open(_) => format!(
                "SELECT {columns} FROM {s}.monitor_firings WHERE monitor_id = $1 AND ended_at IS NULL \
                 AND state <> 'unhealthy' ORDER BY started_at, id"
            ),
            Firings::Ids(_) => {
                format!("SELECT {columns} FROM {s}.monitor_firings WHERE id = ANY($1) ORDER BY id")
            }
        };
        let statement = match which {
            Firings::Open(monitor_id) => q(&sql).bind(monitor_id.to_string()),
            Firings::Ids(ids) => q(&sql).bind(ids.to_vec()),
        };
        let mut tx = self.begin_until(until).await?;
        let rows = statement.fetch_all(&mut *tx).await;
        let _ = tx.rollback().await;
        rows.map_err(|e| e.to_string())?
            .iter()
            .map(|row| match card_firing(row, "id").map_err(|e| e.to_string())? {
                (firing, None) => Ok(StoredFiring {
                    firing,
                    deprecation: Vec::new(),
                }),
                (_, Some(why)) => Err(why),
            })
            .collect()
    }

    /// `get_active_firings`: the monitor's open firings that can still alert, oldest first.
    pub(super) async fn open_firings(
        &self,
        monitor_id: &str,
        until: DateTime<Utc>,
    ) -> Result<Vec<OpenFiring>, String> {
        let s = &self.schema;
        let sql = format!(
            "SELECT id, state, evaluation_details::text AS details FROM {s}.monitor_firings \
             WHERE monitor_id = $1 AND ended_at IS NULL AND state <> 'unhealthy' ORDER BY started_at"
        );
        let mut tx = self.begin_until(until).await?;
        let rows = q(&sql).bind(monitor_id).fetch_all(&mut *tx).await;
        let _ = tx.rollback().await;
        rows.map_err(|e| e.to_string())?
            .iter()
            .map(|row| {
                Ok(OpenFiring {
                    id: row.try_get("id").map_err(|e| e.to_string())?,
                    state: row.try_get("state").map_err(|e| e.to_string())?,
                    evaluation_details: json_at(row, "details").map_err(|e| e.to_string())?,
                })
            })
            .collect()
    }
}

/// The firings a roll-up card reads.
#[derive(Clone, Copy, Debug)]
pub(super) enum Firings<'a> {
    /// The monitor's open firings, the earliest first (`get_active_firings`).
    Open(&'a str),
    /// The firings of these ids that are stored (`get_by_id`, `get_many_by_ids`).
    Ids(&'a [String]),
}

/// Whether a Slack receiver's card offers the mute menu: its destination holds its Slack app's
/// signing secret, with which Struct takes the app's clicks ([`super::clicks`]).
pub(super) fn offers_mutes(receiver: &Receiver) -> bool {
    match &receiver.destination {
        Destination::Slack(slack) => slack.signing_secret.as_ref().is_some_and(|s| !s.is_empty()),
        _ => false,
    }
}

/// The channel a Slack receiver names, which keys its card's state and is where it posts.
fn channel_of(receiver: &Receiver) -> String {
    match &receiver.destination {
        Destination::Slack(slack) => slack.channel.trim().to_string(),
        _ => String::new(),
    }
}

/// Which card operation a log line is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Send,
    Refresh,
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Operation::Send => "send",
            Operation::Refresh => "refresh",
        }
    }
}

/// One line per card send and per failed refresh, as the notifier logs a plain send (`alert
/// delivered`, `alert not delivered: <outcome>`, with its fields), and which card operation it was
/// (`card`): never a token, and never the message's text.
fn log(delivery: &Delivery, sent: &Sent, operation: Operation) {
    let took_ms = sent.took.as_millis() as u64;
    match &sent.outcome {
        Outcome::Delivered { .. } => tracing::info!(
            monitor = %delivery.monitor.id,
            firing = %delivery.firing.id,
            receiver = %sent.receiver_id,
            kind = sent.kind,
            card = operation.name(),
            took_ms,
            "alert delivered"
        ),
        outcome => tracing::warn!(
            monitor = %delivery.monitor.id,
            firing = %delivery.firing.id,
            receiver = %sent.receiver_id,
            kind = sent.kind,
            class = %outcome.class(),
            reason = outcome.kind(),
            card = operation.name(),
            took_ms,
            "alert not delivered: {outcome}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use struct_ql::json::object;

    #[test]
    fn the_api_s_chart_reads_as_the_card_s_series() {
        let answer = serde_json::json!({
            "buckets": [
                {"at": "2026-03-09T15:00:00+00:00", "value": 1.5},
                {"at": "2026-03-09T15:05:00Z", "value": null},
                {"at": "not a time", "value": 3.0},
            ],
            "groups": [{"groupDimensions": {"service": "checkout"}, "buckets": [
                {"at": "2026-03-09T15:00:00Z", "value": 2.0},
            ]}],
            "queryError": null,
        });
        let read = series_read(&answer);
        let at = |minute: u32| chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 3, 9, 15, minute, 0).unwrap();
        assert_eq!(read.buckets, vec![(at(0), Some(1.5)), (at(5), None)]);
        assert_eq!(read.groups.len(), 1);
        assert_eq!(
            read.groups[0].0,
            vec![("service".to_string(), struct_ql::json::Json::Str("checkout".into()))]
        );
        assert_eq!(read.groups[0].1, vec![(at(0), Some(2.0))]);
        let failed = series_read(&serde_json::json!({"buckets": [], "queryError": "boom"}));
        assert!(failed.buckets.is_empty() && failed.groups.is_empty());
    }

    fn button(id: &str) -> Json {
        object(vec![
            ("type", Json::Str("button".into())),
            ("action_id", Json::Str(id.into())),
        ])
    }

    fn actions(elements: Vec<Json>) -> Json {
        object(vec![
            ("type", Json::Str("actions".into())),
            ("elements", Json::Array(elements)),
        ])
    }

    #[test]
    fn the_mute_menu_is_taken_out_and_open_in_struct_only_without_a_web_address() {
        let overflow = object(vec![
            ("type", Json::Str("overflow".into())),
            ("action_id", Json::Str("struct_alert_mute".into())),
        ]);
        let section = object(vec![("type", Json::Str("section".into()))]);
        let attachment = object(vec![
            ("color", Json::Str("#E01E5A".into())),
            (
                "blocks",
                Json::Array(vec![
                    section.clone(),
                    actions(vec![
                        button("view_in_struct"),
                        button("struct_alert_link_0"),
                        button("struct_alert_unmute"),
                        overflow,
                    ]),
                ]),
            ),
        ]);
        let with_site = shown(std::slice::from_ref(&attachment), true, false);
        assert_eq!(
            with_site,
            vec![object(vec![
                ("color", Json::Str("#E01E5A".into())),
                (
                    "blocks",
                    Json::Array(vec![
                        section.clone(),
                        actions(vec![
                            button("view_in_struct"),
                            button("struct_alert_link_0")
                        ]),
                    ]),
                ),
            ])]
        );
        let without_site = shown(std::slice::from_ref(&attachment), false, false);
        assert_eq!(
            without_site[0].get("blocks"),
            Some(&Json::Array(vec![
                section.clone(),
                actions(vec![button("struct_alert_link_0")])
            ]))
        );
        // Nothing left to click: the actions block goes.
        let bare = actions(vec![button("view_in_struct")]);
        assert_eq!(shown(&[section.clone(), bare], false, false), vec![section]);
    }

    #[test]
    fn a_destination_with_its_signing_secret_keeps_the_mute_menu() {
        let overflow = object(vec![
            ("type", Json::Str("overflow".into())),
            ("action_id", Json::Str("struct_alert_mute".into())),
        ]);
        let card = actions(vec![
            button("view_in_struct"),
            button("struct_alert_unmute"),
            overflow.clone(),
        ]);
        assert_eq!(shown(std::slice::from_ref(&card), true, true), vec![card.clone()]);
        assert_eq!(
            shown(std::slice::from_ref(&card), false, true),
            vec![actions(vec![button("struct_alert_unmute"), overflow])]
        );
        let mut slack = receiver("slack:C1");
        assert!(!offers_mutes(&slack));
        if let Destination::Slack(destination) = &mut slack.destination {
            destination.signing_secret = Some(Secret::new(""));
        }
        assert!(!offers_mutes(&slack));
        if let Destination::Slack(destination) = &mut slack.destination {
            destination.signing_secret = Some(Secret::new("example-signing-secret"));
        }
        assert!(offers_mutes(&slack));
    }

    #[test]
    fn a_large_number_jsonb_prints_by_its_digits_reads_as_a_float_and_keeps_the_rest() {
        // What PostgreSQL prints for {"tries": 1e100, "low": -1e40, "ok": 2, "ts": "900.0001",
        // "note": "12345678901234567890123456789012345678901"}: the numbers past 128 bits become
        // floats, the one that fits and the digits inside a string stay as they are.
        let hundred = format!("1{}", "0".repeat(100));
        let forty = format!("-1{}", "0".repeat(40));
        let text = format!(
            r#"{{"tries": {hundred}, "low": {forty}, "ok": 2, "ts": "900.0001", "note": "12345678901234567890123456789012345678901 \"x\" 7"}}"#
        );
        assert!(Json::parse(&text).is_err());
        let read = json(&text);
        assert_eq!(read.get("tries"), Some(&Json::Float(1e100)));
        assert_eq!(read.get("low"), Some(&Json::Float(-1e40)));
        assert_eq!(read.get("ok"), Some(&Json::Int(2)));
        assert_eq!(read.get("ts"), Some(&Json::Str("900.0001".into())));
        assert_eq!(
            read.get("note"),
            Some(&Json::Str(
                "12345678901234567890123456789012345678901 \"x\" 7".into()
            ))
        );
        // The largest integer that fits stays one; text that isn't JSON still reads as null.
        let edge = format!(r#"{{"n": {}}}"#, i128::MAX);
        assert_eq!(json(&edge).get("n"), Some(&Json::Int(i128::MAX)));
        assert_eq!(json("{\"n\": 1"), Json::Null);
    }

    #[test]
    fn details_nested_past_what_the_reader_reads_are_refused_not_read_as_null() {
        let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
        let text = format!(r#"{{"facts": {{"current": 5.8}}, "deep": {deep}}}"#);
        assert!(read_json(&text).is_err(), "{text}");
        assert_eq!(
            json(&text),
            Json::Null,
            "the monitor's columns still read as null"
        );
        assert!(read_json(r#"{"facts": {"current": 5.8}}"#).is_ok());
    }

    fn receiver(id: &str) -> Receiver {
        let channel = id.strip_prefix("slack:").unwrap_or(id);
        Receiver {
            id: id.into(),
            destination: Destination::Slack(struct_notify::Slack {
                channel: channel.into(),
                token: Secret::new("xoxb-not-a-real-token"),
                signing_secret: None,
            }),
        }
    }

    fn planned(ids: &[&str]) -> Vec<Planned> {
        ids.iter()
            .map(|id| Planned {
                receiver: receiver(id),
                reminder: false,
            })
            .collect()
    }

    fn ids(receivers: &[Receiver]) -> Vec<String> {
        receivers
            .iter()
            .map(|receiver| receiver.id.clone())
            .collect()
    }

    #[test]
    fn a_reminder_the_card_replied_with_already_only_refreshes_it() {
        let slack = vec![receiver("slack:C0A"), receiver("slack:C0B")];
        let set =
            |ids: &[&str]| -> BTreeSet<String> { ids.iter().map(|id| id.to_string()).collect() };
        let takes = set(&["slack:C0A", "slack:C0B"]);
        let reminded = set(&["slack:C0A"]);
        let intervals: BTreeMap<String, Option<i64>> = [
            ("slack:C0A".to_string(), Some(600)),
            ("slack:C0B".to_string(), Some(600)),
        ]
        .into();
        let how = Routing {
            repeat: true,
            hold: false,
            takes: &takes,
            cards: &takes,
            reminded: &reminded,
            slack: &slack,
            intervals: &intervals,
            unreadable: false,
        };
        let routes = route(planned(&["slack:C0A", "slack:C0B"]), &how);
        assert_eq!(ids(&routes.refreshes), ["slack:C0A"]);
        assert_eq!(
            routes.sends,
            vec![(receiver("slack:C0B"), Some(600))],
            "{routes:?}"
        );
        assert!(routes.plain.is_empty() && routes.refused.is_empty());
        // A page or an all-clear is the card's send whatever the card replied before.
        let page = route(
            planned(&["slack:C0A"]),
            &Routing {
                repeat: false,
                ..how
            },
        );
        assert_eq!(page.sends, vec![(receiver("slack:C0A"), Some(600))]);
    }

    #[test]
    fn a_firing_whose_row_doesnt_read_sends_its_slack_receivers_nothing() {
        let slack = vec![receiver("slack:C0A"), receiver("slack:C0B")];
        let none = BTreeSet::new();
        let cards: BTreeSet<String> = ["slack:C0A".to_string()].into();
        let intervals = BTreeMap::new();
        let mut webhook = receiver("webhook:abc");
        webhook.destination = Destination::Webhook(struct_notify::Webhook {
            url: "https://hooks.example.com/struct".into(),
            secret: None,
            headers: BTreeMap::new(),
        });
        let mut both = planned(&["slack:C0A", "slack:C0B"]);
        both.push(Planned {
            receiver: webhook,
            reminder: false,
        });
        for repeat in [false, true] {
            let routes = route(
                both.clone(),
                &Routing {
                    repeat,
                    hold: false,
                    takes: &none,
                    cards: &cards,
                    reminded: &none,
                    slack: &slack,
                    intervals: &intervals,
                    unreadable: true,
                },
            );
            assert_eq!(ids(&routes.refused), ["slack:C0A", "slack:C0B"]);
            assert_eq!(ids(&routes.plain), ["webhook:abc"]);
            assert!(
                routes.sends.is_empty() && routes.refreshes.is_empty(),
                "{routes:?}"
            );
        }
    }

    fn monitor(condition: serde_json::Value) -> CardMonitor {
        CardMonitor {
            id: "m_1".into(),
            name: "checkout-api".into(),
            severity: "critical".into(),
            source: MonitorSource {
                source_type: "condition".into(),
                source_config: json(&serde_json::json!({"condition": condition}).to_string()),
            },
            evaluation_window_seconds: 900,
            cadence_seconds: 60,
            for_seconds: 0,
            no_data_threshold_seconds: 0,
            threshold: Json::Object(Vec::new()),
            group_by_keys: Vec::new(),
            last_evaluated_at: None,
            template_name: None,
        }
    }

    #[test]
    fn a_cards_slack_wait_is_kept_whole_and_a_malformed_one_is_ignored() {
        let at = |text: &str| {
            chrono::DateTime::parse_from_rfc3339(text)
                .unwrap()
                .with_timezone(&Utc)
        };
        let now = at("2026-12-13T08:00:00Z");
        let card = |until: Json| CardFiring {
            id: "f_1".into(),
            state: "firing".into(),
            started_at: now,
            ended_at: None,
            query_value: Some(5.8),
            evaluation_details: object(vec![(
                "slack_cards",
                object(vec![(
                    "C0A",
                    object(vec![
                        ("ts", Json::Str("1.2".into())),
                        (RETRY_AFTER_KEY, until),
                    ]),
                )]),
            )]),
            group: Vec::new(),
        };
        let stored = |until: &str| card(Json::Str(until.into()));
        let wait = |firing: &CardFiring| slack_wait(firing, "C0A", now);
        assert_eq!(
            wait(&stored("2026-12-13T08:03:00Z")),
            Some(Duration::from_secs(180))
        );
        assert_eq!(
            wait(&stored("2026-12-14T09:00:00Z")),
            Some(Duration::from_secs(90_000))
        );
        assert_eq!(
            wait(&stored(&shared::iso(latest_wait_end()))),
            (latest_wait_end() - now).to_std().ok()
        );
        assert_eq!(
            slack_wait(&stored("2026-12-13T08:03:00Z"), "C0B", now),
            None
        );
        for ignored in [
            stored("2026-12-13T08:00:00Z"),
            stored("2026-12-13T07:59:59Z"),
            stored("+262143-12-31T23:59:59Z"),
            stored("soon"),
            stored(""),
            card(Json::Int(180)),
            card(Json::Float(f64::MAX)),
            card(object(vec![(
                "until",
                Json::Str("2026-12-13T08:03:00Z".into()),
            )])),
            card(Json::Null),
        ] {
            assert_eq!(wait(&ignored), None, "{:?}", ignored.evaluation_details);
        }

        let latest = Some(latest_wait_end());
        assert_eq!(
            waited_until(now, Duration::from_secs(180), None),
            Some(at("2026-12-13T08:03:00Z"))
        );
        assert_eq!(
            waited_until(now, Duration::from_secs(90_000), None),
            Some(at("2026-12-14T09:00:00Z"))
        );
        assert_eq!(waited_until(now, Duration::ZERO, None), None);
        assert_eq!(
            waited_until(now, Duration::from_secs(u64::MAX), None),
            latest
        );
        assert_eq!(waited_until(now, Duration::MAX, None), latest);
        assert_eq!(
            waited_until(DateTime::<Utc>::MAX_UTC, Duration::from_secs(1), None),
            latest
        );
        assert_eq!(
            waited_until(
                now,
                Duration::from_secs(60),
                Some(at("2026-12-20T08:00:00Z"))
            ),
            Some(at("2026-12-20T08:00:00Z"))
        );
        assert_eq!(
            waited_until(
                now,
                Duration::from_secs(600),
                Some(at("2026-12-13T08:03:00Z"))
            ),
            Some(at("2026-12-13T08:10:00Z"))
        );
        let written = shared::iso(latest_wait_end());
        assert_eq!(
            chrono::DateTime::parse_from_rfc3339(&written).map(|at| at.with_timezone(&Utc)),
            Ok(latest_wait_end()),
            "{written}"
        );
    }

    #[test]
    fn an_anomaly_takes_the_card_and_a_forecast_the_hosted_rule_would_card_keeps_the_plain_message() {
        let anomaly = serde_json::json!({
            "version": "struct-condition/1", "kind": "monitor", "window": "15m", "cadence": "1m",
            "queries": [{"name": "A", "signal": "traces", "aggregation": "count()",
                         "filter": "service.name = 'checkout-api' AND kind = 'server'"}],
            "detect": {"kind": "anomaly", "on": "A", "direction": "both"}
        });
        let forecast = serde_json::json!({
            "version": "struct-condition/1", "kind": "monitor", "window": "15m", "cadence": "1m",
            "queries": [{"name": "A", "signal": "metrics",
                         "metric": {"metric": "disk.used", "space": "max", "time": "latest"}}],
            "formulas": [{"name": "used", "expression": "A", "unit": "%"}],
            "detect": {"kind": "forecast", "on": "used", "op": ">=", "value": 90.0,
                       "horizon": "4h", "method": "linear"}
        });
        let parser = TextParser::new();
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-13T04:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let setting = Setting {
            now,
            site: "",
            parser: &parser,
        };
        for (letter, condition, carded) in [("C", anomaly, true), ("D", forecast, false)] {
            let read = CardRead {
                monitor: monitor(condition),
                firing: CardFiring {
                    id: "f_1".into(),
                    state: "firing".into(),
                    started_at: now - TimeDelta::minutes(3),
                    ended_at: None,
                    query_value: Some(42.0),
                    evaluation_details: json(r#"{"facts": {"current": 42.0, "version": 1}}"#),
                    group: Vec::new(),
                },
                unreadable: None,
            };
            let facts = facts(&read, None);
            let nouns = BTreeMap::new();
            let family = cards::family(&facts, &parser).expect("a family");
            assert_eq!(family.letter, letter);
            assert_eq!(
                cards::handles(&facts, "C0A", Dispatch::Firing, &setting.context(&nouns)),
                Some(true),
                "the hosted rule cards family {letter}"
            );
            assert_eq!(
                takes_card(&facts, "C0A", Dispatch::Firing, false, &setting),
                carded,
                "family {letter} takes the card here: {carded}"
            );
        }
    }

    #[test]
    fn the_api_s_chart_per_group_reads_as_a_roll_up_card_s_groups() {
        let answer = serde_json::json!({
            "buckets": [],
            "groups": [
                {"groupDimensions": {"http.route": "/cart"}, "buckets": [
                    {"at": "2026-03-09T15:00:00Z", "value": 18.2},
                    {"at": "2026-03-09T15:05:00Z", "value": null},
                ]},
                {"groupDimensions": {"http.route": 404}, "buckets": []},
            ],
            "groupsTruncated": 7,
            "unitLabel": "%",
        });
        let at = |text: &str| DateTime::parse_from_rfc3339(text).unwrap().with_timezone(&Utc);
        let read = group_series_read(&answer);
        assert_eq!(read.groups_truncated, 7);
        assert_eq!(read.unit_label.as_deref(), Some("%"));
        assert_eq!(read.groups.len(), 2);
        assert_eq!(
            read.groups[0].group_dimensions,
            vec![("http.route".to_string(), Json::Str("/cart".into()))]
        );
        assert_eq!(
            read.groups[0].buckets,
            vec![
                (at("2026-03-09T15:00:00Z"), Some(18.2)),
                (at("2026-03-09T15:05:00Z"), None)
            ]
        );
        assert_eq!(
            read.groups[1].group_dimensions,
            vec![("http.route".to_string(), Json::Int(404))]
        );
        let empty = group_series_read(&serde_json::json!({
            "queryError": "no", "unitLabel": null, "groups": [], "groupsTruncated": 0
        }));
        assert!(empty.groups.is_empty() && empty.unit_label.is_none(), "{empty:?}");
    }

    #[test]
    fn a_monitor_whose_cards_roll_up_gets_one_card_a_then_b() {
        let parser = TextParser::new();
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-13T04:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let setting = Setting {
            now,
            site: "",
            parser: &parser,
        };
        let condition = serde_json::json!({
            "cadence": "1m", "kind": "monitor", "window": "15m",
            "detect": {"kind": "threshold", "on": "F", "op": ">", "value": 5},
            "formulas": [{"expression": "A / B * 100", "name": "F", "unit": "%"}],
            "queries": [
                {"aggregation": "count()", "name": "A", "signal": "traces", "groupBy": ["http.route"],
                 "filter": "service.name = 'checkout-api' AND http.status_code >= 500"},
                {"aggregation": "count()", "name": "B", "signal": "traces", "groupBy": ["http.route"],
                 "filter": "service.name = 'checkout-api'"}
            ]
        });
        let grouped = CardMonitor {
            group_by_keys: vec!["http.route".into()],
            threshold: json(r#"{"value": 5, "comparator": "gt"}"#),
            ..monitor(condition.clone())
        };
        assert_eq!(rolls_up(&grouped, &parser), Some(true));
        let firing = |id: &str, route: &str| CardFiring {
            id: id.into(),
            state: "firing".into(),
            started_at: now - TimeDelta::minutes(3),
            ended_at: None,
            query_value: Some(5.8),
            evaluation_details: json(r#"{"facts": {"current": 5.8, "version": 1}}"#),
            group: vec![("http.route".into(), Json::Str(route.into()))],
        };
        let open = |firing: &CardFiring| OpenFiring {
            id: firing.id.clone(),
            state: firing.state.clone(),
            evaluation_details: firing.evaluation_details.clone(),
        };
        let first = firing("f_1", "/cart");
        let second = firing("f_2", "/pay");
        let card = |own: &CardFiring, open_firings: Option<Vec<OpenFiring>>| {
            let read = CardRead {
                monitor: grouped.clone(),
                firing: own.clone(),
                unreadable: None,
            };
            let facts = facts(&read, open_firings);
            let letter = cards::family(&facts, &parser).map(|family| family.letter);
            let takes = takes_card(&facts, "C0A", Dispatch::Firing, false, &setting);
            (letter, takes)
        };
        // One group firing: the threshold family's card, which opens the episode.
        assert_eq!(
            card(&first, Some(vec![open(&first)])),
            (Some("A".to_string()), true)
        );
        // A second group firing: B's several-groups card, which joins it.
        assert_eq!(
            card(&second, Some(vec![open(&first), open(&second)])),
            (Some("B".to_string()), true)
        );
        // The monitor's no-data alert is on no groups' card: the plain message while that is open in
        // the channel, and a card of its own otherwise.
        let no_data = CardFiring {
            evaluation_details: json(r#"{"no_data_alert": true}"#),
            group: Vec::new(),
            ..firing("f_3", "")
        };
        let carded = CardFiring {
            evaluation_details: json(r#"{"slack_cards": {"C0A": {"ts": "1.2", "anchor": "f_1"}}}"#),
            ..first.clone()
        };
        let elsewhere = CardFiring {
            evaluation_details: json(r#"{"slack_cards": {"C0B": {"ts": "1.2", "anchor": "f_1"}}}"#),
            ..first.clone()
        };
        for (group, takes) in [(&carded, false), (&elsewhere, true), (&first, true)] {
            let open_now = vec![open(group), open(&no_data)];
            assert_eq!(card(&no_data, Some(open_now)), (Some("E".to_string()), takes));
        }
        // Open firings that couldn't be read: the family can't be told, the plain message.
        assert_eq!(card(&second, None), (Some("?".to_string()), false));
        // A page that went out as the plain message keeps it.
        let read = CardRead {
            monitor: grouped.clone(),
            firing: first.clone(),
            unreadable: None,
        };
        let facts = facts(&read, Some(vec![open(&first)]));
        assert!(!takes_card(&facts, "C0A", Dispatch::Firing, true, &setting));
        // A firing that joined an episode's card points at it, and keeps it.
        let joined = CardFiring {
            evaluation_details: json(
                r#"{"slack_cards": {"C0A": {"ts": "1.2", "anchor": "f_1", "channel_id": "C0A"}}}"#,
            ),
            ..second.clone()
        };
        assert!(card(&joined, None).1);
    }

    #[test]
    fn a_template_monitor_gets_the_card_only_when_its_template_is_named() {
        let names = BTreeMap::from([
            ("llm_latency".to_string(), "LLM latency".to_string()),
            (
                "deprecated_model_usage".to_string(),
                "Deprecated model usage".to_string(),
            ),
        ]);
        let parser = TextParser::new();
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-13T04:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let setting = Setting {
            now,
            site: "",
            parser: &parser,
        };
        let firing = CardFiring {
            id: "f_1".into(),
            state: "firing".into(),
            started_at: now - TimeDelta::minutes(3),
            ended_at: None,
            query_value: Some(5.8),
            evaluation_details: json(r#"{"facts": {"current": 5.8, "version": 1}}"#),
            group: Vec::new(),
        };
        let template = |config: serde_json::Value| CardMonitor {
            source: MonitorSource {
                source_type: "template".into(),
                source_config: json(&config.to_string()),
            },
            threshold: json(r#"{"value": 5, "comparator": "gt"}"#),
            ..monitor(serde_json::json!({}))
        };
        let card = |monitor: CardMonitor, names: &BTreeMap<String, String>| {
            let mut facts = facts(
                &CardRead {
                    monitor,
                    firing: firing.clone(),
                    unreadable: None,
                },
                None,
            );
            facts.monitor.template_name = template_name(&facts.monitor.source, names);
            (
                facts.monitor.template_name.clone(),
                takes_card(&facts, "C0A", Dispatch::Firing, false, &setting),
            )
        };
        let latency = template(serde_json::json!({"template_id": "llm_latency", "params": {}}));
        assert_eq!(
            card(latency.clone(), &names),
            (Some("LLM latency".to_string()), true)
        );
        assert_eq!(card(latency, &BTreeMap::new()), (None, false));
        let unknown = template(serde_json::json!({"template_id": "not_offered"}));
        assert_eq!(card(unknown, &names), (None, false));
        let numbered = template(serde_json::json!({"template_id": 5}));
        assert_eq!(card(numbered, &names), (None, false));
        // The deprecated-model template is its own family (H), which keeps the plain message.
        let deprecated = template(serde_json::json!({"template_id": "deprecated_model_usage"}));
        assert_eq!(
            card(deprecated, &names),
            (Some("Deprecated model usage".to_string()), false)
        );
        // A condition monitor names no template, whatever the catalog holds.
        let condition = monitor(serde_json::json!({"template_id": "llm_latency"}));
        assert_eq!(template_name(&condition.source, &names), None);
    }
}
