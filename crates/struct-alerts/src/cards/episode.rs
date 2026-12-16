//! A roll-up episode keeps one card per monitor and channel. [`super::step`] processes
//! one answer at a time. In addition to the standard card actions, it reads firings
//! and per-group series and reports joins through AppEvent.
//!
//! An episode lives on its anchor, the firing that opened its card: the card's state
//! (`slack_cards.<channel>` on the anchor) holds the standard card's keys and `anchor`,
//! `members` (the ids of the firings on the card), `closed_at` once the last of them closed, and
//! the members as last read in `evidence`. A member's own state is `{ts, channel_id, anchor,
//! posted_at}`. The card reads as A while one group fires, and as B (several groups, saved once
//! as its `family`) from the second; a deprecated-models card is H from its first post.
//!
//! # The state machine
//!
//! | State | Action asked | Answers and what follows |
//! |---|---|---|
//! | Finding the anchor | [`Action::Firing`] | A member's delivery reads its anchor (`get_by_id`). `Firing(Some)`: Leasing the anchor. `Firing(None)`, the anchor's row gone: a close ends; anything else clears the member's state (a single write) and Opening or joining, as if it had none. |
//! | Leasing the anchor | [`Action::Claim`] on the anchor | `Claimed`: Updating. `Busy`: a delivery ends [`Outcome::Busy`], a check ends quietly. A close waits [`super::CLOSE_WAIT_SECONDS`]. |
//! | Opening or joining | [`Action::OpenFirings`], then [`Action::Claim`] on the earliest open firing for [`ELECTION_WAIT_SECONDS`], then [`Action::OpenFirings`] again | The earliest open firing's lease elects who opens: every dispatch of one check agrees on it. Unreadable before the lease: [`Outcome::Busy`]; held: `Busy`. Under it, a firing that has a card already ends; a firing whose groups have no open card opens one (the standard card's open, then `anchor` and `members` saved); one with an open card joins it, leasing its anchor too unless the anchor is the elected firing. |
//! | Joining | [`Action::AppEvent`] `accepted`, a critical [`Action::Save`] of `members` on the anchor, a single [`Action::Save`] of the member's state on its own row, [`Action::Firing`] (the anchor again), Updating, then [`Action::AppEvent`] `edited` | A card that closed meanwhile isn't joined: the operation ends [`Outcome::Busy`] (retried, it opens a new one). A failure emits `failed` and fails the operation. |
//! | Updating | [`Action::Firings`] (the members), then the standard card's Refreshing or Closing | The members are listed as last read (`evidence`), more than [`MAX_MEMBER_IDS`] compacted, the family made B at the second. All closed: the card closes (left as it read when its monitor closed one), `closed_at` saved. Otherwise a repeat posts the episode's reminder when due (at most [`super::REMINDER_CAP`], none while muted or as a mute ends), and the standard card's refresh edits the card, its chart redrawn when a group joined or left. The anchor is read again and the members saved in its evidence. |
//!
//! Every lease taken is released (`{"lease": null}` on its firing), also when the operation fails
//! or ends busy; a nested lease first. A check ([`super::CardEvent::Refresh`]) never fails once it
//! read its card's state.

use std::cmp::Reverse;

use chrono::{DateTime, Utc};
use struct_ql::json::{object, Json};

use super::{
    close, evidence_of, field, int_or_zero, mapping_or_empty, merged, mute_of, muted, open, raises,
    refresh_card, resolved_reason, rollup_monitor, seconds_between, stored_card, ts_of, view,
    Action, Card, CardEvent, CardFiring, CardMonitor, Dispatch, EvidenceRead, Facts, Flow, Outcome,
    Run, Stop, Thread, CLOSED_WITH_MONITOR, CLOSE_WAIT_SECONDS, REMINDER_CAP,
};
use crate::cards_bgh::{self, BCard};
use crate::families::{self, FamilyCard};
use crate::family::Family;
use crate::rollup::{self, MemberFiring};
use crate::{format, render, shared};

/// How long a firing waits for the election's lease before its delivery is retried (Python's
/// `ELECTION_WAIT_SECONDS`).
pub const ELECTION_WAIT_SECONDS: f64 = 20.0;
/// The firing ids an episode keeps per channel: the anchor, every open one, then the newest
/// closed ones (Python's `MAX_MEMBER_IDS`).
pub const MAX_MEMBER_IDS: usize = 50;
/// The AppEvent a group joining an open card emits: `accepted`, then `edited` or `failed`.
pub const JOIN_EVENT: &str = "monitors.standard_card_group_join";

/// A firing as a read of the store gives it to an episode, with what the model catalog says of
/// the model it calls (Python's `enrich_deprecation_info` of it; empty when it says nothing, as
/// for every monitor but the deprecated-models one).
#[derive(Clone, Debug, PartialEq)]
pub struct StoredFiring {
    pub firing: CardFiring,
    pub deprecation: Vec<(String, String)>,
}

