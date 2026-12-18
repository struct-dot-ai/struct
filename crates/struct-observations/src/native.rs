//! One combined group's event rows as a ClickHouse `Native` block, sorted by the events table's
//! sort key, for [`crate::combine`]'s direct inserts.
//!
//! [`crate::typed`] writes each batch's events by column ([`EventColumns`]). Each value has the
//! same bytes in RowBinary and in Native, so the block is the batches' values, column by column,
//! in sorted row order, with no rows to parse. A column that holds one value for the whole batch
//! is kept once, and one that holds only its type's default is not kept at all. ClickHouse reads
//! each column without parsing rows and finds the block already in its table's order, so it writes
//! the part without sorting it. A column left at its default in every batch of the group is left
//! out of the block and of its insert, and ClickHouse fills it with that same default.
//! `LowCardinality(String)` is sent as a dictionary of the distinct values and one index per row.
//! Where no block can be built, the same columns go as RowBinary rows ([`RowBinary`]).

use std::convert::Infallible;
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::sync::OwnedSemaphorePermit;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Fixed(usize),
    Str,
    LowCardinalityStr,
}

/// The encoding of one column type, or `None` for a type the events table does not use.
fn kind(name: &str) -> Option<Kind> {
    Some(match name {
        "UInt8" => Kind::Fixed(1),
        "UInt16" => Kind::Fixed(2),
        "UInt32" => Kind::Fixed(4),
        "UInt64" | "Int64" | "Float64" | "DateTime64(9)" => Kind::Fixed(8),
        "String" => Kind::Str,
        "LowCardinality(String)" => Kind::LowCardinalityStr,
        other => {
            let n = other.strip_prefix("FixedString(")?.strip_suffix(')')?;
            Kind::Fixed(n.parse().ok().filter(|n| *n > 0)?)
        }
    })
}

/// Whether every column of `columns` can be sent as a [`block`], and the sort key's columns are
/// among them.
pub fn supports(columns: &[(&str, &str)]) -> bool {
    columns.iter().all(|(_, t)| kind(t).is_some())
        && SORT_KEY
            .iter()
            .all(|name| columns.iter().any(|(n, _)| n == name))
}

/// The columns the events table's `ORDER BY` reads, always kept in a block.
const SORT_KEY: [&str; 3] = ["ServiceName", "EncodingId", "Timestamp"];

fn leb128(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn varint_len(value: usize) -> usize {
    ((usize::BITS - value.leading_zeros()).max(1) as usize).div_ceil(7)
}

fn read_leb128(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0;
    loop {
        let byte = *bytes.get(*at)?;
        *at += 1;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

/// One RowBinary string at `at`: its text, and `at` moved past it.
fn read_string<'a>(bytes: &'a [u8], at: &mut usize) -> Option<&'a [u8]> {
    let len = usize::try_from(read_leb128(bytes, at)?).ok()?;
    let start = *at;
    let end = start.checked_add(len)?;
    let text = bytes.get(start..end)?;
    *at = end;
    Some(text)
}

fn string_to(out: &mut Vec<u8>, text: &[u8]) {
    leb128(out, text.len() as u64);
    out.extend_from_slice(text);
}

/// The width of the sort key's time bucket: `toStartOfInterval(Timestamp, 10 s)`.
const TEN_SECONDS_NS: i64 = 10_000_000_000;

/// One column's values for every row of one batch, each with its RowBinary bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Values<'a> {
    /// Every row holds the type's default (zero bytes, or the empty string).
    Default,
    /// Every row holds this one value.
    Constant(&'a [u8]),
    /// Each row's value in turn: fixed-width values, or length-prefixed strings.
    Each(&'a [u8]),
}

/// Where one column's bytes are in [`EventColumns`]' buffer, and what they stand for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stored {
    Default,
    Constant(u32, u32),
    Each(u32, u32),
}

/// How one column's bytes in a batch's buffer stand for its rows ([`EventColumns::new`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Layout {
    /// One value for every row.
    Constant(Range<usize>),
    /// Each row's value in turn.
    Each(Range<usize>),
}

/// One batch's event rows by column, as [`crate::typed::write_event_columns`] writes them: the
/// values of `columns`, whose first columns are a deployment's prefix ([`crate::typed::Prefix`]),
/// the same for every row and kept once in RowBinary, then one column of [`Values`] for each
/// other column, all in one buffer. A column whose bytes are all zero holds its type's default
/// in every row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventColumns {
    count: usize,
    prefix: Vec<u8>,
    data: Vec<u8>,
    columns: Vec<Stored>,
}

impl EventColumns {
    /// `count` rows whose columns after the prefix are the ranges of `data` that `columns` names;
    /// `None` when a range is outside `data`.
    pub fn new(
        count: usize,
        prefix: Vec<u8>,
        data: Vec<u8>,
        columns: impl IntoIterator<Item = Layout>,
    ) -> Option<Self> {
        let columns = columns.into_iter();
        let mut stored = Vec::with_capacity(columns.size_hint().0);
        for layout in columns {
            let (range, constant) = match layout {
                Layout::Constant(range) => (range, true),
                Layout::Each(range) => (range, false),
            };
            let bytes = data.get(range.clone())?;
            let start = u32::try_from(range.start).ok()?;
            let end = u32::try_from(range.end).ok()?;
            stored.push(if bytes.iter().all(|byte| *byte == 0) {
                Stored::Default
            } else if constant {
                Stored::Constant(start, end)
            } else {
                Stored::Each(start, end)
            });
        }
        stored.shrink_to_fit();
        let columns = stored;
        Some(Self {
            count,
            prefix,
            data,
            columns,
        })
    }

