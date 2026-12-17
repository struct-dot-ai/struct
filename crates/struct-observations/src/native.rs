//! One combined group's event rows as a ClickHouse `Native` block, sorted by the events table's
//! sort key, for [`crate::combine`]'s direct inserts.
//!
//! The rows arrive in RowBinary, as [`crate::typed`] writes them. Each value has the same bytes in
//! both formats, so the block is the rows' values regrouped by column, in sorted row order.
//! ClickHouse then reads each column without parsing rows and finds the block already in its
//! table's order, so it writes the part without sorting it.
//! `LowCardinality(String)` is sent as a dictionary of the distinct values and one index per row.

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

/// Whether every column of `columns` can be sent as a [`bounded_block`], and the sort key's columns are
/// among them.
pub fn supports(columns: &[(&str, &str)]) -> bool {
    columns.iter().all(|(_, t)| kind(t).is_some())
        && ["ServiceName", "EncodingId", "Timestamp"]
            .iter()
            .all(|name| columns.iter().any(|(n, _)| n == name))
}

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

fn string_to(out: &mut Vec<u8>, text: &[u8]) {
    leb128(out, text.len() as u64);
    out.extend_from_slice(text);
}

/// The width of the sort key's time bucket: `toStartOfInterval(Timestamp, 10 s)`.
const TEN_SECONDS_NS: i64 = 10_000_000_000;

type SortKey = (u32, u32, i64, u64, i64, u32);

/// Heap bytes in addition to the already reserved RowBinary rows. Until parsing finishes the
/// input owns those permits. After dropping the input, the column payloads (at most `rows` bytes)
/// can use them instead. The extra reservation covers those payloads during parsing and the
/// output afterwards, plus all the smaller arrays even if their lifetimes overlap.
///
/// Every vector is sized before filling, and both sorts are in-place. Bound the row count from
/// the wire itself, including one length byte even for an empty string. No allocation or guess
/// about the distribution of string lengths or distinct services is needed for admission.
pub(crate) fn reservation(columns: &[(&str, &str)], rows: usize, pieces: usize) -> Option<usize> {
    if !supports(columns) || rows > u32::MAX as usize {
        return None;
    }
    let mut minimum = 0usize;
    let mut per_row = size_of::<SortKey>() + size_of::<u32>(); // keys and permutation
    let mut dictionaries = 0usize;
    for &(name, ty) in columns {
        let kind = kind(ty)?;
        let width = match kind {
            Kind::Fixed(n) => n,
            Kind::Str | Kind::LowCardinalityStr => {
                per_row = per_row.checked_add(size_of::<u32>())?; // string ends
                1
            }
        };
        minimum = minimum.checked_add(width)?;
        if kind == Kind::LowCardinalityStr || name == "ServiceName" {
            dictionaries = dictionaries.checked_add(1)?;
        }
    }
    // At most one key and one dictionary index per row.
    per_row = per_row.checked_add(dictionaries.checked_mul(2 * size_of::<u32>())?)?;
    let count = rows.checked_div(minimum)?;
    let metadata = size_of::<(&str, &str)>()
        + size_of::<Kind>()
        + size_of::<StringLengths>()
        + size_of::<Column>();
    let bytes = output_bound(columns, rows, count)?
        .checked_add(count.checked_mul(per_row)?)?
        .checked_add(columns.len().checked_mul(metadata)?)?
        .checked_add(pieces.checked_mul(size_of::<Vec<u8>>())?)?;
    (bytes <= isize::MAX as usize).then_some(bytes)
}

/// Release the workspace and retain the allocation that Bytes takes over, including any spare
/// capacity. The caller keeps this permit with the group until its last attempt finishes.
pub(crate) fn retain_body(mut room: OwnedSemaphorePermit, capacity: usize) -> OwnedSemaphorePermit {
    room.split(capacity.div_ceil(1024))
        .expect("the reservation includes the entire Native buffer")
}

/// The rows already include every string's length prefix. A dictionary uses at most those same
/// bytes for its nonempty keys, plus the default empty key, four u64 words and up to four bytes
/// per index. Allow ten bytes for each header varint.
fn output_bound(columns: &[(&str, &str)], rows: usize, count: usize) -> Option<usize> {
    let mut bytes = rows.checked_add(20)?;
    for &(name, ty) in columns {
        bytes = bytes.checked_add(20 + name.len())?.checked_add(ty.len())?;
        if ty == "LowCardinality(String)" {
            bytes = bytes.checked_add(33)?.checked_add(count.checked_mul(4)?)?;
        }
    }
    Some(bytes)
}

