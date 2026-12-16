//! The Block Kit of a standard alert card: the line above the bar, the bar and its colour, and the
//! text for notifications.
//!
//! ```text
//!     Critical · checkout-api 5xx rate                    <- the line above the bar
//!     | 5.8% of checkout-api server spans match `...`     <- the bold sentence: what, and how bad
//!     | since 3:15 PM · limit 5% · last 15 min · 72 of .. <- the small line
//!     | [the presentation's note]
//!     | [chart]
//!     | [Open in Struct] [links] [... Mute: 1 hour, 4 hours, tomorrow 9 AM, until it recovers]
//! ```
//!
//! When the bold sentence is the monitor's title (the fallback sentence), the line above the bar
//! shows only the level, so the title isn't said twice.
//!
//! The bar is a legacy attachment coloured by the monitor's level: red critical, amber warning,
//! blue info. Muted, the small line ends `until 4:45 PM` behind a muted bell, and the buttons are
//! Open in Struct, Unmute and a menu of longer mutes. The sentence names the alert's worst value,
//! so the small line leads with the current value when the card has one (`now 72% · since 4:27 PM
//! · limit 80%`). Recovered, the sentence stays as it last read, the small line reads `recovered
//! 4:28 PM after 1 min · now 54.3% · limit 80%`, and only Open in Struct and the presentation's
//! links are left.
//!
//! A card's buttons carry a value back when clicked: [`ButtonValues`] writes it. The open form,
//! [`FiringButtonValues`], names the firing and the mute chosen; a host that needs more in it (to
//! find the firing among its own) supplies its own.

use chrono::{DateTime, Utc};
use struct_ql::json::Json;

use crate::lines::{self, Part};
use crate::seams::{MetricDisplay, Presentation};
use crate::wording::Wording;
use crate::{format, groups, mrkdwn, py, shared};

/// The bar's colour for each level.
pub const LEVEL_COLOR: [(&str, &str); 3] = [
    ("critical", "#E01E5A"),
    ("warning", "#ECB22E"),
    ("info", "#1D9BD1"),
];
/// The bar's colour for a level it doesn't know.
pub const UNKNOWN_COLOR: &str = "#9AA0A6";
/// Each level as the card names it.
pub const LEVEL_LABEL: [(&str, &str); 3] = [
    ("critical", "Critical"),
    ("warning", "Warning"),
    ("info", "Info"),
];

/// The action of the Open in Struct link button.
pub const OPEN_ACTION_ID: &str = "view_in_struct";
/// The actions of the presentation's link buttons, followed by `0`, `1` or `2`.
pub const LINK_ACTION_PREFIX: &str = "struct_alert_link_";
/// The action of the mute menu.
pub const MUTE_ACTION_ID: &str = "struct_alert_mute";
/// The action of the Unmute button.
pub const UNMUTE_ACTION_ID: &str = "struct_alert_unmute";
/// The actions a card's own handler answers: mute and unmute.
pub const CARD_ACTIONS: [&str; 2] = [MUTE_ACTION_ID, UNMUTE_ACTION_ID];
/// The mutes a card offers, by the choice its value carries.
pub const MUTE_CHOICES: [(&str, &str); 5] = [
    ("1h", "Mute 1 hour"),
    ("4h", "Mute 4 hours"),
    ("tomorrow", "Mute until tomorrow 9 AM"),
    ("recovers", "Mute until it recovers"),
    ("more4h", "Mute 4 more hours"),
];
/// The chart's alternative text unless a card says otherwise.
pub const CHART_ALT: &str = "chart of the monitored value against its limit";

/// The most characters Slack takes in a section's text.
const SECTION_LIMIT: usize = 3000;
/// The muted bell that leads the small line's mute.
const MUTED: &str = "\u{1f515}";
/// The mutes offered while a card isn't muted, and while it is muted until a time.
const UNMUTED_CHOICES: [&str; 4] = ["1h", "4h", "tomorrow", "recovers"];
const MUTED_CHOICES: [&str; 3] = ["more4h", "tomorrow", "recovers"];