    /// How many rows the columns hold.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Each column's values after the prefix.
    pub fn values(&self) -> impl Iterator<Item = Values<'_>> {
        self.columns.iter().map(|stored| match *stored {
            Stored::Default => Values::Default,
            Stored::Constant(start, end) => {
                Values::Constant(&self.data[start as usize..end as usize])
            }
            Stored::Each(start, end) => Values::Each(&self.data[start as usize..end as usize]),
        })
    }

    /// RowBinary rows of `columns` (no prefix), by column: what a batch written as rows would
    /// hold, `None` when they are not whole rows of supported types.
    pub fn from_rowbinary(columns: &[(&str, &str)], rows: &[u8]) -> Option<Self> {
        let kinds: Vec<Kind> = columns
            .iter()
            .map(|(_, t)| kind(t))
            .collect::<Option<_>>()?;
        if kinds.is_empty() && !rows.is_empty() {
            return None;
        }
        let mut values: Vec<Vec<u8>> = vec![Vec::new(); kinds.len()];
        let mut count = 0;
        let mut at = 0;
        while at < rows.len() {
            for (out, kind) in values.iter_mut().zip(&kinds) {
                let start = at;
                match kind {
                    Kind::Fixed(n) => at = at.checked_add(*n).filter(|end| *end <= rows.len())?,
                    Kind::Str | Kind::LowCardinalityStr => {
                        read_string(rows, &mut at)?;
                    }
                }
                out.extend_from_slice(&rows[start..at]);
            }
            count += 1;
        }
        let mut data = Vec::with_capacity(rows.len());
        let mut layout = Vec::with_capacity(values.len());
        for column in values {
            let start = data.len();
            data.extend_from_slice(&column);
            layout.push(Layout::Each(start..data.len()));
        }
        Self::new(count, Vec::new(), data, layout)
    }

    /// The RowBinary rows these columns hold, as [`crate::typed::write_events`] writes them
    /// after its header.
    pub fn to_rowbinary(&self, columns: &[(&str, &str)]) -> Vec<u8> {
        let mut rows = Rows::new(columns, self).expect("columns written for these types");
        let mut out = Vec::new();
        while rows.next_row(&mut out) {}
        out
    }

    /// The length of [`EventColumns::to_rowbinary`], counted without writing it.
    pub fn rowbinary_len(&self, columns: &[(&str, &str)]) -> Option<usize> {
        let kinds = kinds_of(columns, self)?;
        let mut per_row = self.prefix.len();
        let mut total = 0usize;
        for (kind, values) in kinds.iter().zip(self.values()) {
            match (values, kind) {
                (Values::Default, Kind::Fixed(n)) => per_row = per_row.checked_add(*n)?,
                (Values::Default, _) => per_row = per_row.checked_add(1)?,
                (Values::Constant(value), _) => per_row = per_row.checked_add(value.len())?,
                (Values::Each(bytes), _) => total = total.checked_add(bytes.len())?,
            }
        }
        total.checked_add(per_row.checked_mul(self.count)?)
    }

    /// The heap bytes the columns hold.
    pub fn heap_bytes(&self) -> usize {
        self.prefix.capacity()
            + self.data.capacity()
            + self.columns.capacity() * size_of::<Stored>()
    }
}

/// Each column's kind, or `None` unless `columns` names the prefix's columns then one column for
/// each of `events`' values.
fn kinds_of(columns: &[(&str, &str)], events: &EventColumns) -> Option<Vec<Kind>> {
    let prefix = columns.len().checked_sub(events.columns.len())?;
    let kinds: Vec<Kind> = columns[prefix..]
        .iter()
        .map(|(_, t)| kind(t))
        .collect::<Option<_>>()?;
    (prefix == 0 || !events.prefix.is_empty() || events.count == 0).then_some(kinds)
}

/// RowBinary rows from columns, one row at a time.
struct Rows<'a> {
    events: &'a EventColumns,
    kinds: Vec<Kind>,
    /// Where each column's next value starts.
    at: Vec<usize>,
    row: usize,
}

impl<'a> Rows<'a> {
    fn new(columns: &[(&str, &str)], events: &'a EventColumns) -> Option<Self> {
        let kinds = kinds_of(columns, events)?;
        Some(Self {
            at: vec![0; kinds.len()],
            kinds,
            events,
            row: 0,
        })
    }

    /// The next row's length, `None` once every row is written.
    fn next_len(&self) -> Option<usize> {
        if self.row == self.events.count {
            return None;
        }
        let mut len = self.events.prefix.len();
        for ((kind, values), at) in self.kinds.iter().zip(self.events.values()).zip(&self.at) {
            len += match (values, kind) {
                (Values::Default, Kind::Fixed(n)) => *n,
                (Values::Default, _) => 1,
                (Values::Constant(value), _) => value.len(),
                (Values::Each(_), Kind::Fixed(n)) => *n,
                (Values::Each(bytes), _) => {
                    let mut end = *at;
                    read_string(bytes, &mut end).expect("whole strings");
                    end - at
                }
            };
        }
        Some(len)
    }

    /// Append the next row; `false` once every row is written.
    fn next_row(&mut self, out: &mut Vec<u8>) -> bool {
        if self.row == self.events.count {
            return false;
        }
        out.extend_from_slice(&self.events.prefix);
        for ((kind, values), at) in self
            .kinds
            .iter()
            .zip(self.events.values())
            .zip(&mut self.at)
        {
            match (values, kind) {
                (Values::Default, Kind::Fixed(n)) => out.resize(out.len() + n, 0),
                (Values::Default, _) => out.push(0),
                (Values::Constant(value), _) => out.extend_from_slice(value),
                (Values::Each(bytes), Kind::Fixed(n)) => {
                    out.extend_from_slice(&bytes[*at..*at + n]);
                    *at += n;
                }
                (Values::Each(bytes), _) => {
                    let start = *at;
                    read_string(bytes, at).expect("whole strings");
                    out.extend_from_slice(&bytes[start..*at]);
                }
            }
        }
        self.row += 1;
        true
    }
}

/// A group's rows as one `RowBinaryWithNamesAndTypes` body, written from its batches' columns as
/// it is sent: the same bytes on every attempt, and no copy of the rows held while waiting.
pub(crate) struct RowBinary {
    header: Vec<u8>,
    columns: Vec<(&'static str, &'static str)>,
    parts: Vec<EventColumns>,
    len: u64,
}

impl RowBinary {
    pub(crate) fn new(
        header: Vec<u8>,
        columns: Vec<(&'static str, &'static str)>,
        parts: Vec<EventColumns>,
    ) -> Self {
        let rows: usize = parts
            .iter()
            .map(|part| {
                part.rowbinary_len(&columns)
                    .expect("columns of these types")
            })
            .sum();
        let len = (header.len() + rows) as u64;
        Self {
            header,
            columns,
            parts,
            len,
        }
    }

    /// One attempt's body.
    pub(crate) fn body(self: &Arc<Self>) -> reqwest::Body {
        reqwest::Body::wrap(self.stream())
    }

    fn stream(self: &Arc<Self>) -> RowBinaryBody {
        RowBinaryBody {
            source: self.clone(),
            header: true,
            part: 0,
            rows: None,
            sent: 0,
        }
    }
}

/// The most bytes one frame of a [`RowBinary`] body holds, unless one row alone is longer: then
/// that row is a frame of its own, allocated at its exact length.
const FRAME_BYTES: usize = 64 << 10;

struct RowBinaryBody {
    source: Arc<RowBinary>,
    header: bool,
    part: usize,
    /// The current part's next row: its index, and where each column's next value starts.
    rows: Option<(usize, Vec<usize>)>,
    sent: u64,
}

