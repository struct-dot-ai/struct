//! Post a Slack card once, edit it in place and reply in its thread only to notify.
//! A roll-up groups a monitor's firings in one channel. It uses the same [`step`] and
//! reads firings ([`Action::OpenFirings`], [`Action::Firing`], [`Action::Firings`]) and
//! per-group series ([`EvidenceRead::GroupSeries`]). A click uses the anchor firing's
//! stored family (B or H) and the members from the last evidence read.
//!
//! A card's life is a sequence of operations, each started by the host: a delivery
//! ([`CardEvent::Send`]: a new firing, a repeat or a recovery), a check whose repeat interval held
//! the reminder back ([`CardEvent::Refresh`]) and a click on the card's mute menu
//! ([`CardEvent::Change`]). [`step`] runs an operation one answer at a time. It reads no clock,
//! holds no lease and calls neither Slack nor a database: it says what to do ([`Action`]), and
//! where Python decides on what a call answered (a posted message's `ts`, an upload's file id, a
//! failed call, a lease someone else holds), the host performs the call and passes the answer back
//! as the next [`CardEvent`], with the [`CardState`] the last step returned. A host that does every
//! action in order and feeds each answer back makes Python's calls, call for call.
//!
//! # The state machine
//!
//! An operation waits in one state at a time; each answer leads to the next state, or ends it.
//! Every action before the last of a step needs no answer (a best-effort save, a deletion); the
//! last one does, unless the operation ended ([`Outcome`]).
//!
//! | State | Action asked | Answers and what follows |
//! |---|---|---|
//! | Leasing | [`Action::Claim`] | `Claimed(firing)`: the firing as stored now; a card in the channel with no state opens, a delivery to an open card refreshes it, a recovery closes it, a click changes it. `Busy`: a delivery ends [`Outcome::Busy`] (Python's `CardBusy`, retried), a check ends quietly, a click ends `Kept("busy")`. |
//! | Gathering | [`Action::Read`] (`Gather`) | `Evidence`: a family's evidence, read once when its card opens (none reads as `{}`); then Posting. |
//! | Posting | [`Action::Post`] | `Posted(ts)`: the card's state is saved with its `ts` (Saving), then Charting. `Posted(None)` ends it; `Failed` ends it [`Outcome::Failed`]. |
//! | Saving | [`Action::Save`], `critical` | `Done` goes on; `Failed` asks again, [`SAVE_ATTEMPTS`] times in all, then the operation fails. A save that isn't critical asks nothing. |
//! | Replying | [`Action::Reply`] | `Done`: "mute ended" and "worse" are marked, a reminder is counted (a critical save). `Failed` fails the operation. |
//! | Redrawing | [`Action::Read`] (`Redraw`) | `Evidence(Some)`: a family's chart is drawn from it; `None` keeps the old chart for 30 minutes. |
//! | Editing | [`Action::Edit`] | `Done` goes on, `Failed` fails the operation; editing a chart in, a failed edit leaves the chart owed instead. |
//! | Charting | [`Action::Read`] (`Series`), [`Action::Upload`], [`Action::WaitForImage`] | An upload that shows (`Ready`) is edited in, first shared as a top-level image; one Slack still processes (`NotReady`, `TimedOut`) is kept for the next check; anything else leaves the chart owed, [`CHART_TRIES`] tries in all. |
//!
//! Every operation that claimed the lease ends by releasing it, `{"lease": null}` saved, also when
//! it fails. A check ([`CardEvent::Refresh`]) never fails: what fails after its lease is claimed
//! ends it [`Outcome::Done`], as Python logs it.
//!
//! # What the host gives
//!
//! [`Facts`] are what the host read for the firing when the operation started: the monitor, the
//! firing as dispatched, its open firings, the reader's time zone, the metric catalog's words
//! and the model catalog's deprecation. [`Context`] is the host's: the time, its web address, its
//! group nouns, its button values and the measure of chart text. The time and the facts of an
//! operation are those of its first step; Python reads its clock at several points of one send, a
//! few milliseconds apart.
//!
//! The card's state is Python's own JSON (`evaluation_details.slack_cards.<channel>` on the
//! firing), key for key, so a card opened by Python can be continued here and the other way round:
//! [`card_state`] reads it, and every change is a [`Action::Save`] of a patch merged into it.

use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, NaiveTime, TimeDelta, Utc};
use struct_ql::contract::{Detect, Monitor};
use struct_ql::json::{object, Json};
use struct_ql::parser::Parser;

use crate::breadth::BreadthTrend;
use crate::chart_layout::{self, ChartSpec, Measure};
use crate::families::{self, FamilyCard};
use crate::family::{self, Family, FiringState};
use crate::render::{self, ButtonValues, CardView, RenderedCard};
use crate::rollup::{self, GroupSeriesRead, RollupMonitor};
use crate::seams::MetricDisplay;
use crate::shared::{self, MonitorSource};
use crate::zone::Zone;
use crate::{format, py, quiet, units, wording};

mod episode;
mod view;

pub use episode::{StoredFiring, ELECTION_WAIT_SECONDS, JOIN_EVENT, MAX_MEMBER_IDS};

/// How often a firing card's chart is redrawn when nothing else asks for it, in seconds.
pub const CHART_REFRESH_SECONDS: i64 = 30 * 60;
/// The least time between two "worse" replies, in seconds.
pub const WORSE_EVERY_SECONDS: i64 = 60 * 60;
/// How long a chart's read, drawing, upload and Slack's processing may take, in seconds: the host
/// answers [`CardEvent::TimedOut`] when it runs out.
pub const CHART_BUDGET_SECONDS: f64 = 10.0;
/// Checks in a row that try a chart the card doesn't have yet; then it waits
/// [`CHART_REFRESH_SECONDS`].
pub const CHART_TRIES: i128 = 3;
/// The most points an A card's chart reads: each one is a whole check of the monitor.
pub const CHART_POINTS: i128 = 30;
/// How long a later check waits for an upload Slack was still processing, in seconds.
pub const PENDING_CHECK_SECONDS: f64 = 1.0;
/// How far back an A card's chart reads at most, in hours.
pub const CHART_HOURS_MOST: i128 = 24;
/// How long a lease lasts once claimed, in seconds.
pub const LEASE_SECONDS: f64 = 60.0;
/// How long a recovery waits for a check or a click to finish with the card, in seconds.
pub const CLOSE_WAIT_SECONDS: f64 = 10.0;
/// How long a click waits for the card, in seconds: it is answered within Slack's 3 s.
pub const CLICK_WAIT_SECONDS: f64 = 2.5;
/// How many times a critical save is tried before the operation fails.
pub const SAVE_ATTEMPTS: u32 = 3;
/// The most reminders a card replies (`payload.REMINDER_CAP`).
pub const REMINDER_CAP: i128 = 3;
/// The event type of the metadata every card post, edit and reminder carries
/// (`STRUCT_MONITOR_ALERT_EVENT_TYPE`).
pub const EVENT_TYPE: &str = "struct_monitor_firing";

/// Why a closed firing closed, when the monitor closed it: such a card is left as it last read.
const CLOSED_WITH_MONITOR: [&str; 2] = ["monitor_disabled", "monitor_deleted"];

// ------------------------------------------------------------------------------- what is read

/// What the card reads of its monitor.
#[derive(Clone, Debug, PartialEq)]
pub struct CardMonitor {
    pub id: String,
    /// The monitor's name, raw.
    pub name: String,
    /// `critical`, `warning`, `info` or another level: the bar's colour, and the metadata's.
    pub severity: String,
    /// How its definition is stored.
    pub source: MonitorSource,
    /// Its evaluation window, in seconds; 0 reads as 300.
    pub evaluation_window_seconds: i64,
    /// How often it checks, in seconds; 0 reads as 60.
    pub cadence_seconds: i64,
    /// How long every group must stay quiet before a went-quiet monitor alerts, in seconds.
    pub for_seconds: i64,
    /// How long a monitor waits on missing data, in seconds; 0 reads as 600.
    pub no_data_threshold_seconds: i64,
    /// Its `threshold` column as stored, any JSON: `value` and `comparator` are read.
    pub threshold: Json,
    /// The keys it groups by, in order.
    pub group_by_keys: Vec<String>,
    /// When it last checked: the end of a roll-up card's series while a group fires.
    pub last_evaluated_at: Option<DateTime<Utc>>,
    /// The display name the host's template catalog gives a template monitor's `template_id`;
    /// `None` for a template the catalog doesn't know (Python's `get_template` raises).
    pub template_name: Option<String>,
}

/// What the card reads of a firing.
#[derive(Clone, Debug, PartialEq)]
pub struct CardFiring {
    pub id: String,
    /// `firing`, `resolved`, `expired` and the like.
    pub state: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    /// The value the check that opened it read.
    pub query_value: Option<f64>,
    /// What the evaluator recorded of it, any JSON, as stored: `facts`, `resolved_reason` and the
    /// cards' own `slack_cards` are read.
    pub evaluation_details: Json,
    /// Its group: each key and value, in the order stored.
    pub group: Vec<(String, Json)>,
}

/// One of the monitor's open firings, as the host read them to count the groups firing now.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenFiring {
    pub id: String,
    pub state: String,
    /// Its `evaluation_details`, as stored: `no_data_alert` is read.
    pub evaluation_details: Json,
}

/// What the host read when an operation started.
#[derive(Clone, Debug, PartialEq)]
pub struct Facts {
    pub monitor: CardMonitor,
    /// The firing as dispatched. Once the card's lease is claimed, the firing it answers with
    /// ([`CardEvent::Claimed`]) is the one read.
    pub firing: CardFiring,
    /// The monitor's open firings, read only for a monitor that groups (Python's
    /// `get_active_firings`); `None` when the read failed.
    pub open_firings: Option<Vec<OpenFiring>>,
    /// The reader's time zone for chart axes and times on the card; `None` reads as UTC.
    pub zone: Option<String>,
    /// What the metric catalog says of the metrics the monitor reads.
    pub metric_display: MetricDisplay,
    /// What the model catalog says of a deprecated model the firing calls (Python's
    /// `enrich_deprecation_info`: `deprecated_model`, `eol_at`, `provider` or `eol_by_provider`,
    /// `replacement`, `still_current_on`); empty when it says nothing.
    pub deprecation: Vec<(String, String)>,
    /// Whether the host reads series for an A card's chart (Python's `timeseries` reader is set).
    pub series: bool,
}

/// What the host gives every step.
#[derive(Clone, Copy)]
pub struct Context<'a> {
    /// The time an operation starts at: read at its first step.
    pub now: DateTime<Utc>,
    /// The installation's web address, which the card's link to the monitor starts with.
    pub site: &'a str,
    /// Nouns for group keys of the host's own, as [`crate::groups::group_noun`] takes them.
    pub extra_nouns: &'a BTreeMap<String, String>,
    /// How the card's buttons carry the firing and a mute choice.
    pub values: &'a dyn ButtonValues,
    /// How chart text is measured.
    pub measure: &'a dyn Measure,
    pub parser: &'a dyn Parser,
    /// Fallback time zone for a mute until tomorrow when the reader's zone is invalid.
    pub default_zone: &'a str,
}

