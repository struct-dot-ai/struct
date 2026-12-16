//! One builder for every small line on a card.
//!
//! Slack wraps by the reader's width, which Struct can't control, so each line is budgeted for
//! about 60 visible characters. A line is built from parts ranked by importance, and the least
//! important parts (the highest ranks) are dropped until it fits, so no line needs a shorter
//! wording of its own. Parts keep their given order; only the dropping follows rank. A part's
//! visible length can differ from its text: a Slack date token reads as `3:15 PM`.

/// The visible characters a line is built to fit.
pub const BUDGET: usize = 60;

/// What joins a line's parts.
pub const SEPARATOR: &str = " \u{b7} ";

/// One part of a line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub text: String,
    /// 0 is never dropped; higher ranks go first.
    pub rank: u32,
    /// What a reader sees, when it differs from `text`.
    pub visible: Option<String>,
}

impl Part {
    /// A part whose reader sees its text.
    pub fn new(text: impl Into<String>, rank: u32) -> Part {
        Part {
            text: text.into(),
            rank,
            visible: None,
        }
    }

    /// A part whose reader sees `visible` instead of its text.
    pub fn shown_as(text: impl Into<String>, rank: u32, visible: impl Into<String>) -> Part {
        Part {
            text: text.into(),
            rank,
            visible: Some(visible.into()),
        }
    }

    /// The characters a reader sees.
    pub fn width(&self) -> usize {
        self.visible.as_ref().unwrap_or(&self.text).chars().count()
    }
}

/// The parts that fit `budget`, joined with [`SEPARATOR`]; parts of rank 0 stay even past it.
/// Missing parts and parts with no text are left out first.
///
/// The part dropped next has the highest rank, and of those the latest place. As in Python, a
/// part's place is where the first part equal to it stands, and dropping it removes that first
/// equal part.
pub fn build_line(parts: &[Option<Part>], budget: usize) -> String {
    let mut kept: Vec<&Part> = parts
        .iter()
        .flatten()
        .filter(|part| !part.text.is_empty())
        .collect();
    while width(&kept) > budget {
        let mut worst: Option<(u32, usize, &Part)> = None;
        for part in kept.iter().copied().filter(|part| part.rank > 0) {
            let place = first_place(&kept, part);
            if worst.is_none_or(|(rank, at, _)| (part.rank, place) > (rank, at)) {
                worst = Some((part.rank, place, part));
            }
        }
        let Some((_, place, _)) = worst else {
            break;
        };
        kept.remove(place);
    }
    let texts: Vec<&str> = kept.iter().map(|part| part.text.as_str()).collect();
    texts.join(SEPARATOR)
}

// Cannot overflow: the parts are distinct texts in memory, so their widths and the separators'
// add up to far less than usize::MAX.
#[allow(clippy::arithmetic_side_effects)]
fn width(parts: &[&Part]) -> usize {
    let gaps = parts.len().saturating_sub(1) * SEPARATOR.chars().count();
    parts.iter().map(|part| part.width()).sum::<usize>() + gaps
}

/// Where the first part equal to `part` stands, as Python's `list.index` finds it.
fn first_place(parts: &[&Part], part: &Part) -> usize {
    parts
        .iter()
        .position(|other| *other == part)
        .unwrap_or_default()
}