impl RowBinaryBody {
    fn frame(&mut self) -> Option<bytes::Bytes> {
        self.next_frame().map(bytes::Bytes::from)
    }

    /// The next frame: whole rows, at most [`FRAME_BYTES`] unless one row alone is longer, in an
    /// allocation of at most the larger of the two.
    fn next_frame(&mut self) -> Option<Vec<u8>> {
        let source = self.source.clone();
        let mut out = Vec::with_capacity(FRAME_BYTES);
        if std::mem::take(&mut self.header) {
            out.extend_from_slice(&source.header);
        }
        'parts: while self.part < source.parts.len() {
            let events = &source.parts[self.part];
            let mut rows = Rows::new(&source.columns, events).expect("columns of these types");
            if let Some((row, at)) = self.rows.take() {
                rows.row = row;
                rows.at = at;
            }
            while let Some(len) = rows.next_len() {
                if !out.is_empty() && out.len() + len > FRAME_BYTES {
                    self.rows = Some((rows.row, rows.at));
                    break 'parts;
                }
                out.reserve_exact(len);
                rows.next_row(&mut out);
            }
            self.part += 1;
        }
        self.sent += out.len() as u64;
        (!out.is_empty()).then_some(out)
    }
}

impl http_body::Body for RowBinaryBody {
    type Data = bytes::Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        Poll::Ready(
            self.get_mut()
                .frame()
                .map(|data| Ok(http_body::Frame::data(data))),
        )
    }

    fn is_end_stream(&self) -> bool {
        self.sent == self.source.len
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::SizeHint::with_exact(self.source.len - self.sent)
    }
}

/// One column of one batch, readable by row.
enum View<'a> {
    /// Zero bytes, or the empty string, in every row.
    Default,
    /// One value in every row; a string's text without its length.
    Constant(&'a [u8]),
    /// `n` bytes per row.
    Fixed(&'a [u8], usize),
    /// Strings, with where each row's text starts and ends.
    Strings(&'a [u8], Vec<(u32, u32)>),
}

impl<'a> View<'a> {
    fn new(values: Values<'a>, kind: Kind, count: usize) -> Option<Self> {
        Some(match (values, kind) {
            (Values::Default, _) => View::Default,
            (Values::Constant(value), Kind::Fixed(n)) => {
                (value.len() == n).then_some(View::Constant(value))?
            }
            (Values::Constant(value), _) => {
                let mut at = 0;
                let text = read_string(value, &mut at)?;
                (at == value.len()).then_some(View::Constant(text))?
            }
            (Values::Each(bytes), Kind::Fixed(n)) => {
                (bytes.len() == n.checked_mul(count)?).then_some(View::Fixed(bytes, n))?
            }
            (Values::Each(bytes), _) => {
                let mut spans = Vec::with_capacity(count);
                let mut at = 0;
                for _ in 0..count {
                    let len = usize::try_from(read_leb128(bytes, &mut at)?).ok()?;
                    let end = at.checked_add(len).filter(|end| *end <= bytes.len())?;
                    spans.push((u32::try_from(at).ok()?, u32::try_from(end).ok()?));
                    at = end;
                }
                (at == bytes.len()).then_some(View::Strings(bytes, spans))?
            }
        })
    }

    /// Row `row`'s text, for a string column.
    fn text(&self, row: usize) -> &'a [u8] {
        match self {
            View::Default => b"",
            View::Constant(text) => text,
            View::Strings(bytes, spans) => {
                let (start, end) = spans[row];
                &bytes[start as usize..end as usize]
            }
            View::Fixed(..) => unreachable!("a string column"),
        }
    }

    /// Row `row`'s eight bytes as a little-endian integer, for an 8-byte column.
    fn word(&self, row: usize) -> u64 {
        let bytes = match self {
            View::Default => return 0,
            View::Constant(value) => *value,
            View::Fixed(bytes, 8) => &bytes[row * 8..row * 8 + 8],
            _ => unreachable!("an 8-byte column"),
        };
        u64::from_le_bytes(bytes.try_into().expect("eight bytes"))
    }

    /// The bytes this column takes in a block, without its name and type: `n`-byte values or
    /// length-prefixed strings.
    fn block_bytes(&self, kind: Kind, count: usize) -> usize {
        match (self, kind) {
            (View::Default, Kind::Fixed(n)) => n * count,
            (View::Default, _) => count,
            (View::Constant(value), Kind::Fixed(_)) => value.len() * count,
            (View::Constant(text), _) => (varint_len(text.len()) + text.len()) * count,
            (View::Fixed(bytes, _), _) | (View::Strings(bytes, _), _) => bytes.len(),
        }
    }
}

/// The views of every column of one batch, the prefix's from its RowBinary values.
fn views<'a>(kinds: &[Kind], events: &'a EventColumns) -> Option<Vec<View<'a>>> {
    let prefix = kinds.len().checked_sub(events.columns.len())?;
    let mut out = Vec::with_capacity(kinds.len());
    let mut at = 0usize;
    for kind in &kinds[..prefix] {
        let start = at;
        match kind {
            Kind::Fixed(n) => {
                at = at
                    .checked_add(*n)
                    .filter(|end| *end <= events.prefix.len())?;
                out.push(View::Constant(&events.prefix[start..at]));
            }
            _ => out.push(View::Constant(read_string(&events.prefix, &mut at)?)),
        }
    }
    if at != events.prefix.len() {
        return None;
    }
    for (values, kind) in events.values().zip(&kinds[prefix..]) {
        out.push(View::new(values, *kind, events.count)?);
    }
    Some(out)
}

type SortKey = (u32, u32, i64, u64, i64, u32, u32);

/// Heap bytes a [`block`] of `parts` can take beyond the parts themselves. The block's data is
/// at most the rows' RowBinary bytes: each value has the same bytes, and a dictionary's keys are
/// some of its strings, plus four words, the empty key and up to four bytes per row. The scratch
/// is each string column's row spans, the sort keys and order, and each dictionary's runs, keys
/// and indexes, at most one of each per row. Every vector is sized before it is filled and the
/// sort is in place.
pub(crate) fn reservation(columns: &[(&str, &str)], parts: &[&EventColumns]) -> Option<usize> {
    if !supports(columns) {
        return None;
    }
    let count = parts
        .iter()
        .try_fold(0usize, |sum, part| sum.checked_add(part.count))?;
    u32::try_from(count).ok()?;
    let rows = parts.iter().try_fold(0usize, |sum, part| {
        sum.checked_add(part.rowbinary_len(columns)?)
    })?;
    let mut bytes = rows.checked_add(20)?;
    let mut per_row = size_of::<SortKey>() + size_of::<(u32, u32)>();
    for &(name, ty) in columns {
        bytes = bytes.checked_add(20 + name.len() + ty.len())?;
        let kind = kind(ty)?;
        if !matches!(kind, Kind::Fixed(_)) {
            per_row += size_of::<(u32, u32)>();
        }
        if kind == Kind::LowCardinalityStr || name == "ServiceName" {
            bytes = bytes.checked_add(33)?;
            per_row += size_of::<(u32, u32)>() + size_of::<&[u8]>() + 2 * size_of::<u32>();
        }
    }
    let metadata = parts
        .len()
        .checked_mul(columns.len() * size_of::<View>() + size_of::<Vec<View>>() + 16)?
        .checked_add(columns.len() * (size_of::<Kind>() + size_of::<Option<Dictionary>>() + 8))?;
    let bytes = bytes
        .checked_add(count.checked_mul(per_row)?)?
        .checked_add(metadata)?;
    (bytes <= isize::MAX as usize).then_some(bytes)
}