/// A delivery's kind (Python's dispatch actions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dispatch {
    /// `DISPATCH_FIRING`: a new firing.
    Firing,
    /// `DISPATCH_REPEAT`: a later check whose repeat interval allows a reminder.
    Repeat,
    /// `DISPATCH_RESOLVED`: the firing closed.
    Resolved,
}

/// What a click on the card's menu changes.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// Unmute.
    Unmute,
    /// A mute chosen from the menu: `choice` as the menu's value names it (`1h`, `4h`, `more4h`,
    /// `tomorrow`, `recovers`), `zone` the reader's, `by` the Slack user who chose it.
    Mute {
        choice: String,
        zone: String,
        by: Option<String>,
    },
}

/// Each bucket's time and value (`None` where it isn't a number), in the read's order.
pub type Buckets = Vec<(DateTime<Utc>, Option<f64>)>;

/// What a chart's read of the monitor's series answered (Python's timeseries result).
#[derive(Clone, Debug, PartialEq)]
pub struct SeriesRead {
    /// Each bucket's time and value (`None` where it isn't a number), for the whole monitor.
    pub buckets: Buckets,
    /// Each group the read returned: its group and its buckets.
    pub groups: Vec<(Vec<(String, Json)>, Buckets)>,
}

/// An operation to start, or an answer to the last action asked.
#[derive(Clone, Debug, PartialEq)]
pub enum CardEvent {
    /// A delivery to the receiver `channel` (the key of the card's state), posting in
    /// `destination` (Python's `StandardCards.send`).
    Send {
        channel: String,
        destination: String,
        action: Dispatch,
        /// The receiver's repeat interval in seconds, which spaces an episode's reminders.
        interval: Option<i64>,
    },
    /// A check whose repeat interval held the reminder back (`StandardCards.refresh`).
    Refresh { channel: String },
    /// A click's change to the card (`StandardCards.change` with the click's mutation).
    Change { channel: String, change: Change },
    /// The lease is claimed: the firing as stored now.
    Claimed(CardFiring),
    /// Someone else holds the lease, for as long as the claim was told to wait.
    Busy,
    /// The card was posted: its `ts`, or `None` when Slack answered without one.
    Posted(Option<String>),
    /// The call went through: an edit, a reply, a critical save.
    Done,
    /// The call raised.
    Failed,
    /// What a family's evidence read gave; `None` when it raised, or a redraw gave none.
    Evidence(Option<Json>),
    /// What the series read gave; `None` when it raised.
    Series(Option<SeriesRead>),
    /// The chart's upload: its file id, or `None` when nothing was drawn or Slack gave no file id.
    Uploaded(Option<String>),
    /// Slack can show the upload.
    Ready,
    /// Slack can't show the upload yet.
    NotReady,
    /// The chart's time ([`CHART_BUDGET_SECONDS`]) ran out while waiting.
    TimedOut,
    /// The firing read: `None` when its row is gone.
    Firing(Option<StoredFiring>),
    /// The firings read (open ones, or those asked for by id), in the store's order.
    Firings(Vec<StoredFiring>),
    /// What the series per group gave; `None` when the read gave none (no reader, a failure, its
    /// own time out).
    GroupSeries(Option<GroupSeriesRead>),
}

impl CardEvent {
    fn starts(&self) -> bool {
        matches!(
            self,
            CardEvent::Send { .. } | CardEvent::Refresh { .. } | CardEvent::Change { .. }
        )
    }
}

/// A family's evidence to read.
#[derive(Clone, Debug, PartialEq)]
pub enum EvidenceRead {
    /// Read once, when the card opens (`FamilyCard.gather`).
    Gather { family: Family },
    /// Read again for a chart redrawn while it fires or at its close (`FamilyCard.redraw`), given
    /// the evidence the card holds; waited for at most [`CHART_BUDGET_SECONDS`].
    Redraw { family: Family, evidence: Json },
    /// An A card's chart: the monitor's series over `window_seconds`, in buckets of
    /// `bucket_seconds`.
    Series {
        window_seconds: i128,
        bucket_seconds: i128,
    },
    /// A roll-up card's series per group (Python's `read_group_series`), ending at `end`, the
    /// episode's latest check (none: where the read ends on its own). Answer `GroupSeries`, or
    /// `TimedOut` when a redraw's [`CHART_BUDGET_SECONDS`] ran out.
    GroupSeries { end: Option<DateTime<Utc>> },
}

/// The alert trend chart an A card shows (Python's `render_trend_png`): the arguments the card gives
/// it, which [`crate::trend::render_card_trend`] lays out.
#[derive(Clone, Debug, PartialEq)]
pub struct TrendArgs {
    pub values: Vec<f64>,
    pub threshold: Option<f64>,
    pub times: Vec<DateTime<Utc>>,
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    pub monitor_name: String,
    pub firings: Vec<DateTime<Utc>>,
    pub time_zone: Option<String>,
    pub peak_label: Option<String>,
    pub peak_at: Option<DateTime<Utc>>,
    pub line_color: (i64, i64, i64, i64),
}

/// A chart for the host to draw as a PNG and upload.
#[derive(Clone, Debug, PartialEq)]
pub enum ChartImage {
    /// A family's chart.
    Spec(ChartSpec),
    /// Several charts stacked top to bottom (the legs card's chart per leg).
    Stacked(Vec<ChartSpec>),
    /// An A card's chart.
    Trend(TrendArgs),
    /// Family B's breadth chart: the same trend chart, as [`crate::breadth`] gives its arguments.
    Breadth(BreadthTrend),
}

/// What the host does. Slack calls are made with the host's own Slack client.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Claim the card's lease on `firing_id` for `key` (`claim_slack_card`), for
    /// [`LEASE_SECONDS`], trying again every half second for `wait_seconds` while someone else
    /// holds it. Answer `Claimed`, `Busy` or `Failed`.
    Claim {
        firing_id: String,
        key: String,
        wait_seconds: f64,
    },
    /// Post the card (`post_message` with `unfurl_links` and `unfurl_media` false). Answer
    /// `Posted` or `Failed`.
    Post {
        channel: String,
        text: String,
        blocks: Vec<Json>,
        attachments: Vec<Json>,
        metadata: Json,
    },
    /// Edit the card (`update_message`). Answer `Done` or `Failed`.
    Edit {
        channel: String,
        ts: String,
        text: String,
        blocks: Vec<Json>,
        attachments: Vec<Json>,
        metadata: Json,
    },
    /// Reply in the card's thread (`post_message` with `thread_ts`, `unfurl_links` and
    /// `unfurl_media` false). Answer `Done` or `Failed`.
    Reply {
        channel: String,
        ts: String,
        text: String,
        blocks: Vec<Json>,
        broadcast: bool,
        metadata: Option<Json>,
    },
    /// Merge `patch` into the card's state on `firing_id` at `key` (`merge_slack_card_state`), and
    /// record `thread_ts` as the receiver's thread when given. A critical save is answered `Done`
    /// or `Failed`; attempt `n` after the first waits `0.5 × (n − 1)` seconds before it. Any other
    /// save is best-effort and answered by nothing.
    Save {
        firing_id: String,
        key: String,
        patch: Json,
        thread_ts: Option<String>,
        critical: bool,
        attempt: u32,
    },
    /// Read evidence or series. Answer `Evidence`, or `Series` for series.
    Read(EvidenceRead),
    /// Draw `chart` and upload the PNG as `filename` (`upload_private_file`), not shared yet; when
    /// nothing is drawn, no upload is made. Answer `Uploaded`, or `TimedOut`.
    Upload {
        channel: String,
        filename: String,
        chart: ChartImage,
    },
    /// Wait until Slack can show the upload (`wait_for_image_file`, with `timeout_seconds` when
    /// given). Answer `Ready`, `NotReady`, `Failed` or `TimedOut`.
    WaitForImage {
        channel: String,
        file: String,
        timeout_seconds: Option<f64>,
    },
    /// Delete an upload the card doesn't show (`delete_file`), best-effort.
    Delete { channel: String, file: String },
    /// Read the monitor's open firings (`get_active_firings`). Answer `Firings`, or `Failed`.
    OpenFirings,
    /// Read one firing (`get_by_id`). Answer `Firing`, or `Failed`.
    Firing { firing_id: String },
    /// Read the firings `ids` (`get_many_by_ids`): those whose rows are there. Answer `Firings`,
    /// or `Failed`.
    Firings { ids: Vec<String> },
    /// Emit the AppEvent `name` with `fields` (`emit_app_event`), answered by nothing. The host
    /// adds its own fields, and to a `failed` stage the name of what its failed call raised
    /// (`error`).
    AppEvent { name: String, fields: Json },
}

/// How a step leaves its operation.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// The last action asks for an answer: pass it back with the step's state.
    Waiting,
    /// The operation is over.
    Done,
    /// A delivery found the card's lease held by someone else (Python's `CardBusy`): the dispatch
    /// tries again.
    Busy,
    /// The operation failed where Python raises: a failed post, edit or reply, a critical save that
    /// failed every attempt, a view that can't be made.
    Failed,
    /// A click changed the card: the patch it saved (Python's `change` returns it).
    Changed(Json),
    /// A click changed nothing: `busy` (the card stayed busy, or has no state), `closed` or
    /// `malformed` (a choice the menu doesn't offer), as Python's click answers.
    Kept(&'static str),
}

/// An operation in flight between two answers: what started it and the answers so far.
#[derive(Clone, Debug)]
pub struct CardState {
    start: Box<Start>,
    answers: Vec<CardEvent>,
    emitted: usize,
}

#[derive(Clone, Debug)]
struct Start {
    event: CardEvent,
    facts: Facts,
    now: DateTime<Utc>,
}

/// What one step does.
#[derive(Clone, Debug)]
pub struct Step {
    /// What to do, in order: only the last may ask for an answer.
    pub actions: Vec<Action>,
    /// The operation to continue with the answer, while [`Outcome::Waiting`].
    pub state: Option<CardState>,
    /// The view of the card this step's last post or edit shows.
    pub view: Option<CardView>,
    pub outcome: Outcome,
}

