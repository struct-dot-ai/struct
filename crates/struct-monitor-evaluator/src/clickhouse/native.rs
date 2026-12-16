//! ClickHouse's Native format, read as clickhouse-connect 1.x reads it for the Python reader, into the
//! values that reader hands Struct QL.
//!
//! **Why Native.** The Python reader asks for it (`<sql>\n FORMAT Native`, `client_protocol_version`
//! 54405), so this reader sends the same query text: an error ClickHouse words from the query (a
//! syntax error quotes its tail, `FORMAT Native` included) reads the same, character for character,
//! and the server runs the same output path. It is also exact: integers of every width, floats to the
//! bit (a `Float32` widened as Python widens it), `DateTime64` ticks and `Decimal` digits.
//!
//! **What each type becomes** (clickhouse-connect's value, then the replay fixtures' encoding):
//! integers `Int` (`UInt64` past 2^53 and the 128/256-bit types too, while they fit an `i128`); floats
//! `Float`, NaN and infinities kept; `Bool` `Bool`; `String` `Str`, or the bytes in lowercase hex when
//! they aren't UTF-8 (clickhouse-connect's fallback); `Decimal` `Decimal`, as `str(Decimal)` writes it;
//! `DateTime` and `DateTime64` `DateTime`, floored to the microsecond whatever the column's time zone;
//! `UUID`, `IPv4` and `IPv6` `Str`, as Python's `str()` writes them; `Enum8`/`Enum16` the name `Str`
//! (`Null` for a value without one); `Nullable` `Null`; `LowCardinality` and `SimpleAggregateFunction`
//! their inner type; `Array` and an unnamed `Tuple` `Array`; a `Map` and a named `Tuple` `Map` (a
//! repeated key keeps its first place and its last value, as a Python dict does). A row's columns are
//! a dict too: a repeated column name keeps its first place and its last value.
//!
//! Struct QL has no value for `Date`, `FixedString` (bytes in Python) or the other types, and its reads
//! never select them: a column of one fails the read, naming the type.

use std::net::Ipv4Addr;

use struct_ql::{Row, RowValue, Timestamp};

/// clickhouse-connect's `PROTOCOL_VERSION_WITH_LOW_CARD`: each block starts with its 8-byte info and
/// `LowCardinality` columns arrive as dictionaries.
pub const PROTOCOL_VERSION: u32 = 54_405;
/// Nesting deeper than this in a type name is refused rather than followed.
const MAX_DEPTH: usize = 32;

/// Why an answer could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodeError(pub String);

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn fail<T>(message: impl Into<String>) -> Result<T, DecodeError> {
    Err(DecodeError(message.into()))
}

/// A column type, as the reader needs it.
#[derive(Clone, Debug, PartialEq)]
pub enum ColumnType {
    Int {
        bytes: usize,
        signed: bool,
    },
    Float32,
    Float64,
    Bool,
    String,
    Decimal {
        precision: u32,
        scale: u32,
    },
    DateTime,
    DateTime64 {
        scale: u32,
    },
    Uuid,
    Ipv4,
    Ipv6,
    Enum {
        bytes: usize,
        names: Vec<(i64, String)>,
    },
    Nothing,
    Nullable(Box<ColumnType>),
    LowCardinality(Box<ColumnType>),
    Array(Box<ColumnType>),
    Tuple {
        elements: Vec<ColumnType>,
        names: Option<Vec<String>>,
    },
    Map(Box<ColumnType>, Box<ColumnType>),
    /// A type Struct QL has no value for, by its name: a column of it with rows fails the read.
    Unsupported(String),
}

impl ColumnType {
    /// The type `text` names, as ClickHouse writes type names.
    pub fn parse(text: &str) -> Result<ColumnType, DecodeError> {
        let mut parser = TypeParser { text, at: 0 };
        let parsed = parser.column_type(0)?;
        parser.spaces();
        if parser.at != text.len() {
            return fail(format!("unexpected text after the type in {text:?}"));
        }
        Ok(parsed)
    }
}