/// `rollup.send`: a delivery to the receiver `channel` of a monitor whose cards roll up.
pub(super) fn send(
    run: &mut Run<'_>,
    channel: &str,
    destination: &str,
    action: Dispatch,
    interval: Option<i64>,
) -> Flow<Outcome> {
    let facts = run.facts;
    let closing = action == Dispatch::Resolved;
    let dispatched = dispatched(facts);
    let Some(state) = raises(super::card_state(&facts.firing.evaluation_details, channel))? else {
        if closing {
            return Ok(Outcome::Done);
        }
        return open_or_join(run, &dispatched, channel, destination);
    };
    let Some(anchor) = anchor_ctx(run, &dispatched, &state)? else {
        // The anchor's row is gone: a close has nothing to edit; an open firing starts over.
        if closing {
            return Ok(Outcome::Done);
        }
        let cleared = object(vec![
            ("ts", Json::Null),
            ("anchor", Json::Null),
            ("channel_id", Json::Null),
        ]);
        write(run, &facts.firing.id, channel, cleared, None)?;
        let fresh = read_firing(run, &facts.firing.id)?.unwrap_or(dispatched);
        return open_or_join(run, &fresh, channel, destination);
    };
    let wait = if closing { CLOSE_WAIT_SECONDS } else { 0.0 };
    let Some(fresh) = claim(run, &anchor, channel, wait)? else {
        return Ok(Outcome::Busy);
    };
    let anchor_facts = facts_of(facts, &fresh);
    let card = card_of(run, &anchor_facts, channel);
    run.leased(&card, |run| {
        if let Some(anchor_state) =
            raises(super::card_state(&fresh.firing.evaluation_details, channel))?
        {
            update(run, &card, anchor_state, Some(action), interval, false)?;
        }
        Ok(Outcome::Done)
    })
}

/// `rollup.refresh`: a check whose repeat interval held the reminder back edits the episode's card.
/// What fails once the card's state is read ends it quietly.
pub(super) fn refresh(run: &mut Run<'_>, channel: &str) -> Flow<Outcome> {
    let facts = run.facts;
    let Some(state) = raises(super::card_state(&facts.firing.evaluation_details, channel))? else {
        return Ok(Outcome::Done);
    };
    let held = (|| {
        let Some(anchor) = anchor_ctx(run, &dispatched(facts), &state)? else {
            return Ok(Outcome::Done);
        };
        let Some(fresh) = claim(run, &anchor, channel, 0.0)? else {
            return Ok(Outcome::Done);
        };
        let anchor_facts = facts_of(facts, &fresh);
        let card = card_of(run, &anchor_facts, channel);
        run.leased(&card, |run| {
            if let Some(anchor_state) =
                raises(super::card_state(&fresh.firing.evaluation_details, channel))?
            {
                update(run, &card, anchor_state, None, None, false)?;
            }
            Ok(Outcome::Done)
        })
    })();
    match held {
        Err(Stop::Raise) => Ok(Outcome::Done),
        other => other,
    }
}

/// The dispatched firing, with the catalog's word on it from the host's facts.
fn dispatched(facts: &Facts) -> StoredFiring {
    StoredFiring {
        firing: facts.firing.clone(),
        deprecation: facts.deprecation.clone(),
    }
}

/// The facts as a card on `firing` reads them: Python hands the card a context whose firing is
/// the anchor, and its catalog's word is the anchor's.
fn facts_of(facts: &Facts, firing: &StoredFiring) -> Facts {
    Facts {
        firing: firing.firing.clone(),
        deprecation: firing.deprecation.clone(),
        ..facts.clone()
    }
}

/// The card `facts` (a card's own, [`facts_of`]) describe, for `channel`.
fn card_of<'c>(run: &Run<'c>, facts: &'c Facts, channel: &'c str) -> Card<'c> {
    Card {
        facts,
        firing: &facts.firing,
        channel,
        now: run.now,
        ctx: run.ctx,
    }
}

/// `_lease`'s claim on `firing`'s row: the firing as stored now, or `None` while someone else
/// holds the card.
fn claim(
    run: &mut Run<'_>,
    firing: &StoredFiring,
    channel: &str,
    wait_seconds: f64,
) -> Flow<Option<StoredFiring>> {
    let action = Action::Claim {
        firing_id: firing.firing.id.clone(),
        key: channel.to_string(),
        wait_seconds,
    };
    match run.ask(action)? {
        CardEvent::Claimed(fresh) => Ok(Some(StoredFiring {
            firing: fresh.clone(),
            deprecation: firing.deprecation.clone(),
        })),
        CardEvent::Busy => Ok(None),
        CardEvent::Failed => Err(Stop::Raise),
        _ => Err(Stop::Wrong),
    }
}