/// `StandardCards.send`, `refresh` and `change`, one answer at a time (see the module
/// documentation). Start an operation with `prior` `None` and a [`CardEvent::Send`],
/// [`CardEvent::Refresh`] or [`CardEvent::Change`]; continue it with the state the last step
/// returned and the answer to its last action. `facts` and the time in `ctx` are read when the
/// operation starts, and kept to its end.
///
/// `None` for an answer with no operation to continue, an operation started mid-way, and an
/// answer that doesn't answer the action asked.
pub fn step(
    prior: Option<&CardState>,
    event: &CardEvent,
    facts: &Facts,
    ctx: &Context<'_>,
) -> Option<Step> {
    let (start, answers, emitted) = match prior {
        None if event.starts() => (
            Box::new(Start {
                event: event.clone(),
                facts: facts.clone(),
                now: ctx.now,
            }),
            Vec::new(),
            0,
        ),
        Some(state) if !event.starts() => {
            let mut answers = state.answers.clone();
            answers.push(event.clone());
            (state.start.clone(), answers, state.emitted)
        }
        _ => return None,
    };
    let mut run = Run {
        facts: &start.facts,
        now: start.now,
        ctx,
        answers: &answers,
        next: 0,
        actions: Vec::new(),
        views: Vec::new(),
    };
    let result = operate(&mut run, &start.event);
    if run.next != answers.len() {
        return None;
    }
    let actions = run.actions.get(emitted..)?.to_vec();
    let view = run
        .views
        .iter()
        .rev()
        .find(|(index, _)| *index >= emitted)
        .map(|(_, view)| view.clone());
    let total = run.actions.len();
    match result {
        Ok(outcome) => Some(Step {
            actions,
            state: None,
            view,
            outcome,
        }),
        Err(Stop::Wait) => Some(Step {
            actions,
            state: Some(CardState {
                start,
                answers,
                emitted: total,
            }),
            view,
            outcome: Outcome::Waiting,
        }),
        Err(Stop::Raise | Stop::Wrong) => None,
    }
}

// ------------------------------------------------------------------------------ the operations

/// Why an operation stops before its end.
#[derive(Debug, PartialEq)]
enum Stop {
    /// It needs an answer the host hasn't given yet.
    Wait,
    /// Python raises here.
    Raise,
    /// The answers don't fit the actions asked.
    Wrong,
}

type Flow<T> = Result<T, Stop>;

/// `Some` to `Ok`; `None`, where a pure function says Python raises, to [`Stop::Raise`].
fn raises<T>(value: Option<T>) -> Flow<T> {
    value.ok_or(Stop::Raise)
}

/// An operation run from its start over the answers given so far.
struct Run<'a> {
    facts: &'a Facts,
    now: DateTime<Utc>,
    ctx: &'a Context<'a>,
    answers: &'a [CardEvent],
    next: usize,
    actions: Vec<Action>,
    /// The view each post and edit shows, by the index of its action.
    views: Vec<(usize, CardView)>,
}

impl<'a> Run<'a> {
    /// Does `action`, which needs no answer.
    fn act(&mut self, action: Action) {
        self.actions.push(action);
    }

    /// Asks `action` and gives its answer, or stops to wait for it.
    fn ask(&mut self, action: Action) -> Flow<&'a CardEvent> {
        self.actions.push(action);
        let answer = self.answers.get(self.next).ok_or(Stop::Wait)?;
        self.next = self.next.saturating_add(1);
        Ok(answer)
    }

    /// Asks a post or an edit that shows `view`.
    fn ask_showing(&mut self, action: Action, view: &CardView) -> Flow<&'a CardEvent> {
        self.views.push((self.actions.len(), view.clone()));
        self.ask(action)
    }

    /// `_save`: merges `patch` into the card's state; a critical save is tried
    /// [`SAVE_ATTEMPTS`] times and then raises.
    fn save(
        &mut self,
        card: &Card<'_>,
        patch: Json,
        thread_ts: Option<&str>,
        critical: bool,
    ) -> Flow<()> {
        let action = |attempt| Action::Save {
            firing_id: card.firing.id.clone(),
            key: card.channel.to_string(),
            patch: patch.clone(),
            thread_ts: thread_ts.map(str::to_string),
            critical,
            attempt,
        };
        if !critical {
            self.act(action(1));
            return Ok(());
        }
        for attempt in 1..=SAVE_ATTEMPTS {
            match self.ask(action(attempt))? {
                CardEvent::Done => return Ok(()),
                CardEvent::Failed => {}
                _ => return Err(Stop::Wrong),
            }
        }
        Err(Stop::Raise)
    }

    /// `_discard`: deletes an upload, best-effort; nothing for no file.
    fn discard(&mut self, destination: &str, file: &str) {
        if !file.is_empty() {
            self.act(Action::Delete {
                channel: destination.to_string(),
                file: file.to_string(),
            });
        }
    }

    /// Asks an edit that shows `view` as `blocks` and `attachments`; `Failed` raises.
    fn edit(&mut self, edit: Edit<'_>, view: &CardView) -> Flow<()> {
        let action = Action::Edit {
            channel: edit.destination.to_string(),
            ts: edit.ts.to_string(),
            text: edit.text.to_string(),
            blocks: edit.blocks.to_vec(),
            attachments: edit.attachments.to_vec(),
            metadata: edit.metadata.clone(),
        };
        match self.ask_showing(action, view)? {
            CardEvent::Done => Ok(()),
            CardEvent::Failed => Err(Stop::Raise),
            _ => Err(Stop::Wrong),
        }
    }

    /// `_reply`: a reply in the card's thread; `Failed` raises.
    fn reply(
        &mut self,
        at: &Thread<'_>,
        text: String,
        broadcast: bool,
        metadata: Option<Json>,
    ) -> Flow<()> {
        let action = Action::Reply {
            channel: at.destination.to_string(),
            ts: at.ts.to_string(),
            blocks: render::reply_blocks(&text),
            text,
            broadcast,
            metadata,
        };
        match self.ask(action)? {
            CardEvent::Done => Ok(()),
            CardEvent::Failed => Err(Stop::Raise),
            _ => Err(Stop::Wrong),
        }
    }

    /// `_lease`'s claim: the firing as stored now, or `None` when someone else holds the card.
    fn claim(&mut self, channel: &str, wait_seconds: f64) -> Flow<Option<&'a CardFiring>> {
        let action = Action::Claim {
            firing_id: self.facts.firing.id.clone(),
            key: channel.to_string(),
            wait_seconds,
        };
        match self.ask(action)? {
            CardEvent::Claimed(firing) => Ok(Some(firing)),
            CardEvent::Busy => Ok(None),
            CardEvent::Failed => Err(Stop::Raise),
            _ => Err(Stop::Wrong),
        }
    }

    /// The rest of `_lease`: `body` holds the card, and the lease is released after it, also when
    /// it raises.
    fn leased<T>(&mut self, card: &Card<'_>, body: impl FnOnce(&mut Self) -> Flow<T>) -> Flow<T> {
        let result = body(self);
        if matches!(result, Ok(_) | Err(Stop::Raise)) {
            self.save(card, object(vec![("lease", Json::Null)]), None, false)?;
        }
        result
    }
}

/// What an edit shows.
struct Edit<'e> {
    destination: &'e str,
    ts: &'e str,
    text: &'e str,
    blocks: &'e [Json],
    attachments: &'e [Json],
    metadata: &'e Json,
}

/// Where the card's thread is.
struct Thread<'t> {
    destination: &'t str,
    ts: &'t str,
}

/// The card an operation changes: the facts, the firing as the lease answered it, and the time.
#[derive(Clone, Copy)]
struct Card<'c> {
    facts: &'c Facts,
    firing: &'c CardFiring,
    channel: &'c str,
    now: DateTime<Utc>,
    ctx: &'c Context<'c>,
}

impl<'c> Card<'c> {
    fn parser(&self) -> &'c dyn Parser {
        self.ctx.parser
    }

    /// `_metadata`: what every post, edit and reminder carries.
    fn metadata(&self, status: &str) -> Json {
        object(vec![
            ("event_type", Json::Str(EVENT_TYPE.to_string())),
            (
                "event_payload",
                object(vec![
                    ("monitor_id", Json::Str(self.facts.monitor.id.clone())),
                    ("firing_id", Json::Str(self.firing.id.clone())),
                    ("severity", Json::Str(self.facts.monitor.severity.clone())),
                    ("status", Json::Str(status.to_string())),
                ]),
            ),
        ])
    }

    fn render(&self, view: &CardView) -> Flow<RenderedCard> {
        raises(render::render(view, self.ctx.values))
    }
}

fn operate(run: &mut Run<'_>, event: &CardEvent) -> Flow<Outcome> {
    let result = match event {
        CardEvent::Send {
            channel,
            destination,
            action,
            interval,
        } => send(run, channel, destination, *action, *interval),
        CardEvent::Refresh { channel } => refresh(run, channel),
        CardEvent::Change { channel, change } => change_card(run, channel, change),
        _ => Err(Stop::Wrong),
    };
    match result {
        Err(Stop::Raise) => Ok(Outcome::Failed),
        other => other,
    }
}

/// Whether the monitor's cards roll up, one card per episode (`cards/episode.rs`).
fn rolls_up(facts: &Facts, parser: &dyn Parser) -> Flow<bool> {
    raises(rollup::rolls_up(&rollup_monitor(&facts.monitor), parser))
}

/// `StandardCards.send`.
fn send(
    run: &mut Run<'_>,
    channel: &str,
    destination: &str,
    action: Dispatch,
    interval: Option<i64>,
) -> Flow<Outcome> {
    let facts = run.facts;
    if rolls_up(facts, run.ctx.parser)? {
        return episode::send(run, channel, destination, action, interval);
    }
    let closing = action == Dispatch::Resolved;
    if closing && raises(card_state(&facts.firing.evaluation_details, channel))?.is_none() {
        return Ok(Outcome::Done);
    }
    let wait = if closing { CLOSE_WAIT_SECONDS } else { 0.0 };
    let Some(fresh) = run.claim(channel, wait)? else {
        return Ok(Outcome::Busy);
    };
    let card = Card {
        facts,
        firing: fresh,
        channel,
        now: run.now,
        ctx: run.ctx,
    };
    run.leased(&card, |run| {
        let state = raises(card_state(&fresh.evaluation_details, channel))?;
        match state {
            Some(state) if closing => close(run, &card, state)?,
            None if !closing => open(run, &card, destination)?,
            Some(state) if fresh.ended_at.is_none() => {
                refresh_card(run, &card, state, action == Dispatch::Repeat)?
            }
            _ => {}
        }
        Ok(Outcome::Done)
    })
}

/// `StandardCards.refresh`: never fails once it holds the lease; a card someone else is changing
/// is left to them.
fn refresh(run: &mut Run<'_>, channel: &str) -> Flow<Outcome> {
    let facts = run.facts;
    if rolls_up(facts, run.ctx.parser)? {
        return episode::refresh(run, channel);
    }
    let state = raises(card_state(&facts.firing.evaluation_details, channel))?;
    if state.is_none() || facts.firing.ended_at.is_some() {
        return Ok(Outcome::Done);
    }
    let held = (|| {
        let Some(fresh) = run.claim(channel, 0.0)? else {
            return Ok(Outcome::Done);
        };
        let card = Card {
            facts,
            firing: fresh,
            channel,
            now: run.now,
            ctx: run.ctx,
        };
        run.leased(&card, |run| {
            let state = raises(card_state(&fresh.evaluation_details, channel))?;
            if let (Some(state), None) = (state, fresh.ended_at) {
                refresh_card(run, &card, state, false)?;
            }
            Ok(Outcome::Done)
        })
    })();
    match held {
        Err(Stop::Raise) => Ok(Outcome::Done),
        other => other,
    }
}