/// One column in arrival order. All offsets fit in u32 because the entire input does.
struct Column {
    data: Vec<u8>,
    ends: Vec<u32>,
    wire: usize,
    dictionary: Option<Dictionary>,
}

impl Column {
    fn string(&self, row: usize) -> &[u8] {
        let start = if row == 0 { 0 } else { self.ends[row - 1] };
        &self.data[start as usize..self.ends[row] as usize]
    }

    fn fixed8(&self, row: usize) -> [u8; 8] {
        let mut value = [0u8; 8];
        value.copy_from_slice(&self.data[row * 8..row * 8 + 8]);
        value
    }
}

/// `pieces` (whole RowBinary rows of `columns`, in that order) as one Native block, sorted by
/// `(ServiceName, toStartOfInterval(Timestamp, 10 s), EncodingId, Timestamp)`, the events table's
/// `ORDER BY`, after a leading `LowCardinality(String)` column a writer puts before the table's
/// own ([`crate::typed::Prefix`]), which then leads the table's key. Ties keep arrival order. Unsupported or malformed rows come back unchanged.
pub(crate) fn bounded_block(
    columns: &[(&str, &str)],
    pieces: Vec<Vec<u8>>,
    limit: usize,
) -> Result<Vec<u8>, Vec<Vec<u8>>> {
    if !supports(columns) {
        return Err(pieces);
    }
    let mut kinds = Vec::with_capacity(columns.len());
    for &(_, ty) in columns {
        kinds.push(kind(ty).expect("supports() checked each type"));
    }
    let Some((mut parsed, count, rows)) = parse(&kinds, &pieces) else {
        return Err(pieces);
    };
    if count == 0 {
        return Err(pieces);
    }
    // The default second-interval result uses UInt32 seconds. Avoid promising
    // sorted Native data if a bucket could wrap in ClickHouse.
    for ((name, ty), column) in columns.iter().zip(&parsed) {
        if *name == "Timestamp" && *ty == "DateTime64(9)" {
            for row in 0..count {
                let nanos = i64::from_le_bytes(column.fixed8(row));
                let seconds = nanos.div_euclid(TEN_SECONDS_NS) * 10;
                if u32::try_from(seconds).is_err() {
                    return Err(pieces);
                }
            }
        }
    }
    // Size the retained buffer from the actual dictionaries. In particular a long service
    // repeated in every row only needs to be held once while waiting for ClickHouse.
    let mut capacity = rows + varint_len(columns.len()) + varint_len(count);
    for ((column, kind), (name, ty)) in parsed.iter_mut().zip(&kinds).zip(columns) {
        capacity += varint_len(name.len()) + name.len() + varint_len(ty.len()) + ty.len();
        if *kind == Kind::LowCardinalityStr || (*name == "ServiceName" && *kind == Kind::Str) {
            let dictionary = Dictionary::new(column, count);
            if *kind == Kind::LowCardinalityStr {
                capacity = capacity - column.wire + dictionary.bytes;
            }
            column.dictionary = Some(dictionary);
        }
    }
    if capacity > limit {
        return Err(pieces);
    }
    drop(pieces);
    let order = sort_order(columns, &kinds, &parsed, count);
    let mut out = Vec::with_capacity(capacity);
    leb128(&mut out, kinds.len() as u64);
    leb128(&mut out, count as u64);
    for (((name, type_name), kind), column) in columns.iter().zip(&kinds).zip(parsed) {
        string_to(&mut out, name.as_bytes());
        string_to(&mut out, type_name.as_bytes());
        match kind {
            Kind::Fixed(n) => {
                for &row in &order {
                    let at = row as usize * n;
                    out.extend_from_slice(&column.data[at..at + n]);
                }
            }
            Kind::Str => {
                for &row in &order {
                    string_to(&mut out, column.string(row as usize));
                }
            }
            Kind::LowCardinalityStr => low_cardinality(&mut out, &order, &column),
        }
    }
    debug_assert_eq!(out.capacity(), capacity);
    debug_assert_eq!(out.len(), out.capacity());
    Ok(out)
}

