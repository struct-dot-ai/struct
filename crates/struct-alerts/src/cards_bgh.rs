//! Family B chooses between two cards:
//! the breadth card for a threshold with `minShareOfGroups` (one firing's share of groups), else
//! the several-groups card ([`crate::rollup`], one card for the monitor's groups). G's card is the
//! legs card and H's the heads-up card ([`crate::families::FamilyCard`]).
//!
//! The choice is [`b_card`]; a caller asks the chosen card's own module for its evidence, chart and
//! view. The supports check, the replies and whether "worse" applies are answered here, as Python's
//! B card answers them.

use chrono::{DateTime, Utc};
use struct_ql::json::Json;
use struct_ql::parser::Parser;

use crate::breadth;
use crate::family::Family;
use crate::render::CardView;
use crate::rollup::{self, RollupMonitor};

/// Which of family B's cards a firing gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BCard {
    /// `BREADTH_CARD`: the share of the monitor's groups past the line, for one firing.
    Breadth,
    /// `SEVERAL_GROUPS_CARD`: one card for every group of the monitor that crossed its line.
    SeveralGroups,
}

/// `_SeveralThings._card`: the breadth card for the family's detail `breadth`, else the
/// several-groups card.
pub fn b_card(family: &Family) -> BCard {
    if family.detail == "breadth" {
        BCard::Breadth
    } else {
        BCard::SeveralGroups
    }
}

/// `B_CARD.supports`: whether the firing can be the chosen card ([`b_card`]): for breadth, a
/// condition that decodes in `aggregate` mode with a threshold that has `minShareOfGroups`; for
/// several groups, [`rollup::several_groups_supports`]. `None` where the monitor's document or
/// family can't be told.
pub fn b_supports(monitor: &RollupMonitor, family: &Family, parser: &dyn Parser) -> Option<bool> {
    match b_card(family) {
        BCard::Breadth => breadth::breadth_supports(&monitor.source, parser),
        BCard::SeveralGroups => rollup::several_groups_supports(monitor, parser),
    }
}

/// `B_CARD.reminder`: the breadth card's reminder when the evidence's `kind` is `breadth`, else
/// the several-groups card's. Both read `⏰ Still firing after 47 min · <sentence>`. `None` for
/// evidence that isn't an object, where Python raises, and where the time between the view's start
/// and `now` can't be written.
pub fn b_reminder(view: &CardView, evidence: &Json, now: DateTime<Utc>) -> Option<String> {
    if is_breadth(evidence)? {
        breadth::breadth_reminder(view, now)
    } else {
        rollup::several_groups_reminder(view, now)
    }
}

/// `B_CARD.mute_ended`: the breadth card's "mute ended" reply when the evidence's `kind` is
/// `breadth`, else the several-groups card's; both read `🔔 Mute ended, still firing: <sentence> ·
/// <now>`. `None` for evidence that isn't an object, where Python raises.
pub fn b_mute_ended(view: &CardView, evidence: &Json, now: DateTime<Utc>) -> Option<String> {
    Some(if is_breadth(evidence)? {
        breadth::breadth_mute_ended(view, now)
    } else {
        rollup::several_groups_mute_ended(view, now)
    })
}

/// `B_CARD.worse`: whether the "worse" reply applies to the chosen card: never for breadth,
/// always for several groups.
pub fn b_worse(family: &Family) -> bool {
    match b_card(family) {
        BCard::Breadth => breadth::breadth_worse(),
        BCard::SeveralGroups => rollup::SEVERAL_GROUPS_WORSE,
    }
}

/// `evidence.get("kind") == "breadth"`; `None` for evidence that isn't an object.
fn is_breadth(evidence: &Json) -> Option<bool> {
    let fields = evidence.as_object()?;
    let kind = fields
        .iter()
        .find(|(key, _)| key == "kind")
        .map(|(_, value)| value);
    Some(matches!(kind, Some(Json::Str(kind)) if kind == "breadth"))
}