/// `StandardCards.change` with the click's mutation (`CardClicks.click`'s `mutate`): decided on the
/// card as stored under its lease, then saved and edited in.
fn change_card(run: &mut Run<'_>, channel: &str, change: &Change) -> Flow<Outcome> {
    let facts = run.facts;
    let Some(fresh) = run.claim(channel, CLICK_WAIT_SECONDS)? else {
        return Ok(Outcome::Kept("busy"));
    };
    let card = Card {
        facts,
        firing: fresh,
        channel,
        now: run.now,
        ctx: run.ctx,
    };
    run.leased(&card, |run| {
        let Some(state) = raises(card_state(&fresh.evaluation_details, channel))? else {
            return Ok(Outcome::Kept("busy"));
        };
        if card_closed(fresh, &state) {
            return Ok(Outcome::Kept("closed"));
        }
        let patch = match change {
            Change::Unmute => object(vec![("mute", Json::Null)]),
            Change::Mute { choice, zone, by } => {
                let (current, _) = mute_of(Some(&state));
                let chosen = raises(mute_until(
                    choice,
                    card.now,
                    current,
                    zone,
                    card.ctx.default_zone,
                ))?;
                let Some((until, recovers)) = chosen else {
                    return Ok(Outcome::Kept("malformed"));
                };
                object(vec![
                    (
                        "mute",
                        object(vec![
                            (
                                "until",
                                until.map_or(Json::Null, |at| Json::Str(shared::iso(at))),
                            ),
                            ("recovers", Json::Bool(recovers)),
                            ("by", by.clone().map_or(Json::Null, Json::Str)),
                            ("at", Json::Str(shared::iso(card.now))),
                        ]),
                    ),
                    ("mute_ended_at", Json::Null),
                ])
            }
        };
        run.save(&card, patch.clone(), None, true)?;
        let state = merged(&state, &patch);
        let recovered = card_closed(fresh, &state);
        let file_id = text_field(&state, "file_id");
        let view = raises(view::card_view(
            &card,
            Some(&state),
            recovered,
            file_id,
            None,
            None,
        ))?;
        let rendered = card.render(&view)?;
        let destination = destination_of(&state, channel);
        let ts = ts_of(&state);
        let metadata = card.metadata(if recovered { "resolved" } else { "firing" });
        run.edit(
            Edit {
                destination: &destination,
                ts: &ts,
                text: &rendered.text,
                blocks: &rendered.blocks,
                attachments: &rendered.attachments,
                metadata: &metadata,
            },
            &view,
        )?;
        run.save(
            &card,
            object(vec![("digest", Json::Str(rendered.digest()))]),
            None,
            false,
        )?;
        Ok(Outcome::Changed(patch))
    })
}

/// `_open`: the card's words go up at once; the chart follows by an edit.
fn open(run: &mut Run<'_>, card: &Card<'_>, destination: &str) -> Flow<()> {
    let now = card.now;
    let own = raises(own_card(card))?;
    let mut evidence = None;
    if let Some((family, kind)) = &own {
        evidence = Some(episode::gather(run, card, family, *kind)?);
    }
    let recovered = card.firing.ended_at.is_some();
    let family = own.as_ref().map(|(family, _)| family);
    let view = raises(view::card_view(
        card,
        None,
        recovered,
        None,
        family,
        evidence.as_ref(),
    ))?;
    let rendered = card.render(&view)?;
    let metadata = card.metadata(if recovered { "resolved" } else { "firing" });
    let post = Action::Post {
        channel: destination.to_string(),
        text: rendered.text.clone(),
        blocks: rendered.blocks.clone(),
        attachments: rendered.attachments.clone(),
        metadata: metadata.clone(),
    };
    let ts = match run.ask_showing(post, &view)? {
        CardEvent::Posted(ts) => ts.clone(),
        CardEvent::Failed => return Err(Stop::Raise),
        _ => return Err(Stop::Wrong),
    };
    let Some(ts) = ts.filter(|ts| !ts.is_empty()) else {
        return Ok(());
    };
    let mut patch = vec![
        ("ts", Json::Str(ts.clone())),
        ("channel_id", Json::Str(destination.to_string())),
        ("posted_at", Json::Str(shared::iso(now))),
        ("file_id", Json::Null),
        ("chart_at", Json::Null),
        ("chart_owed", Json::Bool(true)),
        ("digest", Json::Str(rendered.digest())),
        ("hero", hero_json(&view)),
    ];
    if let (Some(family), Some(evidence)) = (family, &evidence) {
        patch.push(("family", families::family_json(family)));
        patch.push(("evidence", evidence.clone()));
    }
    let patch = object(patch);
    run.save(card, patch.clone(), Some(&ts), true)?;
    let state = merged(&patch, &object(vec![("chart_tries", Json::Int(0))]));
    let charting = Charting {
        destination,
        ts: &ts,
        view: &view,
        metadata: &metadata,
        own: own.as_ref(),
        evidence: evidence.as_ref(),
        final_edit: false,
    };
    add_chart(run, card, &state, &charting)?;
    Ok(())
}

/// What `_add_chart` is given besides the card's state.
struct Charting<'h> {
    destination: &'h str,
    ts: &'h str,
    view: &'h CardView,
    metadata: &'h Json,
    own: Option<&'h (Family, FamilyCard)>,
    evidence: Option<&'h Json>,
    /// The card's last edit (its close): it always redraws, and an upload it can't show is deleted.
    final_edit: bool,
}

/// `_add_chart`: draws the card's chart and edits it in, sharing it first. A chart problem never
/// fails the operation: the chart stays owed for the next checks.
fn add_chart(
    run: &mut Run<'_>,
    card: &Card<'_>,
    state: &Json,
    at: &Charting<'_>,
) -> Flow<Option<String>> {
    let hero_rank = view::hero_field(at.view, "rank").and_then(number);
    let chart_color = render::bar_color(Some(&at.view.level), at.view.color.as_deref());
    let remember = (!at.final_edit).then_some((hero_rank, chart_color.as_str()));
    let mut pending_upload: Option<String> = None;
    let mut chart = None;
    if let Some(pending) = text_field(state, "pending_file").filter(|file| !file.is_empty()) {
        let same = state.get("pending_for").and_then(number) == hero_rank
            && state.get("pending_color").and_then(Json::as_str) == Some(chart_color.as_str());
        if !at.final_edit && same {
            chart = pending_chart(run, at.destination, pending)?;
        } else {
            run.discard(at.destination, pending);
        }
    }
    if chart.is_none() {
        chart = match at.own {
            Some((family, own)) => {
                let empty = Json::Object(Vec::new());
                let evidence = at.evidence.unwrap_or(&empty);
                match view::own_chart(card, *own, family, evidence) {
                    Some(Some(image)) => upload(
                        run,
                        card,
                        at.destination,
                        image,
                        remember,
                        &mut pending_upload,
                    )?,
                    _ => None,
                }
            }
            None => a_chart(run, card, at.destination, remember, &mut pending_upload)?,
        };
    }
    let Some(chart) = chart else {
        if at.final_edit {
            if let Some(pending) = pending_upload.take() {
                run.discard(at.destination, &pending);
            }
        }
        let missed = Missed {
            pending: pending_upload.as_deref(),
            pending_for: hero_rank,
            pending_color: Some(&chart_color),
            target_color: Some(&chart_color),
            digest_lost: false,
        };
        missed_chart(run, card, state, &missed)?;
        return Ok(None);
    };
    let mut shown = at.view.clone();
    shown.chart_file_id = Some(chart.clone());
    let rendered = card.render(&shown)?;
    let mut shared_first = false;
    let mut edited = Ok(());
    if !rendered.share_blocks.is_empty() {
        let share = Edit {
            destination: at.destination,
            ts: at.ts,
            text: &rendered.text,
            blocks: &rendered.share_blocks,
            attachments: &[],
            metadata: at.metadata,
        };
        edited = run.edit(share, &shown);
        shared_first = edited.is_ok();
    }
    if edited.is_ok() {
        let full = Edit {
            destination: at.destination,
            ts: at.ts,
            text: &rendered.text,
            blocks: &rendered.blocks,
            attachments: &rendered.attachments,
            metadata: at.metadata,
        };
        edited = run.edit(full, &shown);
    }
    match edited {
        Ok(()) => {}
        Err(Stop::Raise) => {
            run.discard(at.destination, &chart);
            let missed = Missed {
                pending: None,
                pending_for: None,
                pending_color: None,
                target_color: Some(&chart_color),
                digest_lost: shared_first,
            };
            missed_chart(run, card, state, &missed)?;
            return Ok(None);
        }
        Err(stop) => return Err(stop),
    }
    let patch = object(vec![
        ("file_id", Json::Str(chart.clone())),
        ("chart_at", Json::Str(shared::iso(card.now))),
        ("chart_color", Json::Str(chart_color.clone())),
        ("chart_color_tried", Json::Null),
        ("chart_tries", Json::Int(0)),
        ("chart_owed", Json::Bool(false)),
        ("pending_file", Json::Null),
        ("pending_for", Json::Null),
        ("pending_color", Json::Null),
        ("digest", Json::Str(rendered.digest())),
    ]);
    run.save(card, patch, None, false)?;
    if let Some(old) = text_field(state, "file_id").filter(|old| !old.is_empty()) {
        if old != chart {
            run.discard(at.destination, old);
        }
    }
    Ok(Some(chart))
}

/// What `_missed_chart` is given besides the card's state.
struct Missed<'m> {
    pending: Option<&'m str>,
    pending_for: Option<f64>,
    pending_color: Option<&'m str>,
    target_color: Option<&'m str>,
    /// The share edit left the card as a lone image: the next check edits its words back in.
    digest_lost: bool,
}

/// `_missed_chart`: counts a try that left no chart; after [`CHART_TRIES`] it waits 30 minutes. A
/// new target colour starts a fresh count and is recorded as tried, without changing the colour of
/// the chart the card shows.
fn missed_chart(run: &mut Run<'_>, card: &Card<'_>, state: &Json, missed: &Missed<'_>) -> Flow<()> {
    let color = |key: &str| state.get(key).and_then(Json::as_str);
    let new_target = missed.target_color.is_some_and(|target| {
        state.get("file_id").is_some_and(Json::truthy)
            && color("chart_color") != Some(target)
            && color("chart_color_tried") != Some(target)
    });
    let prior = if new_target {
        0
    } else {
        raises(int_or_zero(state.get("chart_tries")))?
    };
    let tries = prior.saturating_add(1);
    let gave_up = tries >= CHART_TRIES;
    let pending = missed.pending.filter(|file| !file.is_empty());
    let mut patch = vec![
        ("chart_tries", Json::Int(if gave_up { 0 } else { tries })),
        ("chart_owed", Json::Bool(!gave_up)),
        (
            "pending_file",
            missed
                .pending
                .map_or(Json::Null, |file| Json::Str(file.to_string())),
        ),
        (
            "pending_for",
            pending
                .and(missed.pending_for)
                .map_or(Json::Null, Json::Float),
        ),
        (
            "pending_color",
            pending
                .and(missed.pending_color)
                .map_or(Json::Null, |color| Json::Str(color.to_string())),
        ),
        (
            "chart_color_tried",
            missed
                .target_color
                .map_or(Json::Null, |color| Json::Str(color.to_string())),
        ),
    ];
    if gave_up {
        patch.push(("chart_at", Json::Str(shared::iso(card.now))));
    }
    if missed.digest_lost {
        patch.push(("digest", Json::Null));
    }
    run.save(card, object(patch), None, false)
}