/// What a card's buttons carry back when clicked.
pub trait ButtonValues {
    /// The value of the Unmute button (`choice` `None`) or of a mute option (`choice` one of
    /// [`MUTE_CHOICES`]' keys) on the card of the firing `firing_id`.
    fn value(&self, firing_id: &str, choice: Option<&str>) -> String;
}

/// The open form of a button's value: `{"f":"<firing>","m":"<choice>"}`, compact JSON as Python's
/// `json.dumps` writes it, without `m` for no choice or an empty one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FiringButtonValues;

impl ButtonValues for FiringButtonValues {
    fn value(&self, firing_id: &str, choice: Option<&str>) -> String {
        let mut items = vec![("f".to_string(), Json::Str(firing_id.to_string()))];
        if let Some(choice) = choice.filter(|choice| !choice.is_empty()) {
            items.push(("m".to_string(), Json::Str(choice.to_string())));
        }
        py::json_dumps(&Json::Object(items), false, (",", ":"))
    }
}

/// What one card shows: the monitor, the firing's group and words, where the alert stands, and
/// what a family's own card puts in place of the standard card's parts. Every text is as the card
/// writes it: a name raw, and a sentence, note or deprecation line already escaped for Slack.
#[derive(Clone, Debug)]
pub struct CardView {
    pub firing_id: String,
    /// Where Open in Struct goes.
    pub monitor_url: String,
    /// `critical`, `warning`, `info`, or another level, which gets the unknown colour.
    pub level: String,
    /// The monitor's name, raw.
    pub name: String,
    /// The firing's group: each key and value, in the order stored.
    pub group: Vec<(String, Json)>,
    pub wording: Wording,
    pub recovered: bool,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    /// Resolved by a person rather than recovered.
    pub resolved_by_hand: bool,
    /// Closed with no clear value seen: `stopped reporting` (a group expired) or `no data`.
    pub closed_without_clear: Option<String>,
    pub current: Option<f64>,
    pub peak: Option<f64>,
    pub peak_at: Option<DateTime<Utc>>,
    pub mute_until: Option<DateTime<Utc>>,
    pub mute_until_recovers: bool,
    /// A deprecation line, escaped.
    pub deprecation: Option<String>,
    /// The presentation's note: an operator's context or runbook line, escaped.
    pub note: Option<String>,
    /// The presentation's link buttons, as label and address.
    pub links: Vec<(String, String)>,
    pub chart_file_id: Option<String>,
    pub chart_alt: String,
    /// The bar's colour, when a family's card sets its own (grey when it can't tell whether
    /// things are fine).
    pub color: Option<String>,
    /// A family's small line while it fires; the mute is added to it.
    pub small_parts: Option<Vec<Option<Part>>>,
    /// A family's small line once it closed.
    pub closed_parts: Option<Vec<Option<Part>>>,
    /// Blocks under the chart, above the buttons.
    pub after_chart: Vec<Json>,
    /// Whether the card offers mutes (not for a card that closes as soon as it is delivered).
    pub mutable: bool,
    /// How bad the sentence's moment is, higher worse, from a family whose sentence isn't the
    /// facts' value; `None` reads the facts.
    pub rank: Option<f64>,
    /// The sentence the card keeps, as stored, and whether this view set a new one.
    pub hero: Option<Vec<(String, Json)>>,
    pub hero_changed: bool,
    /// The sentence this check's values write, when the card keeps an older, worse one: what a
    /// reminder or a mute-ended reply says now.
    pub live_sentence: Option<String>,
    /// The small line's current value (`now 72%`), when the sentence names another.
    pub now_text: Option<String>,
    /// The monitor's presentation, for a family's card.
    pub presentation: Option<Presentation>,
    /// What a metric catalog says of the metrics the card names, as the host read it. Python's
    /// default reads the providers' catalog; here the host passes what it read, and none is the
    /// default.
    pub metric_display: MetricDisplay,
    /// The value and operands the presentation's slots read, when they aren't the firing's own:
    /// with `presentation_override`, the slots read these even when they are empty.
    pub presentation_current: Option<f64>,
    pub presentation_operands: Option<Vec<(String, f64)>>,
    pub presentation_override: bool,
}