/// `get_by_id`: the firing, or `None` when its row is gone; a failed read raises.
fn read_firing(run: &mut Run<'_>, firing_id: &str) -> Flow<Option<StoredFiring>> {
    let action = Action::Firing {
        firing_id: firing_id.to_string(),
    };
    match run.ask(action)? {
        CardEvent::Firing(found) => Ok(found.clone()),
        CardEvent::Failed => Err(Stop::Raise),
        _ => Err(Stop::Wrong),
    }
}

/// `get_active_firings`: the monitor's open firings; `None` when the read failed.
fn read_open(run: &mut Run<'_>) -> Flow<Option<Vec<StoredFiring>>> {
    match run.ask(Action::OpenFirings)? {
        CardEvent::Firings(found) => Ok(Some(found.clone())),
        CardEvent::Failed => Ok(None),
        _ => Err(Stop::Wrong),
    }
}

/// A write to `firing_id`'s state the roll-up makes itself, not through `_save`: tried once, and
/// its failure raises.
fn write(
    run: &mut Run<'_>,
    firing_id: &str,
    channel: &str,
    patch: Json,
    thread_ts: Option<&str>,
) -> Flow<()> {
    let action = Action::Save {
        firing_id: firing_id.to_string(),
        key: channel.to_string(),
        patch,
        thread_ts: thread_ts.map(str::to_string),
        critical: true,
        attempt: 1,
    };
    match run.ask(action)? {
        CardEvent::Done => Ok(()),
        CardEvent::Failed => Err(Stop::Raise),
        _ => Err(Stop::Wrong),
    }
}

/// `_anchor_ctx`: the firing whose card `firing`'s state points at: itself, or its anchor as read
/// now; `None` when the anchor's row is gone.
fn anchor_ctx(
    run: &mut Run<'_>,
    firing: &StoredFiring,
    state: &Json,
) -> Flow<Option<StoredFiring>> {
    let anchor_id = anchor_of(&firing.firing.id, state);
    if anchor_id == firing.firing.id {
        return Ok(Some(firing.clone()));
    }
    read_firing(run, &anchor_id)
}

/// `anchor_of`: the state's `anchor` when it is text that isn't empty, else the firing's own id.
pub fn anchor_of(firing_id: &str, state: &Json) -> String {
    match state.get("anchor") {
        Some(Json::Str(anchor)) if !anchor.is_empty() => anchor.clone(),
        _ => firing_id.to_string(),
    }
}