/// `_pending_chart`: an upload an earlier try left that Slack can show by now; one that still
/// can't is deleted, and the chart is drawn again.
fn pending_chart(run: &mut Run<'_>, destination: &str, pending: &str) -> Flow<Option<String>> {
    let wait = Action::WaitForImage {
        channel: destination.to_string(),
        file: pending.to_string(),
        timeout_seconds: Some(PENDING_CHECK_SECONDS),
    };
    match run.ask(wait)? {
        CardEvent::Ready => Ok(Some(pending.to_string())),
        CardEvent::NotReady | CardEvent::Failed => {
            run.discard(destination, pending);
            Ok(None)
        }
        _ => Err(Stop::Wrong),
    }
}

/// `_upload`: uploads a chart and waits until Slack can show it. Before the wait, a firing card
/// records the upload as its own (`remember`: the sentence's rank and the colour it is drawn for),
/// so the next check can show it; one Slack is still processing is left in `pending_upload`.
fn upload(
    run: &mut Run<'_>,
    card: &Card<'_>,
    destination: &str,
    image: ChartImage,
    remember: Option<(Option<f64>, &str)>,
    pending_upload: &mut Option<String>,
) -> Flow<Option<String>> {
    let filename = format!("alert-{}.png", py::slice(&card.firing.id, None, Some(8)));
    let action = Action::Upload {
        channel: destination.to_string(),
        filename,
        chart: image,
    };
    let file = match run.ask(action)? {
        CardEvent::Uploaded(Some(file)) => file.clone(),
        CardEvent::Uploaded(None) | CardEvent::Failed | CardEvent::TimedOut => return Ok(None),
        _ => return Err(Stop::Wrong),
    };
    if let Some((rank, color)) = remember {
        let patch = object(vec![
            ("pending_file", Json::Str(file.clone())),
            ("pending_for", rank.map_or(Json::Null, Json::Float)),
            ("pending_color", Json::Str(color.to_string())),
        ]);
        run.save(card, patch, None, false)?;
    }
    let wait = Action::WaitForImage {
        channel: destination.to_string(),
        file: file.clone(),
        timeout_seconds: None,
    };
    match run.ask(wait)? {
        CardEvent::Ready => Ok(Some(file)),
        CardEvent::NotReady | CardEvent::TimedOut => {
            *pending_upload = Some(file);
            Ok(None)
        }
        CardEvent::Failed => {
            run.discard(destination, &file);
            Ok(None)
        }
        _ => Err(Stop::Wrong),
    }
}

/// `_chart` and `_draw`: an A card's chart, from the monitor's series.
fn a_chart(
    run: &mut Run<'_>,
    card: &Card<'_>,
    destination: &str,
    remember: Option<(Option<f64>, &str)>,
    pending_upload: &mut Option<String>,
) -> Flow<Option<String>> {
    if !card.facts.series {
        return Ok(None);
    }
    let Some((window, bucket)) = window_and_bucket(&card.facts.monitor, card.firing, card.now)
    else {
        return Ok(None);
    };
    let read = Action::Read(EvidenceRead::Series {
        window_seconds: window,
        bucket_seconds: bucket,
    });
    let series = match run.ask(read)? {
        CardEvent::Series(Some(series)) => series,
        CardEvent::Series(None) | CardEvent::Failed | CardEvent::TimedOut => return Ok(None),
        _ => return Err(Stop::Wrong),
    };
    match trend_args(card, series, bucket) {
        Some(Some(args)) => upload(
            run,
            card,
            destination,
            ChartImage::Trend(args),
            remember,
            pending_upload,
        ),
        _ => Ok(None),
    }
}

/// `_refresh`: a later check. "Mute ended" when a timed mute ended; "worse" and the reminder
/// unless muted; the chart redrawn when it is due; the card edited when what it shows changed.
fn refresh_card(run: &mut Run<'_>, card: &Card<'_>, stored: Json, reminder: bool) -> Flow<()> {
    let now = card.now;
    let mut state = stored;
    let destination = destination_of(&state, card.channel);
    let ts = ts_of(&state);
    let thread = Thread {
        destination: &destination,
        ts: &ts,
    };
    let mut patch: Vec<(String, Json)> = Vec::new();
    let (until, recovers) = mute_of(Some(&state));
    let own = raises(stored_card(&state))?;
    let mut evidence = evidence_of(Some(&state));
    if let (Some(until), false) = (until, recovers) {
        if now >= until {
            let current = raises(view::card_view(card, Some(&state), false, None, None, None))?;
            let ended = match &own {
                Some((_, own)) => raises(view::own_mute_ended(
                    *own,
                    &render::live(&current),
                    &evidence,
                    now,
                ))?,
                None => None,
            };
            let text = match ended.filter(|text| !text.is_empty()) {
                Some(text) => text,
                None => format!(
                    "\u{1f514} Mute ended, still firing: {} \u{b7} {}",
                    raises(format::with_unit(
                        current.current,
                        current.wording.unit.as_deref()
                    ))?,
                    format::clock(now)
                ),
            };
            run.reply(&thread, text, false, None)?;
            let marks = object(vec![
                ("mute", Json::Null),
                ("mute_ended_at", Json::Str(shared::iso(now))),
            ]);
            run.save(card, marks, None, false)?;
            state = merged(&state, &object(vec![("mute", Json::Null)]));
        }
    }
    let is_muted = muted(Some(&state), now);
    let mut view = raises(view::card_view(card, Some(&state), false, None, None, None))?;
    if !is_muted {
        let worse_applies = match &own {
            None => true,
            Some((family, own)) => view::own_worse(*own, family),
        };
        let worse = if worse_applies {
            raises(worse(card, &state, &view))?
        } else {
            None
        };
        if let Some(worse) = worse {
            let unit = view.wording.unit.as_deref();
            let was = raises(format::with_unit(card.firing.query_value, unit))?;
            let floor = view
                .wording
                .limit_text
                .as_deref()
                .unwrap_or("")
                .starts_with("floor");
            let text = format!(
                "\u{2b06}\u{fe0f} *Worse:* {} now, {} from {was} when it opened \u{b7} {}",
                raises(format::with_unit(Some(worse), unit))?,
                if floor { "down" } else { "up" },
                format::clock(now)
            );
            run.reply(&thread, text, true, None)?;
            let marks = object(vec![
                ("worse_at", Json::Str(shared::iso(now))),
                ("worse_value", Json::Float(worse)),
            ]);
            run.save(card, marks.clone(), None, false)?;
            state = merged(&state, &marks);
        }
        let sent = raises(int_or_zero(state.get("reminders")))?;
        if reminder && sent < REMINDER_CAP {
            let unit = view.wording.unit.as_deref();
            let peak = match view.peak {
                Some(peak) if Some(peak) != view.current => {
                    format!(
                        " \u{b7} peaked at {}",
                        raises(format::with_unit(Some(peak), unit))?
                    )
                }
                _ => String::new(),
            };
            let own_text = match &own {
                Some((_, own)) => raises(view::own_reminder(
                    *own,
                    &render::live(&view),
                    &evidence,
                    now,
                ))?,
                None => None,
            };
            let text = match own_text.filter(|text| !text.is_empty()) {
                Some(text) => text,
                None => {
                    let since = raises(seconds_between(now, view.started_at))?;
                    format!(
                        "\u{23f0} Still firing after {} \u{b7} now {}{peak}",
                        raises(format::duration(since))?,
                        raises(format::with_unit(view.current, unit))?
                    )
                }
            };
            run.reply(&thread, text, false, Some(card.metadata("firing")))?;
            let marks = object(vec![
                ("reminders", Json::Int(sent.saturating_add(1))),
                ("reminded_at", Json::Str(shared::iso(now))),
            ]);
            run.save(card, marks.clone(), None, true)?;
            state = merged(&state, &marks);
        }
    }
    let file_id = text_field(&state, "file_id").map(str::to_string);
    let mut due = raises(chart_due(&state, &view, now))? && (own.is_some() || card.facts.series);
    if let (Some((family, kind)), true) = (&own, due) {
        match episode::redraw(run, card, family, *kind, &evidence)? {
            Some(fresh) => {
                put(&mut patch, "evidence", fresh.clone());
                evidence = fresh.clone();
                state = merged(&state, &object(vec![("evidence", fresh.clone())]));
                view = raises(view::card_view(card, Some(&state), false, None, None, None))?;
            }
            None => {
                due = false;
                let target = render::bar_color(Some(&view.level), view.color.as_deref());
                put(&mut patch, "chart_at", Json::Str(shared::iso(now)));
                put(&mut patch, "chart_color_tried", Json::Str(target.clone()));
                put(&mut patch, "chart_owed", Json::Bool(false));
                put(&mut patch, "chart_tries", Json::Int(0));
                if let Some(pending) =
                    text_field(&state, "pending_file").filter(|file| !file.is_empty())
                {
                    if state.get("pending_color").and_then(Json::as_str) != Some(target.as_str()) {
                        run.discard(&destination, pending);
                        put(&mut patch, "pending_file", Json::Null);
                        put(&mut patch, "pending_for", Json::Null);
                        put(&mut patch, "pending_color", Json::Null);
                    }
                }
            }
        }
    }
    if view.hero_changed {
        put(&mut patch, "hero", hero_json(&view));
    }
    view.chart_file_id = file_id;
    let rendered = card.render(&view)?;
    let digest = rendered.digest();
    if state.get("digest").and_then(Json::as_str) != Some(digest.as_str()) {
        let metadata = card.metadata("firing");
        run.edit(
            Edit {
                destination: &destination,
                ts: &ts,
                text: &rendered.text,
                blocks: &rendered.blocks,
                attachments: &rendered.attachments,
                metadata: &metadata,
            },
            &view,
        )?;
        put(&mut patch, "digest", Json::Str(digest));
    }
    if !patch.is_empty() {
        let patch = Json::Object(patch);
        run.save(card, patch.clone(), None, false)?;
        state = merged(&state, &patch);
    }
    if due {
        let metadata = card.metadata("firing");
        let charting = Charting {
            destination: &destination,
            ts: &ts,
            view: &view,
            metadata: &metadata,
            own: own.as_ref(),
            evidence: Some(&evidence),
            final_edit: false,
        };
        add_chart(run, card, &state, &charting)?;
    }
    Ok(())
}