/// Release the workspace and retain the allocation that Bytes takes over, including any spare
/// capacity. The caller keeps this permit with the group until its last attempt finishes.
pub(crate) fn retain_body(mut room: OwnedSemaphorePermit, capacity: usize) -> OwnedSemaphorePermit {
    room.split(capacity.div_ceil(1024))
        .expect("the reservation includes the entire Native buffer")
}

/// A dictionary's distinct nonempty values, sorted, and each row's index into them, where index
/// zero is the empty string. An index is also the value's sort rank. Only the starts of runs
/// (usually one per batch) are sorted; there are no hash tables.
struct Dictionary<'a> {
    keys: Vec<&'a [u8]>,
    indexes: Vec<u32>,
}

impl<'a> Dictionary<'a> {
    fn new(column: &[&View<'a>], counts: &[usize]) -> Self {
        let total: usize = counts.iter().sum();
        let mut runs: Vec<(u32, u32)> = Vec::new();
        let mut previous: Option<&[u8]> = None;
        let mut global = 0u32;
        for (view, &count) in column.iter().zip(counts) {
            for row in 0..count {
                let value = view.text(row);
                if previous != Some(value) {
                    runs.push((global, row as u32));
                    previous = Some(value);
                }
                global += 1;
            }
        }
        // The part of each run, found again from its global row.
        let mut starts = Vec::with_capacity(counts.len());
        let mut sum = 0u32;
        for &count in counts {
            starts.push(sum);
            sum += count as u32;
        }
        let part_of = |global: u32| starts.partition_point(|&start| start <= global) - 1;
        let value = |run: &(u32, u32)| column[part_of(run.0)].text(run.1 as usize);
        runs.sort_unstable_by(|a, b| value(a).cmp(value(b)).then(a.0.cmp(&b.0)));
        let mut indexes = vec![u32::MAX; total];
        let mut keys: Vec<&'a [u8]> = Vec::new();
        let mut last: &[u8] = b"";
        for run in &runs {
            let text = value(run);
            if text != last {
                keys.push(text);
                last = text;
            }
            indexes[run.0 as usize] = keys.len() as u32;
        }
        let mut rank = 0;
        for index in &mut indexes {
            if *index == u32::MAX {
                *index = rank;
            } else {
                rank = *index;
            }
        }
        Self { keys, indexes }
    }

    fn index_type(count: usize) -> (u64, usize) {
        match count {
            0..=0x100 => (0, 1),
            0x101..=0x1_0000 => (1, 2),
            _ => (2, 4),
        }
    }

    /// The bytes the column takes in a block: four words, the keys (the empty one first) and the
    /// indexes.
    fn bytes(&self) -> usize {
        let (_, width) = Self::index_type(self.keys.len() + 1);
        32 + 1
            + self
                .keys
                .iter()
                .map(|key| varint_len(key.len()) + key.len())
                .sum::<usize>()
            + self.indexes.len() * width
    }
}

/// The group's rows as one Native block of `columns`, sorted by
/// `(ServiceName, toStartOfInterval(Timestamp, 10 s), EncodingId, Timestamp)`, the events table's
/// `ORDER BY`, after a leading `LowCardinality(String)` column a writer puts before the table's
/// own ([`crate::typed::Prefix`]), which then leads the table's key; ties in arrival order, and the indexes of the columns it holds; `None` when the
/// columns are unsupported or malformed, a time is past what the bucket holds, or the block would
/// be larger than `limit`.
pub(crate) fn block(
    columns: &[(&str, &str)],
    parts: &[&EventColumns],
    limit: usize,
) -> Option<(Vec<u8>, Vec<usize>)> {
    if !supports(columns) {
        return None;
    }
    let kinds: Vec<Kind> = columns
        .iter()
        .map(|(_, t)| kind(t))
        .collect::<Option<_>>()?;
    let counts: Vec<usize> = parts.iter().map(|part| part.count).collect();
    let count = counts
        .iter()
        .try_fold(0usize, |sum, n| sum.checked_add(*n))?;
    if count == 0 || u32::try_from(count).is_err() {
        return None;
    }
    let views: Vec<Vec<View>> = parts
        .iter()
        .map(|part| views(&kinds, part))
        .collect::<Option<_>>()?;
    let column = |index: usize| -> Vec<&View> { views.iter().map(|v| &v[index]).collect() };
    let position = |name: &str| columns.iter().position(|(n, _)| *n == name);
    let time = position("Timestamp").filter(|&i| kinds[i] == Kind::Fixed(8));
    let encoding = position("EncodingId").filter(|&i| kinds[i] == Kind::Fixed(8));
    // The default second-interval result uses UInt32 seconds. Avoid promising sorted Native data
    // if a bucket could wrap in ClickHouse.
    if let Some(time) = time {
        if columns[time].1 == "DateTime64(9)" {
            for (view, &n) in column(time).iter().zip(&counts) {
                for row in 0..n {
                    let seconds = (view.word(row) as i64).div_euclid(TEN_SECONDS_NS) * 10;
                    if u32::try_from(seconds).is_err() {
                        return None;
                    }
                }
            }
        }
    }
    let mut dictionaries: Vec<Option<Dictionary>> = Vec::with_capacity(columns.len());
    for (index, ((name, _), kind)) in columns.iter().zip(&kinds).enumerate() {
        let wanted =
            *kind == Kind::LowCardinalityStr || (*name == "ServiceName" && *kind == Kind::Str);
        dictionaries.push(wanted.then(|| Dictionary::new(&column(index), &counts)));
    }
    let prefix = columns.len() - parts[0].columns.len();
    let kept: Vec<usize> = (0..columns.len())
        .filter(|&index| {
            index < prefix
                || SORT_KEY.contains(&columns[index].0)
                || views.iter().any(|v| !matches!(v[index], View::Default))
        })
        .collect();
    let mut capacity = varint_len(kept.len()) + varint_len(count);
    for &index in &kept {
        let (name, ty) = columns[index];
        capacity += varint_len(name.len()) + name.len() + varint_len(ty.len()) + ty.len();
        capacity += match (&dictionaries[index], kinds[index]) {
            (Some(dictionary), Kind::LowCardinalityStr) => dictionary.bytes(),
            (_, kind) => column(index)
                .iter()
                .zip(&counts)
                .map(|(view, &n)| view.block_bytes(kind, n))
                .sum(),
        };
    }
    if capacity > limit {
        return None;
    }
    let order = sort_order(
        &views,
        &counts,
        &dictionaries,
        position("ServiceName"),
        time,
        encoding,
    );
    let mut out = Vec::with_capacity(capacity);
    leb128(&mut out, kept.len() as u64);
    leb128(&mut out, count as u64);
    for &index in &kept {
        let (name, ty) = columns[index];
        string_to(&mut out, name.as_bytes());
        string_to(&mut out, ty.as_bytes());
        let column = column(index);
        match kinds[index] {
            Kind::Fixed(n) => {
                for &(part, row) in &order {
                    match column[part as usize] {
                        View::Default => out.resize(out.len() + n, 0),
                        View::Constant(value) => out.extend_from_slice(value),
                        View::Fixed(bytes, _) => {
                            let at = row as usize * n;
                            out.extend_from_slice(&bytes[at..at + n]);
                        }
                        View::Strings(..) => unreachable!("a fixed column"),
                    }
                }
            }
            Kind::Str => {
                for &(part, row) in &order {
                    string_to(&mut out, column[part as usize].text(row as usize));
                }
            }
            Kind::LowCardinalityStr => {
                let dictionary = dictionaries[index].as_ref().expect("dictionary column");
                low_cardinality(&mut out, &order, &counts, dictionary);
            }
        }
    }
    debug_assert_eq!(out.capacity(), capacity);
    debug_assert_eq!(out.len(), out.capacity());
    Some((out, kept))
}

/// Each row as (part, row) in the events table's order. A service's dictionary index is also its
/// sort rank.
fn sort_order(
    views: &[Vec<View>],
    counts: &[usize],
    dictionaries: &[Option<Dictionary>],
    service: Option<usize>,
    time: Option<usize>,
    encoding: Option<usize>,
) -> Vec<(u32, u32)> {
    let total: usize = counts.iter().sum();
    // A writer's leading column, before the table's own, leads its sort key too.
    let leading = service
        .filter(|index| *index > 0)
        .and_then(|_| dictionaries[0].as_ref());
    let service = service.and_then(|index| dictionaries[index].as_ref());
    let mut keys: Vec<SortKey> = Vec::with_capacity(total);
    let mut global = 0usize;
    for (part, (view, &count)) in views.iter().zip(counts).enumerate() {
        for row in 0..count {
            let time = time.map_or(0, |index| view[index].word(row) as i64);
            let encoding = encoding.map_or(0, |index| view[index].word(row));
            keys.push((
                leading.map_or(0, |d| d.indexes[global]),
                service.map_or(0, |d| d.indexes[global]),
                time.div_euclid(TEN_SECONDS_NS),
                encoding,
                time,
                part as u32,
                row as u32,
            ));
            global += 1;
        }
    }
    if !keys.windows(2).all(|pair| pair[0] <= pair[1]) {
        keys.sort_unstable();
    }
    keys.iter().map(|key| (key.5, key.6)).collect()
}

/// One `LowCardinality(String)` column as ClickHouse's Native format writes it: the keys'
/// serialisation version (shared dictionaries with additional keys), then the index type with
/// "has additional keys" and "update dictionary" set, the dictionary (the empty string first, the
/// column's default), and one index per row, as narrow as the dictionary allows.
fn low_cardinality(
    out: &mut Vec<u8>,
    order: &[(u32, u32)],
    counts: &[usize],
    dictionary: &Dictionary,
) {
    const SHARED_DICTIONARIES_WITH_ADDITIONAL_KEYS: u64 = 1;
    const HAS_ADDITIONAL_KEYS: u64 = 1 << 9;
    const NEED_UPDATE_DICTIONARY: u64 = 1 << 10;
    let count = dictionary.keys.len() + 1;
    let (index_type, width) = Dictionary::index_type(count);
    out.extend_from_slice(&SHARED_DICTIONARIES_WITH_ADDITIONAL_KEYS.to_le_bytes());
    out.extend_from_slice(
        &(index_type | HAS_ADDITIONAL_KEYS | NEED_UPDATE_DICTIONARY).to_le_bytes(),
    );
    out.extend_from_slice(&(count as u64).to_le_bytes());
    string_to(out, b"");
    for key in &dictionary.keys {
        string_to(out, key);
    }
    out.extend_from_slice(&(order.len() as u64).to_le_bytes());
    let mut starts = Vec::with_capacity(counts.len());
    let mut sum = 0usize;
    for &n in counts {
        starts.push(sum);
        sum += n;
    }
    for &(part, row) in order {
        let index = dictionary.indexes[starts[part as usize] + row as usize];
        out.extend_from_slice(&index.to_le_bytes()[..width]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RowBinary pieces as one block, through their columns, unless `limit` refuses it.
    fn bounded(columns: &[(&str, &str)], pieces: &[Vec<u8>], limit: usize) -> Option<Vec<u8>> {
        let parts: Vec<EventColumns> = pieces
            .iter()
            .map(|piece| EventColumns::from_rowbinary(columns, piece))
            .collect::<Option<_>>()?;
        let parts: Vec<&EventColumns> = parts.iter().collect();
        super::block(columns, &parts, limit).map(|(block, _)| block)
    }

    fn block(columns: &[(&str, &str)], pieces: &[Vec<u8>]) -> Option<Vec<u8>> {
        bounded(columns, pieces, usize::MAX)
    }

    const COLUMNS: [(&str, &str); 5] = [
        ("ServiceName", "LowCardinality(String)"),
        ("EncodingId", "UInt64"),
        ("Timestamp", "DateTime64(9)"),
        ("TraceId", "FixedString(16)"),
        ("Str1", "String"),
    ];

    fn row(out: &mut Vec<u8>, service: &str, encoding: u64, time: i64, text: &str) {
        string_to(out, service.as_bytes());
        out.extend_from_slice(&encoding.to_le_bytes());
        out.extend_from_slice(&time.to_le_bytes());
        out.extend_from_slice(&[encoding as u8; 16]);
        string_to(out, text.as_bytes());
    }

    /// A Native block read back: each column's name, type and per-row values.
    fn read(block: &[u8]) -> Vec<(String, String, Vec<Vec<u8>>)> {
        let mut at = 0;
        let columns = read_leb128(block, &mut at).unwrap() as usize;
        let rows = read_leb128(block, &mut at).unwrap() as usize;
        let text = |at: &mut usize| {
            let len = read_leb128(block, at).unwrap() as usize;
            let value = block[*at..*at + len].to_vec();
            *at += len;
            value
        };
        let mut out = Vec::new();
        for _ in 0..columns {
            let name = String::from_utf8(text(&mut at)).unwrap();
            let type_name = String::from_utf8(text(&mut at)).unwrap();
            let values = match kind(&type_name).unwrap() {
                Kind::Fixed(n) => (0..rows)
                    .map(|_| {
                        at += n;
                        block[at - n..at].to_vec()
                    })
                    .collect(),
                Kind::Str => (0..rows).map(|_| text(&mut at)).collect(),
                Kind::LowCardinalityStr => {
                    let word = |at: &mut usize| {
                        *at += 8;
                        u64::from_le_bytes(block[*at - 8..*at].try_into().unwrap())
                    };
                    assert_eq!(word(&mut at), 1);
                    let flags = word(&mut at);
                    let width = [1, 2, 4][(flags & 0xff) as usize];
                    let keys: Vec<Vec<u8>> = (0..word(&mut at)).map(|_| text(&mut at)).collect();
                    assert_eq!(word(&mut at) as usize, rows);
                    (0..rows)
                        .map(|_| {
                            let mut index = [0u8; 4];
                            index[..width].copy_from_slice(&block[at..at + width]);
                            at += width;
                            keys[u32::from_le_bytes(index) as usize].clone()
                        })
                        .collect()
                }
            };
            out.push((name, type_name, values));
        }
        assert_eq!(at, block.len(), "nothing after the last column");
        out
    }

    #[test]
    fn oversized_or_ambiguous_blocks_are_refused() {
        assert!(block(&COLUMNS, &[vec![]]).is_none());
        let mut rows = Vec::new();
        row(&mut rows, "", 1, 0, "");
        let size = block(&COLUMNS, &[rows.clone()]).unwrap().len();
        assert!(bounded(&COLUMNS, &[rows.clone()], size).is_some());
        assert!(bounded(&COLUMNS, &[rows.clone()], size - 1).is_none());
        rows.splice(..1, [0x80; 9].into_iter().chain([2]));
        assert!(block(&COLUMNS, &[rows]).is_none());
        let mut future = Vec::new();
        row(&mut future, "", 1, 4_294_967_300_000_000_000, "");
        assert!(block(&COLUMNS, &[future]).is_none());
    }

    #[test]
    fn rows_come_out_by_column_in_the_tables_order() {
        let mut rows = Vec::new();
        row(&mut rows, "b", 1, 5, "x");
        row(&mut rows, "a", 2, 3, "yy");
        row(&mut rows, "a", 1, 4, "");
        row(&mut rows, "a", 1, TEN_SECONDS_NS + 1, "later bucket");
        row(&mut rows, "a", 3, 2, "z");
        let block = block(&COLUMNS, &[rows]).unwrap();
        let read = read(&block);
        let names: Vec<&str> = read.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(
            names,
            ["ServiceName", "EncodingId", "Timestamp", "TraceId", "Str1"]
        );
        let text = |values: &Vec<Vec<u8>>| -> Vec<String> {
            values
                .iter()
                .map(|v| String::from_utf8(v.clone()).unwrap())
                .collect()
        };
        assert_eq!(text(&read[0].2), ["a", "a", "a", "a", "b"]);
        let encodings: Vec<u64> = read[1]
            .2
            .iter()
            .map(|v| u64::from_le_bytes(v.as_slice().try_into().unwrap()))
            .collect();
        assert_eq!(
            encodings,
            [1, 2, 3, 1, 1],
            "within a 10 s bucket, by encoding"
        );
        assert_eq!(text(&read[4].2), ["", "yy", "z", "later bucket", "x"]);
        assert_eq!(read[3].2[1], vec![2u8; 16]);
    }

    #[test]
    fn a_leading_column_before_the_tables_own_leads_the_order() {
        const LED: [(&str, &str); 6] = [
            ("Owner", "LowCardinality(String)"),
            ("ServiceName", "LowCardinality(String)"),
            ("EncodingId", "UInt64"),
            ("Timestamp", "DateTime64(9)"),
            ("TraceId", "FixedString(16)"),
            ("Str1", "String"),
        ];
        let mut rows = Vec::new();
        for (owner, service, time) in [("y", "a", 1), ("x", "b", 2), ("y", "a", 0), ("x", "a", 3)] {
            string_to(&mut rows, owner.as_bytes());
            row(&mut rows, service, 1, time, "");
        }
        let read = read(&block(&LED, &[rows]).unwrap());
        let pairs: Vec<(Vec<u8>, Vec<u8>)> = read[0]
            .2
            .iter()
            .cloned()
            .zip(read[1].2.iter().cloned())
            .collect();
        let expected: Vec<(Vec<u8>, Vec<u8>)> = [("x", "a"), ("x", "b"), ("y", "a"), ("y", "a")]
            .iter()
            .map(|(o, s)| (o.as_bytes().to_vec(), s.as_bytes().to_vec()))
            .collect();
        assert_eq!(pairs, expected);
        assert_eq!(read[3].2[2], 0i64.to_le_bytes(), "then by time");
        assert_eq!(read[3].2[3], 1i64.to_le_bytes());
    }

    #[test]
    fn pieces_give_the_block_their_joined_rows_give() {
        let mut first = Vec::new();
        row(&mut first, "svc", 7, 9, "one");
        let mut second = Vec::new();
        row(&mut second, "svc", 7, 9, "two");
        row(&mut second, "other", 1, 1, "three");
        let joined = [first.clone(), second.clone()].concat();
        let apart = block(&COLUMNS, &[first, second]).unwrap();
        assert_eq!(apart, block(&COLUMNS, &[joined]).unwrap());
        let read = read(&apart);
        assert_eq!(
            read[4].2[1..],
            [b"one".to_vec(), b"two".to_vec()],
            "ties keep arrival order"
        );
    }

    #[test]
    fn rows_that_do_not_parse_are_refused() {
        let mut rows = Vec::new();
        row(&mut rows, "svc", 1, 1, "text");
        let cut = rows[..rows.len() - 1].to_vec();
        assert!(EventColumns::from_rowbinary(&COLUMNS, &cut).is_none());
        assert!(
            EventColumns::from_rowbinary(&[], &rows).is_none(),
            "no columns to read"
        );
        let none = EventColumns::from_rowbinary(&[], &[]).unwrap();
        assert_eq!(none.count(), 0);
        let unknown = [
            ("ServiceName", "LowCardinality(String)"),
            ("Tags", "Array(String)"),
        ];
        assert!(EventColumns::from_rowbinary(&unknown, &rows).is_none());
        let parts = EventColumns::from_rowbinary(&COLUMNS, &rows).unwrap();
        assert!(super::block(&unknown, &[&parts], usize::MAX).is_none());
        assert!(!supports(&COLUMNS[1..]), "no ServiceName");
    }

    #[test]
    fn a_dictionary_past_256_values_takes_wider_indexes() {
        let mut rows = Vec::new();
        for n in 0..300 {
            row(&mut rows, &format!("svc{n:03}"), 1, 1, "");
        }
        let read = read(&block(&COLUMNS, &[rows]).unwrap());
        assert_eq!(read[0].2.len(), 300);
        assert_eq!(read[0].2[299], b"svc299".to_vec());
    }

    #[test]
    fn columns_default_in_every_batch_are_left_out() {
        let mut empty = Vec::new();
        row(&mut empty, "svc", 0, 1, "");
        let parts = EventColumns::from_rowbinary(&COLUMNS, &empty).unwrap();
        let (block, kept) = super::block(&COLUMNS, &[&parts], usize::MAX).unwrap();
        assert_eq!(kept, [0, 1, 2], "the sort key stays, even at its default");
        let names: Vec<String> = read(&block).into_iter().map(|c| c.0).collect();
        assert_eq!(names, ["ServiceName", "EncodingId", "Timestamp"]);

        let mut text = Vec::new();
        row(&mut text, "svc", 0, 2, "set");
        let other = EventColumns::from_rowbinary(&COLUMNS, &text).unwrap();
        let (block, kept) = super::block(&COLUMNS, &[&parts, &other], usize::MAX).unwrap();
        assert_eq!(
            kept,
            [0, 1, 2, 4],
            "a column one batch sets is sent for every row"
        );
        assert_eq!(read(&block)[3].2, [b"".to_vec(), b"set".to_vec()]);
    }

    #[test]
    fn constant_and_prefix_columns_give_the_rows_they_stand_for() {
        let columns = [
            ("Tenant", "String"),
            ("ServiceName", "LowCardinality(String)"),
            ("EncodingId", "UInt64"),
            ("Timestamp", "DateTime64(9)"),
            ("Seed", "FixedString(4)"),
            ("Str1", "String"),
        ];
        let mut prefix = Vec::new();
        string_to(&mut prefix, b"tenant");
        let mut service = Vec::new();
        string_to(&mut service, b"svc");
        let mut texts = Vec::new();
        string_to(&mut texts, b"b");
        string_to(&mut texts, b"a");
        let data = [
            service.clone(),
            [7u64, 3].iter().flat_map(|n| n.to_le_bytes()).collect(),
            vec![0; 8],
            vec![1, 2, 3, 4],
            texts,
        ];
        let mut layout = Vec::new();
        let mut at = 0;
        for (index, column) in data.iter().enumerate() {
            let range = at..at + column.len();
            at = range.end;
            layout.push(match index {
                1 | 4 => Layout::Each(range),
                _ => Layout::Constant(range),
            });
        }
        let events = EventColumns::new(2, prefix.clone(), data.concat(), layout).unwrap();
        assert_eq!(
            events.values().nth(2),
            Some(Values::Default),
            "zero bytes are the default"
        );
        let mut rows = Vec::new();
        for (encoding, text) in [(7u64, b"b"), (3, b"a")] {
            rows.extend_from_slice(&prefix);
            rows.extend_from_slice(&service);
            rows.extend_from_slice(&encoding.to_le_bytes());
            rows.extend_from_slice(&[0; 8]);
            rows.extend_from_slice(&[1, 2, 3, 4]);
            string_to(&mut rows, text);
        }
        assert_eq!(events.to_rowbinary(&columns), rows);
        assert_eq!(events.rowbinary_len(&columns), Some(rows.len()));
        let parsed = EventColumns::from_rowbinary(&columns, &rows).unwrap();
        let built = super::block(&columns, &[&events], usize::MAX).unwrap();
        assert_eq!(
            built,
            super::block(&columns, &[&parsed], usize::MAX).unwrap()
        );
        let read = read(&built.0);
        assert_eq!(read[0].2, [b"tenant".to_vec(), b"tenant".to_vec()]);
        assert_eq!(read[5].2, [b"a".to_vec(), b"b".to_vec()]);
    }

    #[test]
    fn the_rowbinary_body_streams_the_rows_with_their_exact_length() {
        use http_body::Body as _;

        let mut pieces = Vec::new();
        for part in 0..3 {
            let mut rows = Vec::new();
            for n in 0..2_000 {
                row(&mut rows, "svc", n, n as i64, &format!("{part}-{n}"));
            }
            pieces.push(rows);
        }
        let header = b"header".to_vec();
        let parts = pieces
            .iter()
            .map(|piece| EventColumns::from_rowbinary(&COLUMNS, piece).unwrap())
            .collect();
        let body = Arc::new(RowBinary::new(header.clone(), COLUMNS.to_vec(), parts));
        let expected = [vec![header], pieces].concat().concat();
        assert!(expected.len() > 2 * FRAME_BYTES);
        for _ in 0..2 {
            let mut attempt = body.stream();
            assert_eq!(attempt.size_hint().exact(), Some(expected.len() as u64));
            let mut sent = Vec::new();
            let mut frames = 0;
            while let Some(frame) = attempt.next_frame() {
                assert!(frame.len() <= FRAME_BYTES);
                assert_eq!(frame.capacity(), FRAME_BYTES);
                sent.extend_from_slice(&frame);
                frames += 1;
            }
            assert!(frames > 2);
            assert!(attempt.is_end_stream());
            assert_eq!(sent, expected, "the same bytes every attempt");
        }
    }

    #[test]
    fn a_row_longer_than_a_frame_is_a_frame_of_its_own_at_its_length() {
        let wide = "w".repeat(3 * FRAME_BYTES);
        let mut rows = Vec::new();
        row(&mut rows, "svc", 1, 1, "before");
        let first = rows.len();
        row(&mut rows, "svc", 2, 2, &wide);
        let long = rows.len() - first;
        row(&mut rows, "svc", 3, 3, "after");
        let parts = vec![EventColumns::from_rowbinary(&COLUMNS, &rows).unwrap()];
        let body = Arc::new(RowBinary::new(Vec::new(), COLUMNS.to_vec(), parts));
        let mut attempt = body.stream();
        let frames: Vec<Vec<u8>> = std::iter::from_fn(|| attempt.next_frame()).collect();
        let lengths: Vec<usize> = frames.iter().map(Vec::len).collect();
        assert_eq!(lengths, [first, long, rows.len() - first - long]);
        assert_eq!(frames[1].capacity(), long, "allocated at the row's length");
        assert!(frames.iter().all(|f| f.capacity() <= FRAME_BYTES.max(long)));
        assert_eq!(frames.concat(), rows);
    }

    /// One HTTP request read by hand: its head, then up to `limit` bytes of its body, never past
    /// its `content-length`.
    async fn read_request(stream: &mut tokio::net::TcpStream, limit: usize) -> (String, Vec<u8>) {
        use tokio::io::AsyncReadExt;

        let mut buffer = Vec::new();
        let mut chunk = [0u8; 8192];
        let head_end = loop {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "the request ended inside its head");
            buffer.extend_from_slice(&chunk[..n]);
            if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
        };
        let head = String::from_utf8(buffer[..head_end].to_vec()).unwrap();
        let length: usize = head
            .to_ascii_lowercase()
            .lines()
            .find_map(|line| line.strip_prefix("content-length: ").map(str::to_string))
            .expect("a content-length")
            .trim()
            .parse()
            .unwrap();
        let limit = limit.min(length);
        let mut body = buffer[head_end..].to_vec();
        while body.len() < limit {
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(limit);
        (head, body)
    }

    #[tokio::test]
    async fn an_upload_cut_after_its_first_frame_is_sent_again_whole() {
        use tokio::io::AsyncWriteExt;

        let mut pieces = Vec::new();
        for (part, time) in [(0, 0), (1, 86_400_000_000_000i64)] {
            let mut rows = Vec::new();
            for n in 0..2_000 {
                row(&mut rows, "svc", n, time + n as i64, &format!("{part}-{n}"));
            }
            pieces.push(rows);
        }
        let header = crate::typed::names_and_types(&[], &COLUMNS);
        let parts = pieces
            .iter()
            .map(|piece| EventColumns::from_rowbinary(&COLUMNS, piece).unwrap())
            .collect();
        let body = Arc::new(RowBinary::new(header.clone(), COLUMNS.to_vec(), parts));
        let expected = [vec![header], pieces].concat().concat();
        assert!(expected.len() > 2 * FRAME_BYTES);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            let (_, cut) = read_request(&mut first, FRAME_BYTES + 1).await;
            drop(first);
            let (mut second, _) = listener.accept().await.unwrap();
            let (head, body) = read_request(&mut second, usize::MAX).await;
            second
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .await
                .unwrap();
            (cut.len(), head, body)
        });
        let client = reqwest::Client::new();
        let cut = client.post(&url).body(body.body()).send().await;
        assert!(cut.is_err(), "the first attempt is cut off");
        let whole = client.post(&url).body(body.body()).send().await.unwrap();
        assert!(whole.status().is_success());
        let (received, head, sent) = server.await.unwrap();
        assert_eq!(
            received,
            FRAME_BYTES + 1,
            "the first attempt got past its first frame"
        );
        assert!(head
            .to_ascii_lowercase()
            .contains(&format!("content-length: {}\r\n", expected.len())));
        assert_eq!(sent, expected, "the retry sends every row again, unchanged");
    }

    #[test]
    fn dense_events_fit_their_reservation() {
        let columns = &crate::typed::EVENT_COLUMNS;
        let count = 1_035;
        let mut row = vec![0; 228];
        row[0] = 3;
        row[1..4].copy_from_slice(b"svc");
        let rows = row.repeat(count);
        let parts = EventColumns::from_rowbinary(columns, &rows).unwrap();
        assert_eq!(parts.count(), count);
        let metadata = columns.len() * size_of::<Stored>();
        assert_eq!(parts.heap_bytes(), rows.len() + metadata);
        let extra = reservation(columns, &[&parts]).unwrap();
        let sorting = count * (size_of::<SortKey>() + 2 * size_of::<u32>());
        assert!(extra >= rows.len() + sorting);
        let (block, kept) = super::block(columns, &[&parts], usize::MAX).unwrap();
        assert_eq!(kept, [0, 1, 4]);
        assert_eq!(block.capacity(), block.len());
        assert!(block.capacity() <= extra);

        let kib = extra.div_ceil(1024);
        let pool = Arc::new(tokio::sync::Semaphore::new(kib));
        let room = pool.clone().try_acquire_many_owned(kib as u32).unwrap();
        let held = retain_body(room, block.capacity());
        assert_eq!(held.num_permits(), block.capacity().div_ceil(1024));
        assert_eq!(pool.available_permits(), kib - held.num_permits());
        drop(held);
        assert_eq!(pool.available_permits(), kib);
    }

    #[test]
    fn skewed_strings_and_disjoint_service_runs_fit_the_reservation() {
        let service = "z".repeat(4096);
        let wide = "x".repeat(128 * 1024);
        let mut rows = Vec::new();
        let name = service.as_str();
        for name in [name, name, "", "a", "", name] {
            row(&mut rows, name, 0, 1, "");
        }
        row(&mut rows, "a", 0, 1, &wide);
        let bytes = rows.len();
        let parts = EventColumns::from_rowbinary(&COLUMNS, &rows).unwrap();
        let extra = reservation(&COLUMNS, &[&parts]).unwrap();
        let block = block(&COLUMNS, &[rows]).unwrap();
        assert_eq!(block.len(), block.capacity());
        assert!(block.capacity() < bytes);
        assert!(block.capacity() <= extra);
        let decoded = read(&block);
        let services: Vec<_> = decoded[0].2.iter().map(Vec::as_slice).collect();
        let z = service.as_bytes();
        let expected: [&[u8]; 7] = [b"", b"", b"a", b"a", z, z, z];
        assert_eq!(services, expected);
        assert_eq!(decoded[3].2[3], wide.as_bytes());
    }

    #[test]
    fn reservation_refuses_unsupported_columns() {
        let mut rows = Vec::new();
        row(&mut rows, "svc", 1, 1, "text");
        let parts = EventColumns::from_rowbinary(&COLUMNS, &rows).unwrap();
        assert!(reservation(&COLUMNS, &[&parts]).is_some());
        assert!(reservation(&COLUMNS[1..], &[&parts]).is_none());
        let mut unsupported = COLUMNS;
        unsupported[4].1 = "Array(String)";
        assert!(reservation(&unsupported, &[&parts]).is_none());
    }
}