struct TypeParser<'a> {
    text: &'a str,
    at: usize,
}

impl TypeParser<'_> {
    fn rest(&self) -> &str {
        self.text.get(self.at..).unwrap_or("")
    }

    fn spaces(&mut self) {
        while self.rest().starts_with(' ') {
            self.at += 1;
        }
    }

    fn eat(&mut self, token: &str) -> bool {
        self.spaces();
        if self.rest().starts_with(token) {
            self.at += token.len();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, token: &str) -> Result<(), DecodeError> {
        if self.eat(token) {
            Ok(())
        } else {
            fail(format!(
                "expected {token:?} at {} in {:?}",
                self.at, self.text
            ))
        }
    }

    fn identifier(&mut self) -> Result<String, DecodeError> {
        self.spaces();
        if self.rest().starts_with('`') {
            return self.quoted('`');
        }
        let length = self
            .rest()
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(self.rest().len());
        if length == 0 {
            return fail(format!("expected a name at {} in {:?}", self.at, self.text));
        }
        let name = self.rest()[..length].to_string();
        self.at += length;
        Ok(name)
    }

    /// A quoted string (`'...'` or `` `...` ``), with ClickHouse's backslash escapes.
    fn quoted(&mut self, quote: char) -> Result<String, DecodeError> {
        self.spaces();
        let mut chars = self.rest().char_indices();
        match chars.next() {
            Some((_, c)) if c == quote => {}
            _ => return fail(format!("expected a quoted name in {:?}", self.text)),
        }
        let mut out = String::new();
        while let Some((at, c)) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some((_, escaped)) => out.push(escaped),
                    None => break,
                }
            } else if c == quote {
                self.at += at + c.len_utf8();
                return Ok(out);
            } else {
                out.push(c);
            }
        }
        fail(format!("an unterminated quote in {:?}", self.text))
    }

    fn number(&mut self) -> Result<i64, DecodeError> {
        self.spaces();
        let negative = self.rest().starts_with('-');
        if negative {
            self.at += 1;
        }
        let length = self
            .rest()
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(self.rest().len());
        let digits = &self.rest()[..length];
        let value: i64 = digits
            .parse()
            .map_err(|_| DecodeError(format!("expected a number in {:?}", self.text)))?;
        self.at += length;
        Ok(if negative { -value } else { value })
    }

    /// Skip balanced parentheses from an opening one, quotes respected; the text they spanned.
    fn skip_arguments(&mut self) -> Result<(), DecodeError> {
        let mut depth = 0usize;
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for (offset, c) in self.rest().char_indices() {
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
                continue;
            }
            match c {
                '\'' | '`' => quote = Some(c),
                '(' => depth += 1,
                ')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        self.at += offset + 1;
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        fail(format!("unbalanced parentheses in {:?}", self.text))
    }

    fn column_type(&mut self, depth: usize) -> Result<ColumnType, DecodeError> {
        if depth > MAX_DEPTH {
            return fail(format!(
                "a type nested deeper than {MAX_DEPTH}: {:?}",
                self.text
            ));
        }
        self.spaces();
        let start = self.at;
        let name = self.identifier()?;
        let nested = |parser: &mut Self| -> Result<ColumnType, DecodeError> {
            parser.expect("(")?;
            let inner = parser.column_type(depth + 1)?;
            parser.expect(")")?;
            Ok(inner)
        };
        let int = |bytes: usize, signed: bool| Ok(ColumnType::Int { bytes, signed });
        match name.as_str() {
            "UInt8" => int(1, false),
            "UInt16" => int(2, false),
            "UInt32" => int(4, false),
            "UInt64" => int(8, false),
            "UInt128" => int(16, false),
            "UInt256" => int(32, false),
            "Int8" => int(1, true),
            "Int16" => int(2, true),
            "Int32" => int(4, true),
            "Int64" => int(8, true),
            "Int128" => int(16, true),
            "Int256" => int(32, true),
            "Float32" => Ok(ColumnType::Float32),
            "Float64" => Ok(ColumnType::Float64),
            "Bool" => Ok(ColumnType::Bool),
            "String" => Ok(ColumnType::String),
            "UUID" => Ok(ColumnType::Uuid),
            "IPv4" => Ok(ColumnType::Ipv4),
            "IPv6" => Ok(ColumnType::Ipv6),
            "Nothing" => Ok(ColumnType::Nothing),
            "DateTime" => {
                if self.eat("(") {
                    self.quoted('\'')?;
                    self.expect(")")?;
                }
                Ok(ColumnType::DateTime)
            }
            "DateTime64" => {
                self.expect("(")?;
                let scale = self.number()?;
                if self.eat(",") {
                    self.quoted('\'')?;
                }
                self.expect(")")?;
                match u32::try_from(scale) {
                    Ok(scale) if scale <= 9 => Ok(ColumnType::DateTime64 { scale }),
                    _ => fail(format!("a DateTime64 scale of {scale}")),
                }
            }
            "Decimal" | "Decimal32" | "Decimal64" | "Decimal128" | "Decimal256" => {
                self.expect("(")?;
                let first = self.number()?;
                let (precision, scale) = match name.as_str() {
                    "Decimal" => {
                        self.expect(",")?;
                        (first, self.number()?)
                    }
                    "Decimal32" => (9, first),
                    "Decimal64" => (18, first),
                    "Decimal128" => (38, first),
                    _ => (76, first),
                };
                self.expect(")")?;
                match (u32::try_from(precision), u32::try_from(scale)) {
                    (Ok(precision), Ok(scale))
                        if (1..=76).contains(&precision) && scale <= precision =>
                    {
                        Ok(ColumnType::Decimal { precision, scale })
                    }
                    _ => fail(format!("a Decimal({precision}, {scale})")),
                }
            }
            "Enum8" | "Enum16" => {
                self.expect("(")?;
                let mut names = Vec::new();
                loop {
                    let label = self.quoted('\'')?;
                    self.expect("=")?;
                    names.push((self.number()?, label));
                    if !self.eat(",") {
                        break;
                    }
                }
                self.expect(")")?;
                let bytes = if name == "Enum8" { 1 } else { 2 };
                Ok(ColumnType::Enum { bytes, names })
            }
            "Nullable" => Ok(ColumnType::Nullable(Box::new(nested(self)?))),
            "LowCardinality" => Ok(ColumnType::LowCardinality(Box::new(nested(self)?))),
            "Array" => Ok(ColumnType::Array(Box::new(nested(self)?))),
            "Map" => {
                self.expect("(")?;
                let key = self.column_type(depth + 1)?;
                self.expect(",")?;
                let value = self.column_type(depth + 1)?;
                self.expect(")")?;
                Ok(ColumnType::Map(Box::new(key), Box::new(value)))
            }
            "Tuple" => {
                self.expect("(")?;
                let mut elements = Vec::new();
                let mut names: Vec<Option<String>> = Vec::new();
                if !self.eat(")") {
                    loop {
                        let (name, element) = self.tuple_element(depth)?;
                        names.push(name);
                        elements.push(element);
                        if self.eat(")") {
                            break;
                        }
                        self.expect(",")?;
                    }
                }
                let names = if !names.is_empty() && names.iter().all(Option::is_some) {
                    Some(names.into_iter().flatten().collect())
                } else {
                    None
                };
                Ok(ColumnType::Tuple { elements, names })
            }
            "SimpleAggregateFunction" => {
                // (function, type): serialized as the type.
                self.expect("(")?;
                self.identifier()?;
                if self.rest().starts_with('(') {
                    self.skip_arguments()?;
                }
                self.expect(",")?;
                let inner = self.column_type(depth + 1)?;
                self.expect(")")?;
                Ok(inner)
            }
            _ => {
                if self.rest().starts_with('(') {
                    self.skip_arguments()?;
                }
                Ok(ColumnType::Unsupported(
                    self.text
                        .get(start..self.at)
                        .unwrap_or(&name)
                        .trim()
                        .to_string(),
                ))
            }
        }
    }

    /// One element of a `Tuple(...)`: `Type`, or `name Type` for a named tuple.
    fn tuple_element(&mut self, depth: usize) -> Result<(Option<String>, ColumnType), DecodeError> {
        self.spaces();
        let start = self.at;
        if self.rest().starts_with('`') {
            let name = self.quoted('`')?;
            return Ok((Some(name), self.column_type(depth + 1)?));
        }
        let word = self.identifier()?;
        // A name is followed by a space and then its type; a type by `(`, `,` or `)`.
        if self.rest().starts_with(' ') {
            let after = self.rest().trim_start();
            if !(after.starts_with(',') || after.starts_with(')')) {
                return Ok((Some(word), self.column_type(depth + 1)?));
            }
        }
        self.at = start;
        Ok((None, self.column_type(depth + 1)?))
    }
}