/// `_close`: the card's last edit, when it recovered, was resolved by hand or closed without a
/// clear value. A card closed with its monitor (disabled or deleted) stays as it last read.
fn close(run: &mut Run<'_>, card: &Card<'_>, stored: Json) -> Flow<()> {
    let reason = raises(resolved_reason(&card.firing.evaluation_details))?;
    if reason.is_some_and(|reason| CLOSED_WITH_MONITOR.contains(&reason)) {
        return Ok(());
    }
    let mut state = stored;
    let destination = destination_of(&state, card.channel);
    let ts = ts_of(&state);
    let own = raises(stored_card(&state))?;
    let mut closing: Vec<(String, Json)> = Vec::new();
    let mut evidence = None;
    if let Some((family, kind)) = &own {
        if let Some(fresh) = episode::redraw(run, card, family, *kind, &evidence_of(Some(&state)))?
        {
            put(&mut closing, "evidence", fresh.clone());
            evidence = Some(fresh.clone());
            state = merged(&state, &object(vec![("evidence", fresh.clone())]));
        }
    }
    let file_id = text_field(&state, "file_id");
    let view = raises(view::card_view(
        card,
        Some(&state),
        true,
        file_id,
        None,
        None,
    ))?;
    let rendered = card.render(&view)?;
    let metadata = card.metadata("resolved");
    run.edit(
        Edit {
            destination: &destination,
            ts: &ts,
            text: &rendered.text,
            blocks: &rendered.blocks,
            attachments: &rendered.attachments,
            metadata: &metadata,
        },
        &view,
    )?;
    let mut patch = vec![
        ("digest".to_string(), Json::Str(rendered.digest())),
        ("mute".to_string(), Json::Null),
    ];
    for (key, value) in closing {
        put(&mut patch, &key, value);
    }
    if view.hero_changed {
        put(&mut patch, "hero", hero_json(&view));
    }
    let patch = Json::Object(patch);
    run.save(card, patch.clone(), None, false)?;
    if own.is_some() && evidence.is_none() {
        return Ok(());
    }
    let state = merged(
        &merged(&state, &patch),
        &object(vec![("chart_tries", Json::Int(0))]),
    );
    let charting = Charting {
        destination: &destination,
        ts: &ts,
        view: &view,
        metadata: &metadata,
        own: own.as_ref(),
        evidence: evidence.as_ref(),
        final_edit: true,
    };
    add_chart(run, card, &state, &charting)?;
    Ok(())
}

// ------------------------------------------------------------------------- what a card decides

/// `StandardCards.handles`: whether a send to `channel` goes through the card: a card already
/// exists for the channel, or it is a new firing in family A whose source the card can word, or in
/// a family whose own card supports it. Today's message stays everywhere else. `None` where Python
/// raises.
pub fn handles(facts: &Facts, channel: &str, action: Dispatch, ctx: &Context<'_>) -> Option<bool> {
    let firing = &facts.firing;
    if card_state(&firing.evaluation_details, channel)?.is_some() {
        return Some(true);
    }
    if action != Dispatch::Firing {
        return Some(false);
    }
    let details = mapping_or_empty(&firing.evaluation_details)?;
    let threads = mapping_or_empty(field(details, "dispatch_threads").unwrap_or(&Json::Null))?;
    if let Some(Json::Object(slack)) = field(threads, "slack") {
        if field(slack, channel).is_some_and(Json::truthy) {
            return Some(false); // already announced as today's message: it finishes its life that way
        }
    }
    let family = firing_family(facts, firing, ctx.parser)?;
    if !family.card {
        return Some(false);
    }
    if family.letter == "A" {
        return Some(card_source(&facts.monitor, ctx.parser)?.is_some());
    }
    let Some(own) = families::family_card(Some(&family)) else {
        return Some(false);
    };
    let card = Card {
        facts,
        firing,
        channel,
        now: ctx.now,
        ctx,
    };
    view::own_supports(&card, own, &family)
}

/// The query documents the host runs for an evidence `read` of the card on `firing`, by the name
/// [`evidence_from`] takes each result by; none for a family read another way. `None` where they
/// can't be made.
pub fn evidence_documents(
    facts: &Facts,
    firing: &CardFiring,
    read: &EvidenceRead,
    ctx: &Context<'_>,
) -> Option<Vec<(&'static str, Json)>> {
    let (family, redraw) = match read {
        EvidenceRead::Gather { family } => (family, false),
        EvidenceRead::Redraw { family, .. } => (family, true),
        _ => return Some(Vec::new()),
    };
    match families::family_card(Some(family)) {
        Some(FamilyCard::Quiet) => {
            let quiet = view::quiet_context(&facts.monitor, firing);
            quiet::documents(&quiet, family, ctx.now, redraw, ctx.parser)
        }
        _ => Some(Vec::new()),
    }
}

