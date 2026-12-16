//! One combined group's event rows as a ClickHouse `Native` block, sorted by the events table's
//! sort key, for [`crate::combine`]'s direct inserts.
//!
//! The rows arrive in RowBinary, as [`crate::typed`] writes them. Each value has the same bytes in
//! both formats, so the block is the rows' values regrouped by column, in sorted row order.
//! ClickHouse then reads each column without parsing rows and finds the block already in its
//! table's order, so it writes the part without sorting it.
//! `LowCardinality(String)` is sent as a dictionary of the distinct values and one index per row.

use std::collections::HashMap;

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

fn read_leb128(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0;
    loop {
        let byte = *bytes.get(*at)?;
        *at += 1;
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

/// One column's values in arrival order: fixed widths back to back, or strings without their
/// length prefixes plus each one's end.
struct Column {
    data: Vec<u8>,
    ends: Vec<usize>,
}

impl Column {
    fn string(&self, row: usize) -> &[u8] {
        let start = if row == 0 { 0 } else { self.ends[row - 1] };
        &self.data[start..self.ends[row]]
    }

    fn fixed8(&self, row: usize) -> [u8; 8] {
        let mut value = [0u8; 8];
        value.copy_from_slice(&self.data[row * 8..row * 8 + 8]);
        value
    }
}

/// `pieces` (whole RowBinary rows of `columns`, in that order) as one Native block, sorted by
/// `(ServiceName, toStartOfInterval(Timestamp, 10 s), EncodingId, Timestamp)`, the events table's
/// `ORDER BY`; rows equal in all four keep their arrival order, so the same rows always give the
/// same block. Each value is copied into its column, and each piece is freed once read; each
/// column is freed once written. When a column's type is not supported or the rows do not parse,
/// the pieces come back unchanged.
pub fn block(columns: &[(&str, &str)], pieces: Vec<Vec<u8>>) -> Result<Vec<u8>, Vec<Vec<u8>>> {
    if !supports(columns) {
        return Err(pieces);
    }
    let kinds: Vec<Kind> = columns.iter().filter_map(|(_, t)| kind(t)).collect();
    let Some((parsed, count)) = parse(&kinds, &pieces) else {
        return Err(pieces);
    };
    drop(pieces);
    let mut parsed: Vec<Option<Column>> = parsed.into_iter().map(Some).collect();
    let order = sort_order(columns, &kinds, &parsed, count);
    let total: usize = parsed.iter().flatten().map(|c| c.data.len()).sum();
    let mut out = Vec::with_capacity(total + 5 * count + 4096);
    leb128(&mut out, kinds.len() as u64);
    leb128(&mut out, count as u64);
    for (index, ((name, type_name), kind)) in columns.iter().zip(&kinds).enumerate() {
        string_to(&mut out, name.as_bytes());
        string_to(&mut out, type_name.as_bytes());
        let column = parsed[index].take().expect("each column is written once");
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
    Ok(out)
}

/// Each column's values from `pieces`, and how many rows they hold; `None` when the rows do not
/// parse as whole rows of `kinds`.
fn parse(kinds: &[Kind], pieces: &[Vec<u8>]) -> Option<(Vec<Column>, usize)> {
    let total: usize = pieces.iter().map(Vec::len).sum();
    let mut columns: Vec<Column> = kinds
        .iter()
        .map(|_| Column {
            data: Vec::with_capacity(total / kinds.len().max(1) + 64),
            ends: Vec::new(),
        })
        .collect();
    let mut count = 0usize;
    for piece in pieces {
        let mut at = 0usize;
        while at < piece.len() {
            for (column, kind) in columns.iter_mut().zip(kinds) {
                match kind {
                    Kind::Fixed(n) => {
                        column
                            .data
                            .extend_from_slice(piece.get(at..at.checked_add(*n)?)?);
                        at += n;
                    }
                    Kind::Str | Kind::LowCardinalityStr => {
                        let len = usize::try_from(read_leb128(piece, &mut at)?).ok()?;
                        column
                            .data
                            .extend_from_slice(piece.get(at..at.checked_add(len)?)?);
                        column.ends.push(column.data.len());
                        at += len;
                    }
                }
            }
            count += 1;
        }
    }
    u32::try_from(count).ok()?;
    Some((columns, count))
}

/// The rows' order under the events table's sort key.
fn sort_order(
    columns: &[(&str, &str)],
    kinds: &[Kind],
    parsed: &[Option<Column>],
    count: usize,
) -> Vec<u32> {
    let position = |name: &str| {
        columns
            .iter()
            .position(|(n, _)| *n == name)
            .expect("supports() found the sort key's columns")
    };
    let column = |name: &str| parsed[position(name)].as_ref().expect("not yet written");
    let (service, encoding, timestamp) = (
        column("ServiceName"),
        column("EncodingId"),
        column("Timestamp"),
    );
    let fixed8 = |name: &str| kinds[position(name)] == Kind::Fixed(8);
    let service_is_string = !matches!(kinds[position("ServiceName")], Kind::Fixed(_));
    // Each service's rank by name; a fixed-width service column (never the table's) keeps one rank.
    let mut rank_of: Vec<u32> = vec![0; count];
    if service_is_string {
        let mut names: Vec<&[u8]> = Vec::new();
        let mut lookup: HashMap<&[u8], u32> = HashMap::new();
        for (row, slot) in rank_of.iter_mut().enumerate() {
            let value = service.string(row);
            *slot = *lookup.entry(value).or_insert_with(|| {
                names.push(value);
                (names.len() - 1) as u32
            });
        }
        let mut by_name: Vec<u32> = (0..names.len() as u32).collect();
        by_name.sort_by(|a, b| names[*a as usize].cmp(names[*b as usize]));
        let mut rank = vec![0u32; names.len()];
        for (r, index) in by_name.iter().enumerate() {
            rank[*index as usize] = r as u32;
        }
        for slot in &mut rank_of {
            *slot = rank[*slot as usize];
        }
    }
    let (by_time, by_encoding) = (fixed8("Timestamp"), fixed8("EncodingId"));
    let mut keys: Vec<(u32, i64, u64, i64, u32)> = (0..count)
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
                rank_of[row],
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
    keys.into_iter().map(|key| key.4).collect()
}

/// One `LowCardinality(String)` column as ClickHouse's Native format writes it: the keys'
/// serialisation version (shared dictionaries with additional keys), then the index type with
/// "has additional keys" and "update dictionary" set, the dictionary (the empty string first, the
/// column's default), and one index per row, as narrow as the dictionary allows.
fn low_cardinality(out: &mut Vec<u8>, order: &[u32], column: &Column) {
    const SHARED_DICTIONARIES_WITH_ADDITIONAL_KEYS: u64 = 1;
    const HAS_ADDITIONAL_KEYS: u64 = 1 << 9;
    const NEED_UPDATE_DICTIONARY: u64 = 1 << 10;
    let mut keys: Vec<&[u8]> = vec![b""];
    let mut lookup: HashMap<&[u8], u32> = HashMap::from([(&b""[..], 0)]);
    let mut indexes: Vec<u32> = Vec::with_capacity(order.len());
    let mut last: Option<(&[u8], u32)> = None;
    for &row in order {
        let value = column.string(row as usize);
        let index = match last {
            Some((previous, index)) if previous == value => index,
            _ => {
                let next = keys.len() as u32;
                *lookup.entry(value).or_insert_with(|| {
                    keys.push(value);
                    next
                })
            }
        };
        indexes.push(index);
        last = Some((value, index));
    }
    let (index_type, width) = match keys.len() {
        0..=0x100 => (0u64, 1usize),
        0x101..=0x1_0000 => (1, 2),
        _ => (2, 4),
    };
    out.extend_from_slice(&SHARED_DICTIONARIES_WITH_ADDITIONAL_KEYS.to_le_bytes());
    out.extend_from_slice(
        &(index_type | HAS_ADDITIONAL_KEYS | NEED_UPDATE_DICTIONARY).to_le_bytes(),
    );
    out.extend_from_slice(&(keys.len() as u64).to_le_bytes());
    for key in &keys {
        string_to(out, key);
    }
    out.extend_from_slice(&(indexes.len() as u64).to_le_bytes());
    for index in indexes {
        out.extend_from_slice(&index.to_le_bytes()[..width]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