impl CardView {
    /// A view of the fields every card names, the rest as Python defaults them: open, unmuted,
    /// mutable, with no chart, note, links or family parts, and [`CHART_ALT`] for a chart.
    #[allow(clippy::too_many_arguments)] // the eight fields Python's view requires
    pub fn new(
        firing_id: impl Into<String>,
        monitor_url: impl Into<String>,
        level: impl Into<String>,
        name: impl Into<String>,
        group: Vec<(String, Json)>,
        wording: Wording,
        recovered: bool,
        started_at: DateTime<Utc>,
    ) -> CardView {
        CardView {
            firing_id: firing_id.into(),
            monitor_url: monitor_url.into(),
            level: level.into(),
            name: name.into(),
            group,
            wording,
            recovered,
            started_at,
            ended_at: None,
            resolved_by_hand: false,
            closed_without_clear: None,
            current: None,
            peak: None,
            peak_at: None,
            mute_until: None,
            mute_until_recovers: false,
            deprecation: None,
            note: None,
            links: Vec::new(),
            chart_file_id: None,
            chart_alt: CHART_ALT.to_string(),
            color: None,
            small_parts: None,
            closed_parts: None,
            after_chart: Vec::new(),
            mutable: true,
            rank: None,
            hero: None,
            hero_changed: false,
            live_sentence: None,
            now_text: None,
            presentation: None,
            metric_display: MetricDisplay::default(),
            presentation_current: None,
            presentation_operands: None,
            presentation_override: false,
        }
    }
}

/// `view` with this check's own sentence, for a reply that says how things are now: its
/// `live_sentence` as the sentence, when it has one.
pub fn live(view: &CardView) -> CardView {
    let mut out = view.clone();
    if let Some(sentence) = out.live_sentence.take() {
        out.wording.sentence = sentence;
    }
    out
}

/// A card ready for Slack: the text notifications show, the line above the bar, the bar, and a
/// top-level image that shares the chart.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderedCard {
    pub text: String,
    pub blocks: Vec<Json>,
    pub attachments: Vec<Json>,
    pub share_blocks: Vec<Json>,
}

impl RenderedCard {
    /// What the card shows, to skip an edit that changes nothing: the first 32 hex digits of the
    /// SHA-256 of its text, blocks and attachments as Python's `json.dumps` writes them with sorted
    /// keys.
    pub fn digest(&self) -> String {
        let body = Json::Object(vec![
            ("t".to_string(), Json::Str(self.text.clone())),
            ("b".to_string(), Json::Array(self.blocks.clone())),
            ("a".to_string(), Json::Array(self.attachments.clone())),
        ]);
        let hash = py::sha256_hex(&py::json_dumps(&body, true, (", ", ": ")));
        py::slice(&hash, None, Some(32))
    }
}

fn lookup(table: &[(&'static str, &'static str)], key: &str) -> Option<&'static str> {
    table
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, value)| *value)
}

fn object(items: Vec<(&str, Json)>) -> Json {
    Json::Object(
        items
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    )
}

fn text(value: impl Into<String>) -> Json {
    Json::Str(value.into())
}

fn mrkdwn_text(value: impl Into<String>) -> Json {
    object(vec![("type", text("mrkdwn")), ("text", text(value))])
}

fn plain_text(value: impl Into<String>) -> Json {
    object(vec![("type", text("plain_text")), ("text", text(value))])
}