/// The answer to an evidence `read` of the card on `firing` ([`CardEvent::Evidence`]) from what its
/// [`evidence_documents`] brought back: `results`, without those that failed or ran out of time.
pub fn evidence_from(
    facts: &Facts,
    firing: &CardFiring,
    read: &EvidenceRead,
    results: &[(&'static str, Json)],
    ctx: &Context<'_>,
) -> Option<Json> {
    let result = |name: &str| {
        results
            .iter()
            .find(|(read, _)| *read == name)
            .map(|(_, result)| result)
    };
    let (family, stored) = match read {
        EvidenceRead::Gather { family } => (family, None),
        EvidenceRead::Redraw { family, evidence } => (family, Some(evidence)),
        _ => return None,
    };
    match families::family_card(Some(family)) {
        Some(FamilyCard::Quiet) => {
            let quiet = view::quiet_context(&facts.monitor, firing);
            let reads = quiet::Reads {
                arrivals: result("arrivals"),
                last_line: result("last_line"),
            };
            match stored {
                None => quiet::gathered(&quiet, family, ctx.now, &reads, ctx.parser),
                Some(stored) => {
                    quiet::redrawn(&quiet, family, stored, ctx.now, &reads, ctx.parser)?
                }
            }
        }
        _ => None,
    }
}

/// `StandardCards.family`: the firing's family; a monitor that groups counts its groups firing now
/// (two or more is B). Open firings that couldn't be read make the family `?`, which has no card.
pub fn family(facts: &Facts, parser: &dyn Parser) -> Option<Family> {
    firing_family(facts, &facts.firing, parser)
}

fn firing_family(facts: &Facts, firing: &CardFiring, parser: &dyn Parser) -> Option<Family> {
    let mut groups: i64 = 1;
    if !facts.monitor.group_by_keys.is_empty() {
        let Some(open) = &facts.open_firings else {
            return Some(Family::new("?", "unknown group count", false));
        };
        let mut ids: Vec<&str> = Vec::new();
        for other in open {
            let details = mapping_or_empty(&other.evaluation_details)?;
            let no_data = field(details, "no_data_alert").is_some_and(Json::truthy);
            if other.state == "firing" && !no_data && !ids.contains(&other.id.as_str()) {
                ids.push(&other.id);
            }
        }
        if !ids.contains(&firing.id.as_str()) {
            ids.push(&firing.id);
        }
        groups = i64::try_from(ids.len()).unwrap_or(i64::MAX).max(1);
    }
    let event = event_of(firing)?.unwrap_or("breach");
    let state = FiringState {
        state: firing.state.clone(),
        evaluation_details: firing.evaluation_details.clone(),
    };
    family::classify(&facts.monitor.source, &state, groups, Some(event), parser)
}

/// `_event`: step 1 of the family, read as today's message reads it.
fn event_of(firing: &CardFiring) -> Option<Option<&'static str>> {
    let details = mapping_or_empty(&firing.evaluation_details)?;
    let get = |key: &str| field(details, key);
    Some(if get("unhealthy").is_some_and(Json::truthy) {
        Some("unhealthy")
    } else if firing.state == "expired" {
        Some("expired")
    } else if get("no_data_alert").is_some_and(Json::truthy) {
        Some("no_data")
    } else if matches!(get("each_new_row"), Some(Json::Object(_))) {
        Some("each_new_row")
    } else {
        None
    })
}

/// `_own_card`: the firing's family and its own card, when it has one (not A, and the card
/// supports the firing).
fn own_card(card: &Card<'_>) -> Option<Option<(Family, FamilyCard)>> {
    let family = firing_family(card.facts, card.firing, card.parser())?;
    if family.letter == "A" || !family.card {
        return Some(None);
    }
    let Some(own) = families::family_card(Some(&family)) else {
        return Some(None);
    };
    Some(view::own_supports(card, own, &family)?.then_some((family, own)))
}

/// `_stored_card`: the family a card was opened as and its own card; `None` for an A card.
fn stored_card(state: &Json) -> Option<Option<(Family, FamilyCard)>> {
    let Some(family) = families::stored_family(state)? else {
        return Some(None);
    };
    if family.letter == "A" {
        return Some(None);
    }
    Some(families::family_card(Some(&family)).map(|own| (family, own)))
}

/// What a monitor's "crossed a line" card is written from (Python's `CardSource`).
#[derive(Clone, Debug, PartialEq)]
pub enum CardSource {
    /// A condition: its document, and the unit of the value its threshold compares.
    Condition {
        doc: Box<Monitor>,
        unit: Option<String>,
    },
    /// A template, by the display name the host's catalog gives it.
    Template { name: String },
}

impl CardSource {
    /// The condition's document; `None` for a template.
    pub fn doc(&self) -> Option<&Monitor> {
        match self {
            CardSource::Condition { doc, .. } => Some(doc),
            CardSource::Template { .. } => None,
        }
    }
}

/// `card_source`: the source of a "crossed a line" card for the monitor, `Some(None)` when it
/// isn't one: a condition that decodes in `aggregate` mode with a threshold and no
/// `minShareOfGroups`, or a template the host's catalog names
/// ([`CardMonitor::template_name`]). `None` where this crate can't tell whether the condition
/// decodes.
pub fn card_source(monitor: &CardMonitor, parser: &dyn Parser) -> Option<Option<CardSource>> {
    match monitor.source.source_type.as_str() {
        "condition" => Some(shared::crossing_doc(&monitor.source, parser)?.map(|doc| {
            let unit = match &doc.detect {
                Detect::Threshold(detect) => units::output_unit(&doc, &detect.on, &BTreeMap::new()),
                _ => None,
            };
            CardSource::Condition {
                doc: Box::new(doc),
                unit,
            }
        })),
        "template" => Some(
            monitor
                .template_name
                .clone()
                .map(|name| CardSource::Template { name }),
        ),
        _ => Some(None),
    }
}

/// `card_state`: the card's state for `channel` (`evaluation_details.slack_cards.<channel>`) when
/// it is an object with a `ts` Python reads as true; `Some(None)` for none. `None` for details
/// that are neither an object nor empty, where Python raises.
pub fn card_state(details: &Json, channel: &str) -> Option<Option<Json>> {
    let details = mapping_or_empty(details)?;
    let Some(Json::Object(cards)) = field(details, "slack_cards") else {
        return Some(None);
    };
    match field(cards, channel) {
        Some(state @ Json::Object(fields)) if field(fields, "ts").is_some_and(Json::truthy) => {
            Some(Some(state.clone()))
        }
        _ => Some(None),
    }
}

/// `rollup.card_closed`: whether the card is closed: an episode's card once its last firing
/// closed (its state's `closed_at`), any other card with its firing.
pub fn card_closed(firing: &CardFiring, state: &Json) -> bool {
    if is_episode(state) {
        return state.get("closed_at").is_some_and(Json::truthy);
    }
    firing.ended_at.is_some()
}

/// `rollup.is_episode`: whether a card's state is a card holding several firings (an anchor or a
/// member of one).
pub fn is_episode(state: &Json) -> bool {
    matches!(state, Json::Object(fields) if field(fields, "members").is_some() || field(fields, "anchor").is_some())
}

/// `mute_of`: a card's mute, until when and whether until it recovers.
pub fn mute_of(state: Option<&Json>) -> (Option<DateTime<Utc>>, bool) {
    match state.and_then(|state| state.get("mute")) {
        Some(mute @ Json::Object(_)) => (
            mute.get("until").and_then(parse_at),
            mute.get("recovers").is_some_and(Json::truthy),
        ),
        _ => (None, false),
    }
}

/// `muted`: whether the card is muted at `now`.
pub fn muted(state: Option<&Json>, now: DateTime<Utc>) -> bool {
    let (until, recovers) = mute_of(state);
    recovers || until.is_some_and(|until| now < until)
}

/// `mute_until`: when a mute chosen on the card ends, and whether it lasts until the alert
/// recovers: `1h` and `4h` from `now`, `more4h` four hours past the current mute's end (or `now`),
/// `tomorrow` 9 AM tomorrow on `zone`'s clock (`fallback` for a zone that doesn't read), and
/// `recovers` with no end. `Some(None)` for a choice the menu doesn't offer, where Python raises
/// `ValueError`; `None` where a time falls outside Python's years 1 to 9999 (`OverflowError`).
pub fn mute_until(
    choice: &str,
    now: DateTime<Utc>,
    current: Option<DateTime<Utc>>,
    zone: &str,
    fallback: &str,
) -> Option<Option<(Option<DateTime<Utc>>, bool)>> {
    let hours =
        |from: DateTime<Utc>, hours: i64| -> Option<Option<(Option<DateTime<Utc>>, bool)>> {
            let until = from.checked_add_signed(TimeDelta::try_hours(hours)?)?;
            in_years(until).then_some(Some((Some(until), false)))
        };
    match choice {
        "1h" => hours(now, 1),
        "4h" => hours(now, 4),
        "more4h" => hours(current.map_or(now, |current| current.max(now)), 4),
        "tomorrow" => {
            let zone = Zone::named(zone).or_else(|| Zone::named(fallback))?;
            let local = zone.local(now)?;
            let tomorrow = local.wall.checked_add_signed(TimeDelta::try_days(1)?)?;
            if !(1..=9999).contains(&tomorrow.year()) {
                return None; // Python's dates end with the year 9999
            }
            let nine = tomorrow.date().and_time(NaiveTime::from_hms_opt(9, 0, 0)?);
            let until = zone.instant(nine, false)?;
            in_years(until).then_some(Some((Some(until), false)))
        }
        "recovers" => Some(Some((None, true))),
        _ => Some(None),
    }
}

/// `_chart_due`: whether this check draws the chart: the sentence moved, a new bar colour hasn't
/// been tried, an upload is waiting, a chart is owed (a new card, or a try that left none), else
/// every [`CHART_REFRESH_SECONDS`]. `None` where Python raises (a count `int()` refuses).
pub fn chart_due(state: &Json, view: &CardView, now: DateTime<Utc>) -> Option<bool> {
    if view.hero_changed || state.get("pending_file").is_some_and(Json::truthy) {
        return Some(true);
    }
    if color_change_due(state, view) {
        return Some(true);
    }
    let chart_at = state.get("chart_at").and_then(parse_at);
    match chart_at {
        Some(chart_at) if !state.get("chart_owed").is_some_and(Json::truthy) => {
            #[allow(clippy::cast_precision_loss)] // a whole number of seconds far inside 2^53
            let refresh = CHART_REFRESH_SECONDS as f64;
            Some(seconds_between(now, chart_at)? >= refresh)
        }
        _ => Some(int_or_zero(state.get("chart_tries"))? < CHART_TRIES),
    }
}

/// `_color_change_due`: whether the chart the card shows is in an older bar colour that hasn't
/// been tried yet.
pub fn color_change_due(state: &Json, view: &CardView) -> bool {
    let target = render::bar_color(Some(&view.level), view.color.as_deref());
    let color = |key: &str| state.get(key).and_then(Json::as_str);
    state.get("file_id").is_some_and(Json::truthy)
        && color("chart_color") != Some(target.as_str())
        && color("chart_color_tried") != Some(target.as_str())
}

/// `_window_and_bucket`: an A card's chart window, `max(2 × window, 1 h)` widened to reach back
/// past the firing's start, at most [`CHART_HOURS_MOST`]; and its step, at most [`CHART_POINTS`]
/// points, each a whole number of checks. `None` where Python raises.
pub fn window_and_bucket(
    monitor: &CardMonitor,
    firing: &CardFiring,
    now: DateTime<Utc>,
) -> Option<(i128, i128)> {
    let cadence = i128::from(if monitor.cadence_seconds == 0 {
        60
    } else {
        monitor.cadence_seconds
    });
    let own = i128::from(if monitor.evaluation_window_seconds == 0 {
        300
    } else {
        monitor.evaluation_window_seconds
    });
    let elapsed = py::trunc(seconds_between(now, firing.started_at)?)?;
    #[allow(clippy::cast_possible_truncation)]
    // whole, and far inside an i128: Python's dates span 3e11 s
    let since_start = (elapsed as i128).checked_add(own)?;
    let most = CHART_HOURS_MOST.checked_mul(3600)?;
    let window = own.checked_mul(2)?.max(3600).max(since_start).min(most);
    let per_point = CHART_POINTS.checked_mul(cadence)?;
    if per_point == 0 {
        return None;
    }
    #[allow(clippy::cast_precision_loss)] // Python's true division of two ints rounds the same way
    let points = py::ceil(window as f64 / per_point as f64)?;
    #[allow(clippy::cast_possible_truncation)] // whole, and at most a day's seconds
    let steps = (points as i128).max(1);
    Some((window, cadence.checked_mul(steps)?))
}

/// `_worse`: the value now when it is clearly worse: its distance past the limit has doubled since
/// the card opened (or since the last "worse"), at most once an hour. `None` where Python raises.
fn worse(card: &Card<'_>, state: &Json, view: &CardView) -> Option<Option<f64>> {
    let Some(source) = card_source(&card.facts.monitor, card.parser())? else {
        return Some(None);
    };
    let Some(doc) = source.doc() else {
        return Some(None);
    };
    let (op, limit) = wording::threshold_op(doc);
    if let Some(last) = state.get("worse_at").and_then(parse_at) {
        #[allow(clippy::cast_precision_loss)] // a whole number of seconds far inside 2^53
        let every = WORSE_EVERY_SECONDS as f64;
        if seconds_between(card.now, last)? < every {
            return Some(None);
        }
    }
    let base_value = match state.get("worse_value").and_then(number_or_bool) {
        Some(value) => Some(value),
        None => card.firing.query_value,
    };
    let base = distance(op, limit, base_value);
    let now_distance = distance(op, limit, view.current);
    let (Some(base), Some(now_distance)) = (base, now_distance) else {
        return Some(None);
    };
    if base <= 0.0 {
        return Some(None);
    }
    Some(if now_distance >= 2.0 * base {
        view.current
    } else {
        None
    })
}

/// `_distance`: how far `value` is past the limit, in the direction that breaches.
fn distance(op: Option<&str>, limit: Option<f64>, value: Option<f64>) -> Option<f64> {
    let (op, limit, value) = (op?, limit?, value?);
    match op {
        ">" | ">=" => Some(value - limit),
        "<" | "<=" => Some(limit - value),
        _ => None,
    }
}

/// `_with_checks` and the rest of `_draw`: an A card's chart from the series read: the firing's
/// group's buckets (the whole monitor's for a firing without a group), with the values its own
/// checks read at their times (a point within half a bucket of one gives way to it), captioned with
/// the value the sentence names. `Some(None)` with fewer than two points; `None` where Python
/// raises.
fn trend_args(card: &Card<'_>, series: &SeriesRead, bucket: i128) -> Option<Option<TrendArgs>> {
    let firing = card.firing;
    let monitor = &card.facts.monitor;
    let group: Vec<(String, String)> = firing
        .group
        .iter()
        .map(|(key, value)| (key.clone(), py::str_of(value)))
        .collect();
    let buckets: &[(DateTime<Utc>, Option<f64>)] = if group.is_empty() {
        &series.buckets
    } else {
        series
            .groups
            .iter()
            .find(|(dimensions, _)| {
                let read: Vec<(String, String)> = dimensions
                    .iter()
                    .map(|(key, value)| (key.clone(), py::str_of(value)))
                    .collect();
                same_pairs(&read, &group)
            })
            .map_or(&[], |(_, buckets)| buckets.as_slice())
    };
    let points: Vec<(DateTime<Utc>, f64)> = buckets
        .iter()
        .filter_map(|(at, value)| value.map(|value| (*at, value)))
        .collect();
    let facts = view::facts_of(&firing.evaluation_details)?;
    let fact = |key: &str| facts.and_then(|facts| facts.get(key));
    let opened = firing.query_value;
    let start = points.first().map(|(at, _)| *at);
    let mut checks: Vec<(DateTime<Utc>, f64)> = Vec::new();
    if let Some(opened) = opened {
        if start.is_none_or(|start| firing.started_at >= start) {
            checks.push((firing.started_at, opened));
        }
    }
    let peak = fact("peak").and_then(number);
    let peak_at = fact("peak_at").and_then(parse_at);
    let current = fact("current").and_then(number);
    let as_of = fact("as_of").and_then(parse_at);
    if let (Some(peak), Some(peak_at)) = (peak, peak_at) {
        checks.push((peak_at, peak));
    }
    if let (Some(current), Some(as_of)) = (current, as_of) {
        checks.push((as_of, current));
    }
    let (named, named_at) = match (peak, peak_at, opened) {
        (Some(peak), Some(peak_at), _) => (Some(peak), Some(peak_at)),
        (_, _, Some(opened)) => (Some(opened), Some(firing.started_at)),
        _ => (None, None),
    };
    let points = if checks.is_empty() {
        points
    } else {
        #[allow(clippy::cast_precision_loss)] // Python's true division of an int by 2
        let half = bucket as f64 / 2.0;
        let mut merged: Vec<(DateTime<Utc>, f64)> = Vec::new();
        for (at, value) in &points {
            let mut far = true;
            for (check, _) in &checks {
                if seconds_between(*at, *check)?.abs() < half {
                    far = false;
                }
            }
            if far {
                keep_last(&mut merged, *at, *value);
            }
        }
        for (at, value) in &checks {
            keep_last(&mut merged, *at, *value);
        }
        merged.sort_by_key(|point| point.0);
        merged
    };
    if points.len() < 2 {
        return Some(None);
    }
    let threshold = match monitor.threshold.get("value") {
        Some(value) => number_or_bool(value),
        None if mapping_or_empty(&monitor.threshold).is_none() => return None,
        None => None,
    };
    let times: Vec<DateTime<Utc>> = points.iter().map(|(at, _)| *at).collect();
    let (Some(first), Some(last)) = (times.first().copied(), times.last().copied()) else {
        return Some(None);
    };
    let end = if firing.ended_at.is_some() {
        last
    } else {
        last.max(card.now)
    };
    let peak_label = match named {
        Some(named) => Some(chart_layout::format_plot_number(named)?),
        None => None,
    };
    let line_color = render::bar_color_rgba(Some(&monitor.severity), None)?;
    Some(Some(TrendArgs {
        values: points.iter().map(|(_, value)| *value).collect(),
        threshold,
        times,
        window_start: first,
        window_end: end,
        monitor_name: monitor.name.clone(),
        firings: vec![firing.started_at],
        time_zone: card.facts.zone.clone(),
        peak_label,
        peak_at: named_at,
        line_color,
    }))
}

/// `dict(pairs)` one pair at a time: a time already there keeps its place and takes the new value.
fn keep_last(points: &mut Vec<(DateTime<Utc>, f64)>, at: DateTime<Utc>, value: f64) {
    match points.iter_mut().find(|(seen, _)| *seen == at) {
        Some(point) => point.1 = value,
        None => points.push((at, value)),
    }
}

/// Two groups equal as Python's dicts compare: the same keys, each with the same text.
fn same_pairs(a: &[(String, String)], b: &[(String, String)]) -> bool {
    let a: BTreeMap<&str, &str> = a.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let b: BTreeMap<&str, &str> = b.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    a == b
}

// ----------------------------------------------------------------------------------- the pieces

/// The monitor as the roll-up reads it.
fn rollup_monitor(monitor: &CardMonitor) -> RollupMonitor {
    RollupMonitor {
        name: monitor.name.clone(),
        severity: monitor.severity.clone(),
        source: monitor.source.clone(),
        group_by_keys: monitor.group_by_keys.clone(),
        threshold: monitor.threshold.clone(),
        evaluation_window_seconds: monitor.evaluation_window_seconds,
    }
}

/// `payload.resolved_reason`: why a closed firing closed, when its details say it in text.
fn resolved_reason(details: &Json) -> Option<Option<&str>> {
    let details = mapping_or_empty(details)?;
    Some(field(details, "resolved_reason").and_then(Json::as_str))
}

/// `_evidence_of`: the evidence a family's card read on its first post; `{}` for none.
fn evidence_of(state: Option<&Json>) -> Json {
    match state.and_then(|state| state.get("evidence")) {
        Some(evidence @ Json::Object(_)) => evidence.clone(),
        _ => Json::Object(Vec::new()),
    }
}

/// The view's `hero`, as a card's state stores it.
fn hero_json(view: &CardView) -> Json {
    view.hero.clone().map_or(Json::Null, Json::Object)
}

/// `str(state.get("channel_id") or channel)`: where the card was posted.
fn destination_of(state: &Json, channel: &str) -> String {
    match state.get("channel_id").filter(|value| value.truthy()) {
        Some(value) => py::str_of(value),
        None => channel.to_string(),
    }
}

/// `str(state["ts"])`: the card's message.
fn ts_of(state: &Json) -> String {
    state.get("ts").map_or_else(String::new, py::str_of)
}

/// `state.get(key)` when it is text.
fn text_field<'s>(state: &'s Json, key: &str) -> Option<&'s str> {
    state.get(key).and_then(Json::as_str)
}