/// A result's rows, as the Python reader builds them (`dict(zip(column_names, row))`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Decoded {
    pub columns: Vec<String>,
    pub rows: Vec<Row>,
}

/// Read a whole Native answer. `block_info` is true when the request sent `client_protocol_version`.
pub fn decode(body: &[u8], block_info: bool) -> Result<Decoded, DecodeError> {
    let mut reader = Reader { bytes: body, at: 0 };
    let mut names: Vec<String> = Vec::new();
    let mut types: Vec<ColumnType> = Vec::new();
    let mut columns: Vec<Vec<RowValue>> = Vec::new();
    let mut first = true;
    while reader.at < body.len() {
        if block_info {
            reader.take(8)?;
        }
        let count = reader.length("a column count")?;
        let rows = reader.length("a row count")?;
        if !first && count != names.len() {
            return fail(format!(
                "a block of {count} columns after one of {}",
                names.len()
            ));
        }
        for index in 0..count {
            let name = reader.string_bytes()?;
            let name = utf8_or_hex(name);
            let type_name = utf8_or_hex(reader.string_bytes()?);
            if first {
                names.push(name);
                types.push(ColumnType::parse(&type_name)?);
                columns.push(Vec::new());
            }
            if rows == 0 {
                continue;
            }
            let column_type = types
                .get(index)
                .ok_or_else(|| DecodeError("a column past the first block's".into()))?;
            reader.prefix(column_type)?;
            let values = reader.column(column_type, rows)?;
            if let Some(column) = columns.get_mut(index) {
                column.extend(values);
            }
        }
        first = false;
    }
    let total = columns.first().map(Vec::len).unwrap_or(0);
    if columns.iter().any(|column| column.len() != total) {
        return fail("columns of different lengths");
    }
    let mut iterators: Vec<_> = columns.into_iter().map(Vec::into_iter).collect();
    let mut out = Vec::with_capacity(total);
    for _ in 0..total {
        let mut row: Vec<(String, RowValue)> = Vec::with_capacity(names.len());
        for (name, values) in names.iter().zip(iterators.iter_mut()) {
            let value = values.next().unwrap_or(RowValue::Null);
            insert_like_a_dict(&mut row, name.clone(), value);
        }
        out.push(Row::new(row));
    }
    Ok(Decoded {
        columns: names,
        rows: out,
    })
}