#[derive(Default)]
struct StringLengths {
    skip: usize,
    data: usize,
    wire: usize,
}

/// Measure first so even a single very wide string column needs no reallocations. Skip each
/// run of fixed-width columns in one step. The first pass only reads the string lengths.
fn parse(kinds: &[Kind], pieces: &[Vec<u8>]) -> Option<(Vec<Column>, usize, usize)> {
    let mut strings = Vec::with_capacity(kinds.len());
    let mut skip = 0usize;
    for kind in kinds {
        match kind {
            Kind::Fixed(n) => skip = skip.checked_add(*n)?,
            _ => {
                strings.push(StringLengths {
                    skip,
                    ..StringLengths::default()
                });
                skip = 0;
            }
        }
    }
    let mut count = 0usize;
    let mut rows = 0usize;
    for piece in pieces {
        rows = rows.checked_add(piece.len())?;
        u32::try_from(rows).ok()?;
        let mut at = 0usize;
        while at < piece.len() {
            for string in &mut strings {
                at = at.checked_add(string.skip)?;
                let start = at;
                let n = usize::try_from(read_leb128(piece, &mut at)?).ok()?;
                at = at.checked_add(n)?;
                if at > piece.len() {
                    return None;
                }
                string.data += n;
                string.wire += at - start;
            }
            at = at.checked_add(skip)?;
            if at > piece.len() {
                return None;
            }
            count += 1;
        }
    }
    let mut strings = strings.into_iter();
    let mut columns = Vec::with_capacity(kinds.len());
    for kind in kinds {
        let (length, wire, ends) = match kind {
            Kind::Fixed(n) => (n * count, n * count, Vec::new()),
            _ => {
                let string = strings.next()?;
                (string.data, string.wire, Vec::with_capacity(count))
            }
        };
        columns.push(Column {
            data: Vec::with_capacity(length),
            ends,
            wire,
            dictionary: None,
        });
    }
    for piece in pieces {
        let mut at = 0usize;
        while at < piece.len() {
            for (column, kind) in columns.iter_mut().zip(kinds) {
                let n = match kind {
                    Kind::Fixed(n) => *n,
                    _ => {
                        let n = usize::try_from(read_leb128(piece, &mut at)?).ok()?;
                        column.ends.push((column.data.len() + n) as u32);
                        n
                    }
                };
                column.data.extend_from_slice(&piece[at..at + n]);
                at += n;
            }
        }
    }
    Some((columns, count, rows))
}

/// A service's dictionary index is also its sort rank. Sort just the starts of runs (usually
/// one per batch or fewer), then reuse their buffer for the distinct nonempty keys. Index zero
/// always denotes the empty string. There are no hash tables or allocating stable sorts.
struct Dictionary {
    keys: Vec<u32>,
    indexes: Vec<u32>,
    bytes: usize,
}

impl Dictionary {
    fn new(column: &Column, count: usize) -> Self {
        let mut keys = Vec::with_capacity(count);
        let mut previous = None;
        for row in 0..count {
            let value = column.string(row);
            if previous != Some(value) {
                keys.push(row as u32);
                previous = Some(value);
            }
        }
        keys.sort_unstable_by_key(|&row| column.string(row as usize));
        let mut indexes = vec![u32::MAX; count];
        let mut distinct = 0;
        let mut bytes = 33; // four u64 words and the empty key
        let mut last: &[u8] = b"";
        keys.retain(|&row| {
            let value = column.string(row as usize);
            let new = value != last;
            if new {
                distinct += 1;
                bytes += varint_len(value.len()) + value.len();
                last = value;
            }
            indexes[row as usize] = distinct;
            new
        });
        let mut rank = 0;
        for index in &mut indexes {
            if *index == u32::MAX {
                *index = rank;
            } else {
                rank = *index;
            }
        }
        let (_, width) = Self::index_type(keys.len() + 1);
        Self {
            keys,
            indexes,
            bytes: bytes + count * width,
        }
    }

    fn index_type(count: usize) -> (u64, usize) {
        match count {
            0..=0x100 => (0, 1),
            0x101..=0x1_0000 => (1, 2),
            _ => (2, 4),
        }
    }
}