/// `member_ids`: the anchor and every firing that joined its card in `channel`, in the order they
/// joined (the anchor's `members`, text only, each once). `None` for details that are neither an
/// object nor empty, where Python raises.
pub fn member_ids(anchor: &CardFiring, channel: &str) -> Option<Vec<String>> {
    let mut ids = vec![anchor.id.clone()];
    let details = mapping_or_empty(&anchor.evaluation_details)?;
    let members = match field(details, "slack_cards") {
        Some(Json::Object(cards)) => match field(cards, channel) {
            Some(Json::Object(state)) => field(state, "members"),
            _ => None,
        },
        _ => None,
    };
    if let Some(Json::Array(members)) = members {
        for member in members {
            if let Json::Str(id) = member {
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
        }
    }
    Some(ids)
}

/// `_compacted`: the member ids to keep when there are more than [`MAX_MEMBER_IDS`]: the anchor,
/// every open firing, then the closed ones that closed last (the earlier listed first where two
/// closed at once), in their order; `None` when nothing needs dropping.
pub fn compacted(anchor_id: &str, firings: &[CardFiring]) -> Option<Vec<String>> {
    if firings.len() <= MAX_MEMBER_IDS {
        return None;
    }
    let open: Vec<&str> = firings
        .iter()
        .filter(|firing| firing.ended_at.is_none() && firing.id != anchor_id)
        .map(|firing| firing.id.as_str())
        .collect();
    let mut closed: Vec<&CardFiring> = firings
        .iter()
        .filter(|firing| firing.ended_at.is_some() && firing.id != anchor_id)
        .collect();
    // Python's `sorted(..., reverse=True)` keeps two equal keys in their order, as a stable sort
    // on the reversed key does.
    closed.sort_by_key(|firing| Reverse(firing.ended_at.unwrap_or(firing.started_at)));
    let room = MAX_MEMBER_IDS.saturating_sub(1).saturating_sub(open.len());
    let mut keep: Vec<&str> = vec![anchor_id];
    keep.extend(open);
    keep.extend(closed.iter().take(room).map(|firing| firing.id.as_str()));
    Some(
        firings
            .iter()
            .filter(|firing| keep.contains(&firing.id.as_str()))
            .map(|firing| firing.id.clone())
            .collect(),
    )
}

/// `_open_episode`: the anchor id of the open card `firing` is on in `channel`, if any. `None`
/// (the outer one) for details that are neither an object nor empty.
pub fn open_episode(firing: &CardFiring, channel: &str) -> Option<Option<String>> {
    let Some(state) = super::card_state(&firing.evaluation_details, channel)? else {
        return Some(None);
    };
    if state.get("closed_at").is_some_and(Json::truthy) {
        return Some(None);
    }
    Some(Some(anchor_of(&firing.id, &state)))
}

/// `readers.check_time`: the time of the latest check a card about `firing` can state: its close
/// (`ended_at`), else the later of its facts' `as_of` and the monitor's `last_evaluated_at`.
/// `None` (the outer one) for details that are neither an object nor empty, and for an `as_of`
/// with an offset outside the years 1 to 9999, where Python raises.
pub fn check_time(firing: &CardFiring, monitor: &CardMonitor) -> Option<Option<DateTime<Utc>>> {
    if let Some(ended) = firing.ended_at {
        return Some(Some(ended));
    }
    let details = mapping_or_empty(&firing.evaluation_details)?;
    let as_of = match field(details, "facts") {
        Some(Json::Object(facts)) => {
            shared::parse_time(field(facts, "as_of").unwrap_or(&Json::Null))?
        }
        _ => None,
    };
    Some(as_of.into_iter().chain(monitor.last_evaluated_at).max())
}

/// `readers.episode_check_time`: [`check_time`] for a card holding several firings whose anchor
/// is `firing`: while any member is open, the later of the anchor's and the monitor's last check;
/// once all are closed, the latest close (the anchor's check time when none reads as a time).
/// `None` (the outer one) where [`check_time`] is, and for a member's `ended_at` with an offset
/// outside the years 1 to 9999.
pub fn episode_check_time(
    firing: &CardFiring,
    monitor: &CardMonitor,
    members: &[Json],
) -> Option<Option<DateTime<Utc>>> {
    let rows: Vec<&[(String, Json)]> = members.iter().filter_map(Json::as_object).collect();
    if rows.is_empty() {
        return check_time(firing, monitor);
    }
    if rows
        .iter()
        .any(|row| matches!(field(row, "ended_at"), None | Some(Json::Null)))
    {
        let own = check_time(firing, monitor)?;
        return Some(own.into_iter().chain(monitor.last_evaluated_at).max());
    }
    let mut closed = Vec::new();
    for row in &rows {
        if let Some(ended) = shared::parse_time(field(row, "ended_at").unwrap_or(&Json::Null))? {
            closed.push(ended);
        }
    }
    match closed.into_iter().max() {
        Some(latest) => Some(Some(latest)),
        None => check_time(firing, monitor),
    }
}

/// A firing as the roll-up's words read a member.
fn member_firing(stored: &StoredFiring) -> MemberFiring {
    let firing = &stored.firing;
    MemberFiring {
        id: firing.id.clone(),
        state: firing.state.clone(),
        started_at: firing.started_at,
        ended_at: firing.ended_at,
        query_value: firing.query_value,
        evaluation_details: firing.evaluation_details.clone(),
        group_dimensions: firing.group.clone(),
        deprecation: stored.deprecation.clone(),
    }
}

/// The card's firing, as a member.
fn card_member(card: &Card<'_>) -> StoredFiring {
    StoredFiring {
        firing: card.firing.clone(),
        deprecation: card.facts.deprecation.clone(),
    }
}

/// `load_members`: the anchor as stored now and every firing that joined its card, in the order
/// they joined; a member whose row is gone is left out, and a failed read raises.
fn load_members(
    run: &mut Run<'_>,
    anchor: &StoredFiring,
    channel: &str,
) -> Flow<Vec<StoredFiring>> {
    let ids = raises(member_ids(&anchor.firing, channel))?;
    let others: Vec<String> = ids
        .into_iter()
        .filter(|id| *id != anchor.firing.id)
        .collect();
    let mut out = vec![anchor.clone()];
    if others.is_empty() {
        return Ok(out);
    }
    let loaded = match run.ask(Action::Firings {
        ids: others.clone(),
    })? {
        CardEvent::Firings(found) => found,
        CardEvent::Failed => return Err(Stop::Raise),
        _ => return Err(Stop::Wrong),
    };
    for id in &others {
        // A dict of the rows read: the last of two with one id wins.
        if let Some(found) = loaded.iter().rev().find(|stored| stored.firing.id == *id) {
            out.push(found.clone());
        }
    }
    Ok(out)
}

/// The members' stored spans, as the card's evidence keeps them.
fn spans_json(spans: &[rollup::StoredSpan]) -> Json {
    Json::Array(
        spans
            .iter()
            .map(|(start, end)| {
                Json::Array(vec![
                    Json::Str(start.clone()),
                    end.clone().map_or(Json::Null, Json::Str),
                ])
            })
            .collect(),
    )
}

/// `_update`: the episode's card for one member's check, recovery, reminder or join; it closes
/// with its last firing. `action` is the delivery's (none for a check or a join).
fn update(
    run: &mut Run<'_>,
    card: &Card<'_>,
    stored: Json,
    action: Option<Dispatch>,
    interval: Option<i64>,
    force_chart: bool,
) -> Flow<()> {
    if stored.get("closed_at").is_some_and(Json::truthy) {
        return Ok(()); // the episode is over; its card reads as it last did
    }
    let now = card.now;
    let firings = load_members(run, &card_member(card), card.channel)?;
    let monitor = rollup_monitor(&card.facts.monitor);
    let rows: Vec<MemberFiring> = firings.iter().map(member_firing).collect();
    let (members, spans) = raises(rollup::display_members(&monitor, &rows, card.parser()))?;
    let spans = spans_json(&spans);
    let previous = evidence_of(Some(&stored));
    let stored_peak = match previous.get("peak_groups") {
        Some(Json::Int(peak)) => *peak,
        Some(Json::Bool(peak)) => i128::from(*peak),
        _ => 0,
    };
    let together = raises(rollup::spans(
        &object(vec![("spans", spans.clone())]),
        &members,
    ))?;
    let together = i128::try_from(rollup::peak_together(&together, now)).unwrap_or(i128::MAX);
    let peak = stored_peak.max(together);
    let listed = object(vec![
        ("members", Json::Array(members.clone())),
        ("spans", spans.clone()),
        ("peak_groups", Json::Int(peak)),
    ]);
    let evidence = merged(&previous, &listed);
    let mut state = merged(&stored, &object(vec![("evidence", evidence.clone())]));
    let cards: Vec<CardFiring> = firings.iter().map(|each| each.firing.clone()).collect();
    if let Some(kept) = compacted(&card.firing.id, &cards) {
        let kept = Json::Array(kept.into_iter().map(Json::Str).collect());
        run.save(card, object(vec![("members", kept)]), None, false)?;
    }
    if firings.len() >= 2 && raises(families::stored_family(&state))?.is_none() {
        // The second group joined: the A card becomes B and stays B until the episode ends.
        let family = families::family_json(&rollup::several_groups());
        state = merged(&state, &object(vec![("family", family.clone())]));
        run.save(card, object(vec![("family", family)]), None, true)?;
    }
    if firings.iter().all(|each| each.firing.ended_at.is_some()) {
        let mut with_monitor = false;
        for each in &firings {
            let reason = raises(resolved_reason(&each.firing.evaluation_details))?;
            if reason.is_some_and(|reason| CLOSED_WITH_MONITOR.contains(&reason)) {
                with_monitor = true;
                break;
            }
        }
        let closed_at = Json::Str(shared::iso(now));
        if with_monitor {
            // Closed with the monitor: no edit (AGENT-NOTIFY-11).
            let patch = object(vec![("closed_at", closed_at), ("evidence", evidence)]);
            run.save(card, patch, None, false)?;
            return Ok(());
        }
        close(run, card, state)?;
        run.save(card, object(vec![("closed_at", closed_at)]), None, false)?;
        return Ok(());
    }
    let (until, recovers) = mute_of(Some(&state));
    // A timed mute that ended has its "mute ended" reply notify instead.
    let mute_ending = until.is_some_and(|until| !recovers && now >= until);
    if action == Some(Dispatch::Repeat) && !muted(Some(&state), now) && !mute_ending {
        let count = raises(int_or_zero(state.get("reminders")))?;
        // `readers.parse`, which raises for a time with an offset outside the years 1 to 9999.
        let stored = |key: &str| raises(shared::parse_time(state.get(key).unwrap_or(&Json::Null)));
        let last = match stored("reminded_at")? {
            Some(reminded) => Some(reminded),
            None => stored("posted_at")?,
        };
        let due = match last {
            None => true,
            Some(last) => raises(seconds_between(now, last))? >= reminder_spacing(interval),
        };
        if count < REMINDER_CAP && due {
            state = post_reminder(run, card, state, count)?;
        }
    }
    if action == Some(Dispatch::Resolved) || force_chart {
        // A group joined or left the card: its chart is redrawn now.
        state = merged(&state, &object(vec![("chart_at", Json::Null)]));
    }
    refresh_card(run, card, state, false)?;
    let reread = read_firing(run, &card.firing.id)?;
    let saved = match &reread {
        Some(found) => raises(super::card_state(
            &found.firing.evaluation_details,
            card.channel,
        ))?,
        None => None,
    };
    let last = merged(&evidence_of(saved.as_ref()), &listed);
    run.save(card, object(vec![("evidence", last)]), None, false)?;
    Ok(())
}

/// How long after the last reminder (or the post) the next is due: 95% of the receiver's repeat
/// interval, at least a minute's.
fn reminder_spacing(interval: Option<i64>) -> f64 {
    let seconds = interval.unwrap_or(0).max(60);
    #[allow(clippy::cast_precision_loss)] // Python's int times a float rounds the same way
    let seconds = seconds as f64;
    seconds * 0.95
}

/// `_post_reminder`: the card's reminder, recorded at once (a critical save) before the card is
/// edited, so a failed edit and its retry can't post it again or run past the cap.
fn post_reminder(run: &mut Run<'_>, card: &Card<'_>, state: Json, count: i128) -> Flow<Json> {
    let now = card.now;
    let view = raises(view::card_view(card, Some(&state), false, None, None, None))?;
    let own = raises(stored_card(&state))?;
    let own_text = match &own {
        Some((_, kind)) => raises(view::own_reminder(
            *kind,
            &render::live(&view),
            &evidence_of(Some(&state)),
            now,
        ))?,
        None => None,
    };
    let text = match own_text.filter(|text| !text.is_empty()) {
        Some(text) => text,
        None => {
            let unit = view.wording.unit.as_deref();
            let peak = match view.peak {
                Some(peak) if Some(peak) != view.current => format!(
                    " \u{b7} peaked at {}",
                    raises(format::with_unit(Some(peak), unit))?
                ),
                _ => String::new(),
            };
            let since = raises(seconds_between(now, view.started_at))?;
            format!(
                "\u{23f0} Still firing after {} \u{b7} now {}{peak}",
                raises(format::duration(since))?,
                raises(format::with_unit(view.current, unit))?
            )
        }
    };
    let destination = super::destination_of(&state, card.channel);
    let ts = ts_of(&state);
    let thread = Thread {
        destination: &destination,
        ts: &ts,
    };
    run.reply(&thread, text, false, Some(card.metadata("firing")))?;
    let marks = object(vec![
        ("reminders", Json::Int(count.saturating_add(1))),
        ("reminded_at", Json::Str(shared::iso(now))),
    ]);
    run.save(card, marks.clone(), None, true)?;
    Ok(merged(&state, &marks))
}

/// How the election's lease ends.
enum Elected {
    /// Nothing more to do: the firing has a card, or opened one.
    Done,
    /// Python's `CardBusy` inside the lease.
    Busy,
    /// The firing joined the card, or found it closed.
    Joined(bool),
}

/// `_open_or_join`: the firing (with no card in `channel`) opens the episode's card, or joins the
/// one open for the monitor's groups. The lease on the monitor's earliest open firing elects who
/// opens, as every dispatch of one check agrees on that row.
fn open_or_join(
    run: &mut Run<'_>,
    own: &StoredFiring,
    channel: &str,
    destination: &str,
) -> Flow<Outcome> {
    let facts = run.facts;
    let Some(open_firings) = read_open(run)? else {
        return Ok(Outcome::Busy);
    };
    let mut lock: Option<&StoredFiring> = None;
    let mut listed = false;
    for each in &open_firings {
        if each.firing.state != "firing" {
            continue;
        }
        let details = raises(mapping_or_empty(&each.firing.evaluation_details))?;
        if field(details, "no_data_alert").is_some_and(Json::truthy) {
            continue;
        }
        listed |= each.firing.id == own.firing.id;
        lock = Some(earlier(lock, each));
    }
    if !listed {
        lock = Some(earlier(lock, own));
    }
    let Some(lock) = lock.cloned() else {
        return Err(Stop::Wrong);
    };
    let Some(locked) = claim(run, &lock, channel, ELECTION_WAIT_SECONDS)? else {
        return Ok(Outcome::Busy);
    };
    let lock_facts = facts_of(facts, &locked);
    let lock_card = card_of(run, &lock_facts, channel);
    let elected = run.leased(&lock_card, |run| {
        let Some(open_now) = read_open(run)? else {
            return Err(Stop::Raise);
        };
        let mine = open_now
            .iter()
            .find(|each| each.firing.id == own.firing.id)
            .cloned()
            .unwrap_or_else(|| own.clone());
        if raises(super::card_state(&mine.firing.evaluation_details, channel))?.is_some() {
            return Ok(Elected::Done); // a retried send that already joined or opened
        }
        let mut anchor_id = None;
        for each in open_now
            .iter()
            .filter(|each| each.firing.id != own.firing.id)
        {
            // The first that is truthy: an empty id (a firing's own, empty) is passed over.
            if let Some(found) = raises(open_episode(&each.firing, channel))? {
                if !found.is_empty() {
                    anchor_id = Some(found);
                    break;
                }
            }
        }
        let Some(anchor_id) = anchor_id else {
            let own_facts = facts_of(facts, &mine);
            let own_card = card_of(run, &own_facts, channel);
            open(run, &own_card, destination)?;
            if let Some(opened) = read_firing(run, &own.firing.id)? {
                if raises(super::card_state(
                    &opened.firing.evaluation_details,
                    channel,
                ))?
                .is_some()
                {
                    let id = Json::Str(own.firing.id.clone());
                    let patch = object(vec![
                        ("anchor", id.clone()),
                        ("members", Json::Array(vec![id])),
                    ]);
                    run.save(&own_card, patch, None, false)?;
                }
            }
            return Ok(Elected::Done);
        };
        if anchor_id == lock.firing.id {
            return Ok(Elected::Joined(join(run, own, &locked, channel)?));
        }
        let Some(anchor) = read_firing(run, &anchor_id)? else {
            return Ok(Elected::Busy);
        };
        let Some(fresh) = claim(run, &anchor, channel, CLOSE_WAIT_SECONDS)? else {
            return Ok(Elected::Busy);
        };
        let anchor_facts = facts_of(facts, &fresh);
        let anchor_card = card_of(run, &anchor_facts, channel);
        let joined = run.leased(&anchor_card, |run| join(run, own, &fresh, channel))?;
        Ok(Elected::Joined(joined))
    })?;
    Ok(match elected {
        Elected::Done | Elected::Joined(true) => Outcome::Done,
        // The episode closed while this firing waited for its card: the dispatch retries the
        // send, which then finds no open card and opens a new one.
        Elected::Busy | Elected::Joined(false) => Outcome::Busy,
    })
}

/// Python's `min` by `(started_at, id)` so far: the first of two equal keys stays.
fn earlier<'f>(so_far: Option<&'f StoredFiring>, next: &'f StoredFiring) -> &'f StoredFiring {
    match so_far {
        Some(first)
            if (first.firing.started_at, &first.firing.id)
                <= (next.firing.started_at, &next.firing.id) =>
        {
            first
        }
        _ => next,
    }
}

/// `_join`: `own` joins the card on `anchor` (as its lease answered it): the anchor lists it, its
/// own state points at the card, then the card is edited to show it. `false` when the card closed
/// before it could join.
fn join(run: &mut Run<'_>, own: &StoredFiring, anchor: &StoredFiring, channel: &str) -> Flow<bool> {
    let Some(state) = raises(super::card_state(
        &anchor.firing.evaluation_details,
        channel,
    ))?
    else {
        return Ok(false);
    };
    if state.get("closed_at").is_some_and(Json::truthy) {
        return Ok(false);
    }
    let monitor_id = run.facts.monitor.id.clone();
    let emit = |run: &mut Run<'_>, stage: &str| {
        run.act(Action::AppEvent {
            name: JOIN_EVENT.to_string(),
            fields: object(vec![
                ("stage", Json::Str(stage.to_string())),
                ("monitor_id", Json::Str(monitor_id.clone())),
                ("anchor_firing_id", Json::Str(anchor.firing.id.clone())),
                ("firing_id", Json::Str(own.firing.id.clone())),
            ]),
        });
    };
    emit(run, "accepted");
    match join_card(run, own, anchor, &state, channel) {
        Ok(()) => {
            emit(run, "edited");
            Ok(true)
        }
        Err(Stop::Raise) => {
            emit(run, "failed");
            Err(Stop::Raise)
        }
        Err(other) => Err(other),
    }
}