fn section(value: impl Into<String>) -> Json {
    object(vec![
        ("type", text("section")),
        ("text", mrkdwn_text(value)),
    ])
}

fn context(value: impl Into<String>) -> Json {
    object(vec![
        ("type", text("context")),
        ("elements", Json::Array(vec![mrkdwn_text(value)])),
    ])
}

/// The bar's hex colour: `override_color` when it is set and not empty, else the level's.
pub fn bar_color(level: Option<&str>, override_color: Option<&str>) -> String {
    match override_color.filter(|color| !color.is_empty()) {
        Some(color) => color.to_string(),
        None => lookup(&LEVEL_COLOR, level.unwrap_or(""))
            .unwrap_or(UNKNOWN_COLOR)
            .to_string(),
    }
}

/// The bar's colour as an opaque RGBA tuple, for drawing a chart. As in Python, every leading `#`
/// is taken off, a colour of another length than six characters is the unknown colour, and each
/// pair is read as Python's `int(pair, 16)` reads it (a sign, whitespace and any script's decimal
/// digits included). `None` for a pair that doesn't read, where Python raises.
pub fn bar_color_rgba(
    level: Option<&str>,
    override_color: Option<&str>,
) -> Option<(i64, i64, i64, i64)> {
    let color = bar_color(level, override_color);
    let mut hex = color.trim_start_matches('#');
    if py::len(hex) != 6 {
        hex = UNKNOWN_COLOR.trim_start_matches('#');
    }
    // Cannot overflow: `start` is 0, 2 or 4.
    #[allow(clippy::arithmetic_side_effects)]
    let pair = |start: i64| int_hex(&py::slice(hex, Some(start), Some(start + 2)));
    Some((pair(0)?, pair(2)?, pair(4)?, 255))
}