/// The rows' order under the events table's sort key.
fn sort_order(
    columns: &[(&str, &str)],
    kinds: &[Kind],
    parsed: &[Column],
    count: usize,
) -> Vec<u32> {
    let position = |name: &str| {
        columns
            .iter()
            .position(|(n, _)| *n == name)
            .expect("supports() found the sort key's columns")
    };
    let service = &parsed[position("ServiceName")].dictionary;
    // A writer's leading column, before the table's own, leads its sort key too.
    let leading = (position("ServiceName") > 0)
        .then(|| parsed[0].dictionary.as_ref())
        .flatten();
    let encoding = &parsed[position("EncodingId")];
    let timestamp = &parsed[position("Timestamp")];
    let fixed8 = |name: &str| kinds[position(name)] == Kind::Fixed(8);
    let (by_time, by_encoding) = (fixed8("Timestamp"), fixed8("EncodingId"));
    let mut keys: Vec<SortKey> = (0..count)
        .map(|row| {
            let time = if by_time {
                i64::from_le_bytes(timestamp.fixed8(row))
            } else {
                0
            };
            let encoding = if by_encoding {
                u64::from_le_bytes(encoding.fixed8(row))
            } else {
                0
            };
            (
                leading.map_or(0, |d| d.indexes[row]),
                service.as_ref().map_or(0, |d| d.indexes[row]),
                time.div_euclid(TEN_SECONDS_NS),
                encoding,
                time,
                row as u32,
            )
        })
        .collect();
    if !keys.windows(2).all(|pair| pair[0] <= pair[1]) {
        keys.sort_unstable();
    }
    let mut order = Vec::with_capacity(count);
    order.extend(keys.iter().map(|key| key.5));
    order
}