/// `state.get("members") or [anchor_id]`, the text ones: a list's text items; Python iterates
/// text by its characters and an object by its keys; `None` for a number or `true`, which it can't
/// iterate.
fn listed_members(state: &Json, anchor_id: &str) -> Option<Vec<String>> {
    Some(
        match state.get("members").filter(|members| members.truthy()) {
            None => vec![anchor_id.to_string()],
            Some(Json::Array(items)) => items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect(),
            Some(Json::Str(text)) => text.chars().map(String::from).collect(),
            Some(Json::Object(fields)) => fields.iter().map(|(key, _)| key.clone()).collect(),
            Some(_) => return None,
        },
    )
}

/// `_join_card`.
fn join_card(
    run: &mut Run<'_>,
    own: &StoredFiring,
    anchor: &StoredFiring,
    state: &Json,
    channel: &str,
) -> Flow<()> {
    let facts = run.facts;
    let ts = ts_of(state);
    let mut members = raises(listed_members(state, &anchor.firing.id))?;
    if !members.contains(&own.firing.id) {
        members.push(own.firing.id.clone());
    }
    let members = Json::Array(members.into_iter().map(Json::Str).collect());
    let anchor_facts = facts_of(facts, anchor);
    let anchor_card = card_of(run, &anchor_facts, channel);
    run.save(
        &anchor_card,
        object(vec![("members", members.clone())]),
        None,
        true,
    )?;
    // The member's own state is written on its own row (`_save` writes the anchor's).
    let pointer = object(vec![
        ("ts", Json::Str(ts.clone())),
        (
            "channel_id",
            state.get("channel_id").cloned().unwrap_or(Json::Null),
        ),
        ("anchor", Json::Str(anchor.firing.id.clone())),
        ("posted_at", Json::Str(shared::iso(run.now))),
    ]);
    write(run, &own.firing.id, channel, pointer, Some(&ts))?;
    let reread = read_firing(run, &anchor.firing.id)?.unwrap_or_else(|| anchor.clone());
    let anchor_state = match raises(super::card_state(
        &reread.firing.evaluation_details,
        channel,
    ))? {
        Some(found) => found,
        None => merged(state, &object(vec![("members", members)])),
    };
    let reread_facts = facts_of(facts, &reread);
    let card = card_of(run, &reread_facts, channel);
    update(run, &card, anchor_state, None, None, true)
}

