//! Which families have their own card and how each card stores its initial family.
//!
//! The shared card code asks a family's card for its evidence (read once, when the card is first
//! posted, and kept on the card), its chart, its view (the sentence, the small line, blocks under
//! the chart), its reminder and "mute ended" replies, and whether "worse" applies. Reading evidence
//! stays with the caller; the words of each card are its own module's: [`crate::cards_bgh`] for B,
//! [`crate::rollup`] for H. A family without an entry keeps the plain message.

use struct_ql::json::{object, Json};

use crate::family::Family;
use crate::py;

/// A family's registered card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FamilyCard {
    /// B: the breadth card or the several-groups card ([`crate::cards_bgh::b_card`]).
    SeveralThings,
    /// C: "unusual for this time".
    Unusual,
    /// D: "heading for a line".
    Projection,
    /// E: "went quiet".
    Quiet,
    /// F: "it happened", rows.
    Rows,
    /// G: several signals at once (`all`, `any`, an SLO's burn), the legs card.
    Legs,
    /// H: deprecated models as rows, the heads-up card ([`crate::rollup::heads_up_view`]).
    HeadsUp,
}

/// `family_card`: the registered card for the family's letter, B to H; `None` for no family and
/// for another letter (the A card, or the plain message). Whether the family says its card exists
/// is not read.
pub fn family_card(family: Option<&Family>) -> Option<FamilyCard> {
    match family?.letter.as_str() {
        "B" => Some(FamilyCard::SeveralThings),
        "C" => Some(FamilyCard::Unusual),
        "D" => Some(FamilyCard::Projection),
        "E" => Some(FamilyCard::Quiet),
        "F" => Some(FamilyCard::Rows),
        "G" => Some(FamilyCard::Legs),
        "H" => Some(FamilyCard::HeadsUp),
        _ => None,
    }
}

/// `stored_family`: the family a card was opened as, from its state's `family` (an object whose
/// `letter` is text; its `detail` as Python's `str` writes it, empty text for a value Python reads
/// as false), with its card; `Some(None)` for none, as for an A card stored before families were.
/// `state` is the card's state, `null` for none. `None` for a state that is neither an object nor
/// a value Python reads as false, where Python raises.
pub fn stored_family(state: &Json) -> Option<Option<Family>> {
    let raw = match state {
        Json::Object(fields) => field(fields, "family"),
        other if !other.truthy() => None,
        _ => return None,
    };
    let Some(Json::Object(raw)) = raw else {
        return Some(None);
    };
    let Some(Json::Str(letter)) = field(raw, "letter") else {
        return Some(None);
    };
    let detail = match field(raw, "detail") {
        Some(detail) if detail.truthy() => py::str_of(detail),
        _ => String::new(),
    };
    Some(Some(Family::new(letter, &detail, true)))
}

/// `family_json`: the family as a card's state stores it, `{"letter", "detail"}`.
pub fn family_json(family: &Family) -> Json {
    object(vec![
        ("letter", Json::Str(family.letter.clone())),
        ("detail", Json::Str(family.detail.clone())),
    ])
}

/// `mapping.get(key)`: the first field named `key`.
fn field<'a>(fields: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    fields
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}