/// One `LowCardinality(String)` column as ClickHouse's Native format writes it: the keys'
/// serialisation version (shared dictionaries with additional keys), then the index type with
/// "has additional keys" and "update dictionary" set, the dictionary (the empty string first, the
/// column's default), and one index per row, as narrow as the dictionary allows.
fn low_cardinality(out: &mut Vec<u8>, order: &[u32], column: &Column) {
    const SHARED_DICTIONARIES_WITH_ADDITIONAL_KEYS: u64 = 1;
    const HAS_ADDITIONAL_KEYS: u64 = 1 << 9;
    const NEED_UPDATE_DICTIONARY: u64 = 1 << 10;
    let dictionary = column.dictionary.as_ref().expect("dictionary column");
    let count = dictionary.keys.len() + 1;
    let (index_type, width) = Dictionary::index_type(count);
    out.extend_from_slice(&SHARED_DICTIONARIES_WITH_ADDITIONAL_KEYS.to_le_bytes());
    out.extend_from_slice(
        &(index_type | HAS_ADDITIONAL_KEYS | NEED_UPDATE_DICTIONARY).to_le_bytes(),
    );
    out.extend_from_slice(&(count as u64).to_le_bytes());
    string_to(out, b"");
    for &row in &dictionary.keys {
        string_to(out, column.string(row as usize));
    }
    out.extend_from_slice(&(order.len() as u64).to_le_bytes());
    for &row in order {
        let index = dictionary.indexes[row as usize];
        out.extend_from_slice(&index.to_le_bytes()[..width]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(columns: &[(&str, &str)], pieces: Vec<Vec<u8>>) -> Result<Vec<u8>, Vec<Vec<u8>>> {
        bounded_block(columns, pieces, usize::MAX)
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
    fn oversized_or_ambiguous_blocks_return_the_original_rows() {
        assert!(block(&COLUMNS, vec![vec![]]).is_err());
        let mut rows = Vec::new();
        row(&mut rows, "", 1, 0, "");
        let size = block(&COLUMNS, vec![rows.clone()]).unwrap().len();
        assert!(bounded_block(&COLUMNS, vec![rows.clone()], size).is_ok());
        assert_eq!(
            bounded_block(&COLUMNS, vec![rows.clone()], size - 1),
            Err(vec![rows.clone()])
        );
        rows.splice(..1, [0x80; 9].into_iter().chain([2]));
        assert_eq!(block(&COLUMNS, vec![rows.clone()]), Err(vec![rows]));
        let mut future = Vec::new();
        row(&mut future, "", 1, 4_294_967_300_000_000_000, "");
        assert_eq!(block(&COLUMNS, vec![future.clone()]), Err(vec![future]));
    }

    #[test]
    fn rows_come_out_by_column_in_the_tables_order() {
        let mut rows = Vec::new();
        row(&mut rows, "b", 1, 5, "x");
        row(&mut rows, "a", 2, 3, "yy");
        row(&mut rows, "a", 1, 4, "");
        row(&mut rows, "a", 1, TEN_SECONDS_NS + 1, "later bucket");
        row(&mut rows, "a", 3, 2, "z");
        let block = block(&COLUMNS, vec![rows]).unwrap();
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
        let read = read(&block(&LED, vec![rows]).unwrap());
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
        let apart = block(&COLUMNS, vec![first, second]).unwrap();
        assert_eq!(apart, block(&COLUMNS, vec![joined]).unwrap());
        let read = read(&apart);
        assert_eq!(
            read[4].2[1..],
            [b"one".to_vec(), b"two".to_vec()],
            "ties keep arrival order"
        );
    }

    #[test]
    fn rows_that_do_not_parse_come_back_unchanged() {
        let mut rows = Vec::new();
        row(&mut rows, "svc", 1, 1, "text");
        let cut = rows[..rows.len() - 1].to_vec();
        assert_eq!(block(&COLUMNS, vec![cut.clone()]), Err(vec![cut]));
        let unknown = [
            ("ServiceName", "LowCardinality(String)"),
            ("Tags", "Array(String)"),
        ];
        assert!(block(&unknown, vec![rows.clone()]).is_err());
        assert!(!supports(&COLUMNS[1..]), "no ServiceName");
    }

    #[test]
    fn a_dictionary_past_256_values_takes_wider_indexes() {
        let mut rows = Vec::new();
        for n in 0..300 {
            row(&mut rows, &format!("svc{n:03}"), 1, 1, "");
        }
        let read = read(&block(&COLUMNS, vec![rows]).unwrap());
        assert_eq!(read[0].2.len(), 300);
        assert_eq!(read[0].2[299], b"svc299".to_vec());
    }

    #[test]
    fn dense_events_reserve_scratch_and_retain_the_larger_native_body() {
        let columns = &crate::typed::EVENT_COLUMNS;
        // One empty service, 216 fixed bytes, eight empty string slots per row. The Native
        // dictionary and row count push this particular batch across a KiB boundary.
        let count = 1_035;
        let rows = vec![0; 225 * count];
        let input = crate::typed::names_and_types(&[], columns).len() + rows.len();
        let extra = reservation(columns, rows.len(), 1).unwrap();
        let offsets = 9 * count * size_of::<u32>();
        let sorting = count * (size_of::<SortKey>() + 3 * size_of::<u32>());
        assert!(extra >= rows.len() + offsets + sorting);
        let block = block(columns, vec![rows]).unwrap();
        assert_eq!(block.len(), input + 35);
        assert_eq!(block.capacity(), block.len());
        assert!(block.len().div_ceil(1024) > input.div_ceil(1024));

        let kib = extra.div_ceil(1024);
        let pool = std::sync::Arc::new(tokio::sync::Semaphore::new(kib));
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
        let extra = reservation(&COLUMNS, bytes, 1).unwrap();
        let block = block(&COLUMNS, vec![rows]).unwrap();
        assert_eq!(block.len(), block.capacity());
        assert!(block.capacity() < bytes);
        assert!(block.capacity() <= extra);
        let decoded = read(&block);
        let services: Vec<_> = decoded[0].2.iter().map(Vec::as_slice).collect();
        let z = service.as_bytes();
        let expected: [&[u8]; 7] = [b"", b"", b"a", b"a", z, z, z];
        assert_eq!(services, expected);
        assert_eq!(decoded[4].2[3], wide.as_bytes());
    }

    #[test]
    fn reservation_refuses_overflow_and_unsupported_columns() {
        assert!(reservation(&COLUMNS, usize::MAX, 1).is_none());
        assert!(reservation(&COLUMNS, 100, usize::MAX).is_none());
        assert!(reservation(&COLUMNS[1..], 100, 1).is_none());
        let mut unsupported = COLUMNS;
        unsupported[4].1 = "Array(String)";
        assert!(reservation(&unsupported, 100, 1).is_none());
    }
}