/// `dict[key] = value`: a key already present keeps its place and takes the new value.
fn insert_like_a_dict(pairs: &mut Vec<(String, RowValue)>, key: String, value: RowValue) {
    match pairs.iter_mut().find(|(existing, _)| *existing == key) {
        Some(slot) => slot.1 = value,
        None => pairs.push((key, value)),
    }
}

/// `bytes.decode("utf8")`, or clickhouse-connect's fallback when that fails: the bytes as hex.
fn utf8_or_hex(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => bytes.iter().map(|b| format!("{b:02x}")).collect(),
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], DecodeError> {
        let end = self
            .at
            .checked_add(count)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| DecodeError("the answer ended in the middle of a value".into()))?;
        let slice = &self.bytes[self.at..end];
        self.at = end;
        Ok(slice)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn varint(&mut self) -> Result<u64, DecodeError> {
        let mut value: u64 = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.take(1)?[0];
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        fail("a variable-length number longer than 64 bits")
    }

    /// A count that must fit what is left of the answer (each counted item takes at least a byte).
    fn length(&mut self, what: &str) -> Result<usize, DecodeError> {
        let value = self.varint()?;
        usize::try_from(value)
            .ok()
            .filter(|n| *n <= self.bytes.len().saturating_sub(self.at).max(1) * 8 + 1)
            .ok_or_else(|| DecodeError(format!("{what} of {value} is more than the answer holds")))
    }

    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.array::<8>()?))
    }

    fn count(&mut self, what: &str) -> Result<usize, DecodeError> {
        let value = self.u64()?;
        usize::try_from(value)
            .ok()
            .filter(|n| *n <= self.bytes.len().saturating_sub(self.at).saturating_mul(8) + 1)
            .ok_or_else(|| DecodeError(format!("{what} of {value} is more than the answer holds")))
    }

    fn string_bytes(&mut self) -> Result<&'a [u8], DecodeError> {
        let length = self.varint()?;
        let length = usize::try_from(length)
            .map_err(|_| DecodeError(format!("a string of {length} bytes")))?;
        self.take(length)
    }

    /// `read_column_prefix`: each `LowCardinality` in the type, depth first, starts with its version.
    fn prefix(&mut self, column_type: &ColumnType) -> Result<(), DecodeError> {
        match column_type {
            ColumnType::LowCardinality(_) => {
                self.u64()?;
                Ok(())
            }
            ColumnType::Nullable(inner) | ColumnType::Array(inner) => self.prefix(inner),
            ColumnType::Map(key, value) => {
                self.prefix(key)?;
                self.prefix(value)
            }
            ColumnType::Tuple { elements, .. } => {
                for element in elements {
                    self.prefix(element)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn column(
        &mut self,
        column_type: &ColumnType,
        rows: usize,
    ) -> Result<Vec<RowValue>, DecodeError> {
        let mut out = Vec::with_capacity(rows.min(self.bytes.len().saturating_sub(self.at) + 1));
        match column_type {
            ColumnType::Nullable(inner) => {
                let nulls = self.take(rows)?.to_vec();
                let values = self.column(inner, rows)?;
                for (null, value) in nulls.into_iter().zip(values) {
                    out.push(if null != 0 { RowValue::Null } else { value });
                }
            }
            // No rows: ClickHouse writes nothing, not even the index type (`SerializationLowCardinality`: "Do not
            // write anything for empty column"), as for the keys of a block whose maps are all empty; its key
            // version came with the column's prefix. clickhouse-connect reads nothing (`if num_rows == 0`).
            ColumnType::LowCardinality(_) if rows == 0 => {}
            ColumnType::LowCardinality(inner) => {
                let (nullable, dictionary_type) = match inner.as_ref() {
                    ColumnType::Nullable(base) => (true, base.as_ref()),
                    other => (false, other),
                };
                let key_data = self.u64()?;
                let key_size = 1usize
                    .checked_shl((key_data & 0xff) as u32)
                    .filter(|size| *size <= 8)
                    .ok_or_else(|| {
                        DecodeError(format!("a LowCardinality index type of {key_data}"))
                    })?;
                let dictionary_size = self.count("a LowCardinality dictionary")?;
                let dictionary = self.column(dictionary_type, dictionary_size)?;
                let index_count = self.count("a LowCardinality index")?;
                if index_count != rows {
                    return fail(format!(
                        "a LowCardinality column of {index_count} rows in a block of {rows}"
                    ));
                }
                for _ in 0..index_count {
                    let mut raw = [0u8; 8];
                    raw[..key_size].copy_from_slice(self.take(key_size)?);
                    let index = usize::try_from(u64::from_le_bytes(raw)).unwrap_or(usize::MAX);
                    if nullable && index == 0 {
                        out.push(RowValue::Null);
                        continue;
                    }
                    let value = dictionary.get(index).cloned().ok_or_else(|| {
                        DecodeError(format!(
                            "a LowCardinality index {index} past its dictionary"
                        ))
                    })?;
                    out.push(value);
                }
            }
            ColumnType::Array(inner) => {
                let offsets = self.offsets(rows)?;
                let total = offsets.last().copied().unwrap_or(0);
                if total > 0 && zero_width(inner) {
                    return fail("an array of values that take no bytes");
                }
                let mut values = self.column(inner, total)?.into_iter();
                let mut start = 0;
                for end in offsets {
                    out.push(RowValue::Array(values.by_ref().take(end - start).collect()));
                    start = end;
                }
            }
            ColumnType::Map(key_type, value_type) => {
                let offsets = self.offsets(rows)?;
                let total = offsets.last().copied().unwrap_or(0);
                let keys = self.column(key_type, total)?;
                let values = self.column(value_type, total)?;
                let mut pairs = keys.into_iter().zip(values);
                let mut start = 0;
                for end in offsets {
                    let mut map = Vec::new();
                    for (key, value) in pairs.by_ref().take(end - start) {
                        let key = key.py_str().map_err(|_| {
                            DecodeError(format!("a map key Python can't use: {key:?}"))
                        })?;
                        insert_like_a_dict(&mut map, key, value);
                    }
                    out.push(RowValue::Map(map));
                    start = end;
                }
            }
            ColumnType::Tuple { elements, names } => {
                if elements.is_empty() && rows > 0 {
                    return fail("an empty tuple");
                }
                let mut columns = Vec::with_capacity(elements.len());
                for element in elements {
                    columns.push(self.column(element, rows)?.into_iter());
                }
                for _ in 0..rows {
                    let values: Vec<RowValue> = columns
                        .iter_mut()
                        .map(|column| column.next().unwrap_or(RowValue::Null))
                        .collect();
                    out.push(match names {
                        Some(names) => {
                            let mut map = Vec::with_capacity(values.len());
                            for (name, value) in names.iter().zip(values) {
                                insert_like_a_dict(&mut map, name.clone(), value);
                            }
                            RowValue::Map(map)
                        }
                        None => RowValue::Array(values),
                    });
                }
            }
            ColumnType::Nothing => {
                // Only ever inside Nullable (all null) or an empty array: clickhouse-connect reads a byte each.
                self.take(rows)?;
                out.extend(std::iter::repeat_n(RowValue::Null, rows));
            }
            ColumnType::Unsupported(name) => {
                return fail(format!(
                    "a {name} column: Struct QL has no value for that ClickHouse type"
                ))
            }
            scalar => {
                for _ in 0..rows {
                    out.push(self.scalar(scalar)?);
                }
            }
        }
        Ok(out)
    }

    /// An `Array` or `Map` column's offsets: each row's end, ascending.
    fn offsets(&mut self, rows: usize) -> Result<Vec<usize>, DecodeError> {
        let mut offsets =
            Vec::with_capacity(rows.min(self.bytes.len().saturating_sub(self.at) / 8 + 1));
        let mut previous = 0usize;
        for _ in 0..rows {
            let end = self.count("an array offset")?;
            if end < previous {
                return fail("array offsets that go down");
            }
            offsets.push(end);
            previous = end;
        }
        Ok(offsets)
    }

    fn scalar(&mut self, column_type: &ColumnType) -> Result<RowValue, DecodeError> {
        Ok(match column_type {
            ColumnType::Int { bytes, signed } => RowValue::Int(self.integer(*bytes, *signed)?),
            ColumnType::Float32 => {
                RowValue::Float(f64::from(f32::from_le_bytes(self.array::<4>()?)))
            }
            ColumnType::Float64 => RowValue::Float(f64::from_le_bytes(self.array::<8>()?)),
            ColumnType::Bool => RowValue::Bool(self.take(1)?[0] != 0),
            ColumnType::String => RowValue::Str(utf8_or_hex(self.string_bytes()?)),
            ColumnType::Decimal { precision, scale } => {
                let bytes = match precision {
                    0..=9 => 4,
                    10..=18 => 8,
                    19..=38 => 16,
                    _ => 32,
                };
                let raw = self.take(bytes)?;
                RowValue::Decimal(python_decimal(raw, *scale))
            }
            ColumnType::DateTime => {
                let seconds = u32::from_le_bytes(self.array::<4>()?);
                timestamp(i64::from(seconds) * 1_000_000)?
            }
            ColumnType::DateTime64 { scale } => {
                let ticks = i128::from(i64::from_le_bytes(self.array::<8>()?));
                let per_second = 10i128.pow(*scale);
                let seconds = ticks.div_euclid(per_second);
                let micros = ticks.rem_euclid(per_second) * 1_000_000 / per_second;
                let total = seconds * 1_000_000 + micros;
                timestamp(
                    i64::try_from(total).map_err(|_| DecodeError("a time out of range".into()))?,
                )?
            }
            ColumnType::Uuid => {
                let high = u64::from_le_bytes(self.array::<8>()?);
                let low = u64::from_le_bytes(self.array::<8>()?);
                let hex = format!("{high:016x}{low:016x}");
                RowValue::Str(format!(
                    "{}-{}-{}-{}-{}",
                    &hex[0..8],
                    &hex[8..12],
                    &hex[12..16],
                    &hex[16..20],
                    &hex[20..32]
                ))
            }
            ColumnType::Ipv4 => {
                RowValue::Str(Ipv4Addr::from(u32::from_le_bytes(self.array::<4>()?)).to_string())
            }
            ColumnType::Ipv6 => RowValue::Str(python_ipv6(&self.array::<16>()?)),
            ColumnType::Enum { bytes, names } => {
                let value = if *bytes == 1 {
                    i64::from(i8::from_le_bytes(self.array::<1>()?))
                } else {
                    i64::from(i16::from_le_bytes(self.array::<2>()?))
                };
                names
                    .iter()
                    .find(|(number, _)| *number == value)
                    .map(|(_, name)| RowValue::Str(name.clone()))
                    .unwrap_or(RowValue::Null)
            }
            other => return fail(format!("{other:?} is not a scalar type")),
        })
    }

    fn integer(&mut self, bytes: usize, signed: bool) -> Result<i128, DecodeError> {
        let raw = self.take(bytes)?;
        let negative = signed && raw.last().is_some_and(|b| b & 0x80 != 0);
        // Everything past the low 16 bytes must be sign (or zero) extension for an i128 to hold it.
        let (low, high) = raw.split_at(bytes.min(16));
        let fill = if negative { 0xff } else { 0x00 };
        if high.iter().any(|b| *b != fill) {
            return fail(format!(
                "a {}-bit integer too large for the reader",
                bytes * 8
            ));
        }
        let mut buffer = [fill; 16];
        buffer[..low.len()].copy_from_slice(low);
        if signed {
            let value = i128::from_le_bytes(buffer);
            if bytes == 32 && (value < 0) != negative {
                return fail("a 256-bit integer too large for the reader");
            }
            Ok(value)
        } else {
            let value = u128::from_le_bytes(buffer);
            i128::try_from(value).map_err(|_| {
                DecodeError(format!("an unsigned {}-bit integer past 2^127", bytes * 8))
            })
        }
    }
}

/// Whether values of this type take no bytes (an array of them could claim any length).
fn zero_width(column_type: &ColumnType) -> bool {
    match column_type {
        ColumnType::Tuple { elements, .. } => elements.iter().all(zero_width),
        _ => false,
    }
}

fn timestamp(micros: i64) -> Result<RowValue, DecodeError> {
    Timestamp::from_unix_micros(micros)
        .map(RowValue::DateTime)
        .ok_or_else(|| DecodeError(format!("a time Python's datetime can't hold ({micros} µs)")))
}

/// `str(Decimal(x).scaleb(-scale))` for the little-endian two's-complement integer `raw`.
pub fn python_decimal(raw: &[u8], scale: u32) -> String {
    let negative = raw.last().is_some_and(|b| b & 0x80 != 0);
    // The magnitude, as 64-bit little-endian limbs.
    let mut limbs: Vec<u64> = raw
        .chunks(8)
        .map(|chunk| {
            let mut buffer = [if negative { 0xff } else { 0 }; 8];
            buffer[..chunk.len()].copy_from_slice(chunk);
            u64::from_le_bytes(buffer)
        })
        .collect();
    if negative {
        // Two's complement: invert and add one.
        let mut carry = true;
        for limb in &mut limbs {
            *limb = !*limb;
            if carry {
                let (sum, overflow) = limb.overflowing_add(1);
                *limb = sum;
                carry = overflow;
            }
        }
    }
    let digits = limbs_to_decimal(&mut limbs);
    python_decimal_str(negative, &digits, -i64::from(scale))
}

/// The decimal digits of a non-negative multi-limb integer ("0" for zero).
fn limbs_to_decimal(limbs: &mut [u64]) -> String {
    const CHUNK: u64 = 10_000_000_000_000_000_000; // 10^19
    let mut chunks: Vec<u64> = Vec::new();
    while limbs.iter().any(|limb| *limb != 0) {
        let mut remainder: u128 = 0;
        for limb in limbs.iter_mut().rev() {
            let current = (remainder << 64) | u128::from(*limb);
            *limb = (current / u128::from(CHUNK)) as u64;
            remainder = current % u128::from(CHUNK);
        }
        chunks.push(remainder as u64);
    }
    match chunks.split_last() {
        None => "0".to_string(),
        Some((top, rest)) => {
            let mut out = top.to_string();
            for chunk in rest.iter().rev() {
                out.push_str(&format!("{chunk:019}"));
            }
            out
        }
    }
}

/// `Decimal.__str__` (to-scientific-string) for a sign, a coefficient's digits and an exponent.
pub fn python_decimal_str(negative: bool, digits: &str, exponent: i64) -> String {
    let length = digits.len() as i64;
    let left_digits = exponent + length;
    let dot_place = if exponent <= 0 && left_digits > -6 {
        left_digits
    } else {
        1
    };
    let (int_part, frac_part) = if dot_place <= 0 {
        (
            "0".to_string(),
            format!(".{}{digits}", "0".repeat((-dot_place) as usize)),
        )
    } else if dot_place >= length {
        (
            format!("{digits}{}", "0".repeat((dot_place - length) as usize)),
            String::new(),
        )
    } else {
        let split = dot_place as usize;
        (
            digits[..split].to_string(),
            format!(".{}", &digits[split..]),
        )
    };
    let exponent_part = if left_digits == dot_place {
        String::new()
    } else {
        format!("E{:+}", left_digits - dot_place)
    };
    format!(
        "{}{int_part}{frac_part}{exponent_part}",
        if negative { "-" } else { "" }
    )
}

/// `str(ipaddress.IPv6Address(...))` on Python 3.12: lowercase hextets, the longest run of two or more
/// zero groups (the first, on a tie) as `::`, and no dotted IPv4 tail.
pub fn python_ipv6(bytes: &[u8; 16]) -> String {
    let hextets: Vec<u16> = bytes
        .chunks(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect();
    let (mut best_start, mut best_length) = (usize::MAX, 0usize);
    let (mut start, mut length) = (0usize, 0usize);
    for (index, hextet) in hextets.iter().enumerate() {
        if *hextet == 0 {
            if length == 0 {
                start = index;
            }
            length += 1;
            if length > best_length {
                best_length = length;
                best_start = start;
            }
        } else {
            length = 0;
        }
    }
    let parts: Vec<String> = hextets.iter().map(|h| format!("{h:x}")).collect();
    if best_length < 2 {
        return parts.join(":");
    }
    let head = parts[..best_start].join(":");
    let tail = parts[best_start + best_length..].join(":");
    format!("{head}::{tail}")
}