/// Whether a family's card is one the roll-up's evidence is read for here: B's several groups and
/// H's heads-up.
fn rolled_up(own: FamilyCard, family: &Family) -> bool {
    match own {
        FamilyCard::HeadsUp => true,
        FamilyCard::SeveralThings => matches!(cards_bgh::b_card(family), BCard::SeveralGroups),
        _ => false,
    }
}

/// `_gather`: a family's evidence, read once when its card opens; `{}` when the read raises. The
/// host reads it for every family ([`EvidenceRead::Gather`]) but the roll-up's two, whose
/// `gather` is the card's firing as a member and the series per group read here.
pub(super) fn gather(
    run: &mut Run<'_>,
    card: &Card<'_>,
    family: &Family,
    own: FamilyCard,
) -> Flow<Json> {
    let empty = Json::Object(Vec::new());
    if !rolled_up(own, family) {
        let read = run.ask(Action::Read(EvidenceRead::Gather {
            family: family.clone(),
        }))?;
        return match read {
            CardEvent::Evidence(Some(found @ Json::Object(_))) => Ok(found.clone()),
            CardEvent::Evidence(None) => Ok(empty),
            _ => Err(Stop::Wrong),
        };
    }
    let monitor = rollup_monitor(&card.facts.monitor);
    let member = member_firing(&card_member(card));
    let Some(row) = rollup::member_json(&monitor, &member, card.parser()) else {
        return Ok(empty);
    };
    let members = vec![row];
    let Some(series) = group_series(run, card, &members)? else {
        return Ok(empty);
    };
    Ok(merged(
        &object(vec![("members", Json::Array(members))]),
        &series,
    ))
}