/// `{**state, **patch}`: the state's keys in their places, each the patch's value when it has
/// one, then the patch's new keys.
fn merged(state: &Json, patch: &Json) -> Json {
    let mut out: Vec<(String, Json)> = state.as_object().map(<[_]>::to_vec).unwrap_or_default();
    for (key, value) in patch.as_object().unwrap_or(&[]) {
        put(&mut out, key, value.clone());
    }
    Json::Object(out)
}

/// `fields[key] = value`: in its place when the key is there, else at the end.
fn put(fields: &mut Vec<(String, Json)>, key: &str, value: Json) {
    match fields.iter_mut().find(|(name, _)| name == key) {
        Some(slot) => slot.1 = value,
        None => fields.push((key.to_string(), value)),
    }
}

/// `int(value or 0)`: a count as Python reads one, an integer, a float cut toward zero or text in
/// Python's integer syntax, held in an `i128`: a count past either end reads as that end. A card
/// compares a count with 3 and writes one more back only below it, so every decision is Python's;
/// what differs is the count written back from below -2^127, which is -2^127 + 1 where Python
/// writes its own value plus one (the architecture page's exceptions). `None` where `int()` raises.
fn int_or_zero(value: Option<&Json>) -> Option<i128> {
    match value {
        None => Some(0),
        Some(value) if !value.truthy() => Some(0),
        Some(Json::Bool(_)) => Some(1),
        Some(Json::Int(value)) => Some(*value),
        Some(Json::Float(value)) => {
            let whole = py::trunc(*value)?;
            // `as` holds a whole number past an i128 at the end of its sign.
            #[allow(clippy::cast_possible_truncation)]
            Some(whole as i128)
        }
        Some(Json::Str(text)) => {
            let digits = py::parse_int_text(text)?;
            // The text of a whole number, so only one past an i128 fails to parse.
            Some(digits.parse().unwrap_or(if digits.starts_with('-') {
                i128::MIN
            } else {
                i128::MAX
            }))
        }
        Some(_) => None,
    }
}

/// `_number`: an integer or a float, as a float; not `true` or `false`.
fn number(value: &Json) -> Option<f64> {
    match value {
        #[allow(clippy::cast_precision_loss)] // Python's float() of an int rounds the same way
        Json::Int(value) => Some(*value as f64),
        Json::Float(value) => Some(*value),
        _ => None,
    }
}

/// `isinstance(value, (int, float))`, as a float: `true` and `false` count as 1 and 0.
fn number_or_bool(value: &Json) -> Option<f64> {
    match value {
        Json::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        other => number(other),
    }
}

/// `_parse`: a stored time (ISO 8601, `Z` or an offset, none for UTC) as an instant; `None` for
/// anything else. Never raises.
fn parse_at(value: &Json) -> Option<DateTime<Utc>> {
    let Json::Str(text) = value else {
        return None;
    };
    if text.is_empty() {
        return None;
    }
    let at = py::fromisoformat(&text.replace('Z', "+00:00"))?;
    let instant = match at.offset {
        Some(offset) => at.wall.checked_sub_signed(offset)?,
        None => at.wall,
    };
    Some(instant.and_utc())
}

/// `(later - earlier).total_seconds()`.
fn seconds_between(later: DateTime<Utc>, earlier: DateTime<Utc>) -> Option<f64> {
    shared::total_seconds(later.signed_duration_since(earlier).num_microseconds()?)
}

/// Whether an instant is inside Python's years 1 to 9999.
fn in_years(at: DateTime<Utc>) -> bool {
    (1..=9999).contains(&at.year())
}

/// `(value or {})` as a mapping: an object's fields, none for a value Python reads as false;
/// `None` for anything else, where Python raises.
fn mapping_or_empty(value: &Json) -> Option<&[(String, Json)]> {
    match value {
        Json::Object(fields) => Some(fields),
        other if !other.truthy() => Some(&[]),
        _ => None,
    }
}

/// `mapping.get(key)`: the first field named `key`.
fn field<'f>(fields: &'f [(String, Json)], key: &str) -> Option<&'f Json> {
    fields
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2^127, the first whole number past an `i128`, as text.
    const PAST_I128: &str = "170141183460469231731687303715884105728";

    fn count(value: Json) -> Option<i128> {
        int_or_zero(Some(&value))
    }

    #[test]
    fn a_count_inside_an_i128_reads_as_python_reads_it() {
        assert_eq!(count(Json::Int(i128::MAX)), Some(i128::MAX));
        assert_eq!(count(Json::Int(i128::MIN)), Some(i128::MIN));
        assert_eq!(count(Json::Str(i128::MAX.to_string())), Some(i128::MAX));
        assert_eq!(count(Json::Str(i128::MIN.to_string())), Some(i128::MIN));
        assert_eq!(count(Json::Str(" -0_07 ".to_string())), Some(-7));
        assert_eq!(count(Json::Float(-2.9)), Some(-2));
        // The largest float below 2^127 (floats there are 2^74 apart), and -2^127, are whole and
        // inside.
        let below = 2f64.powi(127) - 2f64.powi(74);
        assert_eq!(
            count(Json::Float(below)),
            Some(i128::MAX - (1_i128 << 74) + 1)
        );
        assert_eq!(count(Json::Float(-(2f64.powi(127)))), Some(i128::MIN));
    }

    #[test]
    fn a_count_past_an_i128_reads_as_its_end_as_text_and_as_a_float() {
        assert_eq!(count(Json::Str(PAST_I128.to_string())), Some(i128::MAX));
        assert_eq!(count(Json::Str(format!("-{PAST_I128}1"))), Some(i128::MIN));
        assert_eq!(
            count(Json::Str(format!("1{}", "0".repeat(4299)))),
            Some(i128::MAX)
        );
        assert_eq!(count(Json::Float(2f64.powi(127))), Some(i128::MAX));
        assert_eq!(count(Json::Float(1e100)), Some(i128::MAX));
        assert_eq!(count(Json::Float(-1e100)), Some(i128::MIN));
        assert_eq!(count(Json::Float(f64::MAX)), Some(i128::MAX));
    }

    #[test]
    fn a_count_int_refuses_is_none() {
        assert_eq!(count(Json::Str("4.0".to_string())), None);
        assert_eq!(count(Json::Str("1__0".to_string())), None);
        // Python's limit of 4,300 digits on text.
        assert_eq!(count(Json::Str(format!("1{}", "0".repeat(4300)))), None);
        assert_eq!(count(Json::Float(f64::NAN)), None);
        assert_eq!(count(Json::Float(f64::INFINITY)), None);
        assert_eq!(count(Json::Array(vec![Json::Int(1)])), None);
    }

    #[test]
    fn a_false_count_is_zero() {
        assert_eq!(int_or_zero(None), Some(0));
        assert_eq!(count(Json::Null), Some(0));
        assert_eq!(count(Json::Str(String::new())), Some(0));
        assert_eq!(count(Json::Float(0.0)), Some(0));
        assert_eq!(count(Json::Bool(true)), Some(1));
    }
}