/// `int(text, 16)`: whitespace around, a sign, an optional `0x`, and hex digits with single
/// underscores between them, any script's decimal digits read as ASCII ones; `None` where Python
/// raises.
fn int_hex(text: &str) -> Option<i64> {
    // `_PyUnicode_TransformDecimalAndSpaceToASCII`: whitespace past ASCII becomes a space, a
    // decimal digit its ASCII digit, and anything else past ASCII refuses the text.
    let mut ascii = Vec::new();
    for c in text.chars() {
        if u32::from(c) < 127 {
            ascii.push(c);
        } else if py::is_space(c) {
            ascii.push(' ');
        } else {
            ascii.push(char::from_digit(decimal_value(c)?, 10)?);
        }
    }
    // `PyLong_FromString` in base 16.
    let space = |c: &char| matches!(c, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r');
    let mut rest = ascii.iter().copied().skip_while(space).peekable();
    let negative = match rest.peek() {
        Some('-') => {
            rest.next();
            true
        }
        Some('+') => {
            rest.next();
            false
        }
        _ => false,
    };
    let mut rest: Vec<char> = rest.collect();
    if let ['0', 'x' | 'X', after @ ..] = rest.as_slice() {
        // One underscore may follow the prefix.
        let after = match after {
            ['_', more @ ..] => more,
            _ => after,
        };
        rest = after.to_vec();
    }
    let mut value: i64 = 0;
    let mut digits: usize = 0;
    let mut previous_underscore = true;
    let mut end = rest.len();
    for (index, c) in rest.iter().enumerate() {
        if *c == '_' {
            if previous_underscore {
                return None;
            }
            previous_underscore = true;
        } else if let Some(digit) = c.to_digit(16) {
            value = value.checked_mul(16)?.checked_add(i64::from(digit))?;
            // Only whether a digit was read matters, so a count held at the limit answers the same.
            digits = digits.saturating_add(1);
            previous_underscore = false;
        } else {
            end = index;
            break;
        }
    }
    if digits == 0 || previous_underscore {
        return None;
    }
    if !rest.get(end..)?.iter().all(space) {
        return None;
    }
    // Cannot overflow: `value` is not negative.
    #[allow(clippy::arithmetic_side_effects)]
    let signed = if negative { -value } else { value };
    Some(signed)
}

/// The value of a decimal digit of any script: its place in its run of ten, as Unicode encodes
/// every run of decimal digits whole and in order.
// Cannot overflow: `code` is lowered only past a character below it, and `before` counts those
// steps, fewer than 0x110000.
#[allow(clippy::arithmetic_side_effects)]
fn decimal_value(c: char) -> Option<u32> {
    if !py::is_decimal(c) {
        return None;
    }
    let mut before = 0;
    let mut code = u32::from(c);
    while let Some(previous) = code.checked_sub(1).and_then(char::from_u32) {
        if !py::is_decimal(previous) {
            break;
        }
        before += 1;
        code -= 1;
    }
    Some(before % 10)
}

/// `Critical · *name*`: the level and the monitor's name, or the level alone when the bold sentence
/// is already the monitor's title. A level the card doesn't know is named as it is, capitalized,
/// and an empty one `Alert`.
pub fn heading(view: &CardView) -> String {
    let label = match lookup(&LEVEL_LABEL, &view.level) {
        Some(label) => label.to_string(),
        None if view.level.is_empty() => "Alert".to_string(),
        None => py::capitalize(&view.level),
    };
    if view.wording.uses_monitor_title && !py::strip(&view.name).is_empty() {
        return label;
    }
    let name = mrkdwn::truncate(&mrkdwn::escape(&view.name), 500);
    format!("{label} \u{b7} *{name}*")
}

/// The firing's group as a code block inside the bar: a call chain one call per line without
/// directories, no line much over 60 characters; `None` for a card without a group.
pub fn group_block(view: &CardView) -> Option<Json> {
    if view.group.is_empty() {
        return None;
    }
    let keys: Vec<&str> = view.group.iter().map(|(key, _)| key.as_str()).collect();
    let rows = groups::group_lines(&view.group, &keys, groups::LINE_WIDTH);
    Some(section(groups::fenced(&rows, groups::FENCED_LIMIT)))
}

/// The small line's mute: until the alert recovers, or until a time.
fn mute_part(view: &CardView) -> Option<Part> {
    if view.mute_until_recovers {
        return Some(Part::new(format!("{MUTED} until it recovers"), 0));
    }
    view.mute_until.map(|until| {
        Part::shown_as(
            format!("{MUTED} until {}", format::clock(until)),
            0,
            format!("{MUTED} until {}", format::clock_text(until)),
        )
    })
}

/// How long a firing fired, as the small line says it (`after 1 min`).
fn fired_for(view: &CardView, ended: DateTime<Utc>) -> Option<String> {
    format::duration(shared::total_seconds(
        ended
            .signed_duration_since(view.started_at)
            .num_microseconds()?,
    )?)
}

/// The small line. The sentence holds the alert's worst value, so this line leads with the current
/// one when the card has it (`now 72%`). A family's own parts replace the standard ones: while it
/// fires (with the mute added) and once it closed. Closed without a clear value, it says when,
/// after how long, its last value and that it is not a recovery; recovered (or resolved by hand),
/// when, after how long, the value now and the limit; firing, since when, the limit, the
/// presentation's detail, a ratio's parts, the window, what the filter leaves out and a formula,
/// then the mute. `None` where Python raises.
pub fn small_line(view: &CardView) -> Option<String> {
    let budget = lines::BUDGET;
    let now_text = view.now_text.as_deref().filter(|now| !now.is_empty());
    let now = now_text.map(|now| Part::new(now, 1));
    let ended = view.ended_at.filter(|_| view.recovered);
    if let (Some(_), Some(closed)) = (ended, &view.closed_parts) {
        let (lead, rest) = closed.split_first().unwrap_or((&None, &[]));
        let mut parts = vec![lead.clone(), now_text.map(|now| Part::new(now, 0))];
        parts.extend(rest.iter().cloned());
        return Some(lines::build_line(&parts, budget));
    }
    if let (false, Some(small)) = (view.recovered, &view.small_parts) {
        let mut parts = vec![now];
        parts.extend(small.iter().cloned());
        parts.push(mute_part(view));
        return Some(lines::build_line(&parts, budget));
    }
    let w = &view.wording;
    let limit_text = w.limit_text.clone().unwrap_or_default();
    let closed_without_clear = view
        .closed_without_clear
        .as_deref()
        .filter(|closed| !closed.is_empty());
    if let (Some(ended), Some(closed)) = (ended, closed_without_clear) {
        let after = fired_for(view, ended)?;
        let last = match view.current {
            Some(current) => format!(
                "last {}",
                format::with_unit(Some(current), w.unit.as_deref())?
            ),
            None => String::new(),
        };
        return Some(lines::build_line(
            &[
                Some(Part::shown_as(
                    format!("{closed} {} after {after}", format::clock(ended)),
                    0,
                    format!("{closed} {} after {after}", format::clock_text(ended)),
                )),
                Some(Part::new(last, 1)),
                Some(Part::new("not a recovery", 0)),
                Some(Part::new(limit_text, 2)),
            ],
            budget,
        ));
    }
    if let Some(ended) = ended {
        let verb = if view.resolved_by_hand {
            "resolved"
        } else {
            "recovered"
        };
        let after = fired_for(view, ended)?;
        let lead = Part::shown_as(
            format!("{verb} {} after {after}", format::clock(ended)),
            0,
            format!("{verb} {} after {after}", format::clock_text(ended)),
        );
        return Some(lines::build_line(
            &[
                Some(lead),
                now_text.map(|now| Part::new(now, 0)),
                Some(Part::new(limit_text, 0)),
            ],
            budget,
        ));
    }
    let since = Part::shown_as(
        format!("since{}{}", format::NBSP, format::clock(view.started_at)),
        0,
        format!("since {}", format::clock_text(view.started_at)),
    );
    let mut parts = vec![
        now,
        Some(since),
        Some(Part::new(limit_text, 1)),
        Some(Part::new(w.custom_detail.clone().unwrap_or_default(), 0)),
        Some(Part::new(w.parts_text.clone().unwrap_or_default(), 2)),
        Some(Part::new(w.window_text.clone().unwrap_or_default(), 3)),
    ];
    parts.extend(
        w.extras
            .iter()
            .map(|extra| Some(Part::new(extra.clone(), 5))),
    );
    parts.push(Some(Part::new(
        w.detail_text.clone().unwrap_or_default(),
        5,
    )));
    parts.push(mute_part(view));
    Some(lines::build_line(&parts, budget))
}

/// One option of the mute menu.
fn mute_option(view: &CardView, values: &dyn ButtonValues, choice: &str, label: &str) -> Json {
    object(vec![
        ("text", plain_text(label)),
        ("value", text(values.value(&view.firing_id, Some(choice)))),
    ])
}

/// The card's buttons: Open in Struct, the presentation's first three links (each label cut to 75
/// characters), and while the alert fires on a mutable card, the mutes: a menu of four, or once
/// muted, Unmute and a menu of longer mutes (none once muted until it recovers).
pub fn buttons(view: &CardView, values: &dyn ButtonValues) -> Json {
    let mut elements = vec![object(vec![
        ("type", text("button")),
        ("action_id", text(OPEN_ACTION_ID)),
        ("text", plain_text("Open in Struct")),
        ("url", text(view.monitor_url.as_str())),
    ])];
    for (index, (label, url)) in view.links.iter().take(3).enumerate() {
        elements.push(object(vec![
            ("type", text("button")),
            ("action_id", text(format!("{LINK_ACTION_PREFIX}{index}"))),
            ("text", plain_text(py::slice(label, None, Some(75)))),
            ("url", text(url.as_str())),
        ]));
    }
    if !view.recovered && view.mutable {
        let muted = view.mute_until.is_some() || view.mute_until_recovers;
        let choices: &[&str] = if muted {
            elements.push(object(vec![
                ("type", text("button")),
                ("action_id", text(UNMUTE_ACTION_ID)),
                ("text", plain_text("Unmute")),
                ("value", text(values.value(&view.firing_id, None))),
            ]));
            if view.mute_until_recovers {
                &[]
            } else {
                &MUTED_CHOICES
            }
        } else {
            &UNMUTED_CHOICES
        };
        if !choices.is_empty() {
            let options = choices
                .iter()
                .filter_map(|choice| lookup(&MUTE_CHOICES, choice).map(|label| (choice, label)))
                .map(|(choice, label)| mute_option(view, values, choice, label))
                .collect();
            elements.push(object(vec![
                ("type", text("overflow")),
                ("action_id", text(MUTE_ACTION_ID)),
                ("options", Json::Array(options)),
            ]));
        }
    }
    object(vec![
        ("type", text("actions")),
        ("elements", Json::Array(elements)),
    ])
}

/// The card: the line above the bar, the bar (the bold sentence, the small line, the group, the
/// note, the deprecation line, the chart, the blocks under it and the buttons) in the level's
/// colour, and the text notifications show (`Critical · name: sentence`). The sentence is cut to
/// fit a section, the small line and the note to 2,000 characters, the chart's alternative text to
/// 2,000, the text to 3,000 and its fallback to 300; the deprecation line is kept whole. `None`
/// where Python raises.
pub fn render(view: &CardView, values: &dyn ButtonValues) -> Option<RenderedCard> {
    let sentence = mrkdwn::truncate(&view.wording.sentence, SECTION_LIMIT - 10);
    let mut bar = vec![
        section(format!("*{sentence}*")),
        context(mrkdwn::truncate(&small_line(view)?, 2000)),
    ];
    if let Some(group) = group_block(view) {
        bar.push(group);
    }
    if let Some(note) = view.note.as_deref().filter(|note| !note.is_empty()) {
        bar.push(context(mrkdwn::truncate(note, 2000)));
    }
    if let Some(deprecation) = view
        .deprecation
        .as_deref()
        .filter(|deprecation| !deprecation.is_empty())
    {
        bar.push(context(deprecation));
    }
    let mut share_blocks = Vec::new();
    if let Some(file) = view
        .chart_file_id
        .as_deref()
        .filter(|file| !file.is_empty())
    {
        let image = object(vec![
            ("type", text("image")),
            ("slack_file", object(vec![("id", text(file))])),
            (
                "alt_text",
                text(py::slice(&view.chart_alt, None, Some(2000))),
            ),
        ]);
        bar.push(image.clone());
        share_blocks.push(image);
    }
    bar.extend(view.after_chart.iter().cloned());
    bar.push(buttons(view, values));
    let label = lookup(&LEVEL_LABEL, &view.level).unwrap_or("Alert");
    let text_line = if view.wording.uses_monitor_title && !py::strip(&view.name).is_empty() {
        format!("{label} \u{b7} {sentence}")
    } else {
        format!("{label} \u{b7} {}: {sentence}", mrkdwn::escape(&view.name))
    };
    Some(RenderedCard {
        text: py::slice(&text_line, None, Some(3000)),
        blocks: vec![context(heading(view))],
        attachments: vec![object(vec![
            (
                "color",
                text(bar_color(Some(&view.level), view.color.as_deref())),
            ),
            ("blocks", Json::Array(bar)),
            ("fallback", text(py::slice(&text_line, None, Some(300)))),
        ])],
        share_blocks,
    })
}

/// A thread reply's blocks: one section of `text`, as mrkdwn.
pub fn reply_blocks(text_value: &str) -> Vec<Json> {
    vec![section(text_value)]
}