/// `_redraw`: a family's evidence read again for its chart, given the evidence the card holds;
/// `None` when the read raises or runs out of time. The host reads it for every family
/// ([`EvidenceRead::Redraw`]) but the roll-up's two, whose `redraw` is the members the evidence
/// lists (else the card's firing) and the series per group read here.
pub(super) fn redraw(
    run: &mut Run<'_>,
    card: &Card<'_>,
    family: &Family,
    own: FamilyCard,
    evidence: &Json,
) -> Flow<Option<Json>> {
    if !rolled_up(own, family) {
        let read = run.ask(Action::Read(EvidenceRead::Redraw {
            family: family.clone(),
            evidence: evidence.clone(),
        }))?;
        return match read {
            CardEvent::Evidence(Some(fresh @ Json::Object(_))) => Ok(Some(fresh.clone())),
            CardEvent::Evidence(None) => Ok(None),
            _ => Err(Stop::Wrong),
        };
    }
    let monitor = rollup_monitor(&card.facts.monitor);
    let Some(mut members) = rollup::members(evidence) else {
        return Ok(None);
    };
    if members.is_empty() {
        let member = member_firing(&card_member(card));
        let Some(row) = rollup::member_json(&monitor, &member, card.parser()) else {
            return Ok(None);
        };
        members.push(row);
    }
    let Some(series) = group_series(run, card, &members)? else {
        return Ok(None);
    };
    let listed = merged(evidence, &object(vec![("members", Json::Array(members))]));
    Ok(Some(merged(&listed, &series)))
}

/// `series_evidence` for `members`: the series per group, read ending at the episode's latest
/// check; `None` where Python raises (before the read, when the check time can't be told).
fn group_series(run: &mut Run<'_>, card: &Card<'_>, members: &[Json]) -> Flow<Option<Json>> {
    let Some(end) = episode_check_time(card.firing, &card.facts.monitor, members) else {
        return Ok(None);
    };
    let read = match run.ask(Action::Read(EvidenceRead::GroupSeries { end }))? {
        CardEvent::GroupSeries(read) => read.as_ref(),
        CardEvent::TimedOut => return Ok(None),
        _ => return Err(Stop::Wrong),
    };
    let monitor = rollup_monitor(&card.facts.monitor);
    Ok(rollup::series_evidence(&monitor, read, members))
}
