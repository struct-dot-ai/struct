//! Parameter values as the manifest types them, and the two column types the statements return that
//! sqlx decodes only with features this crate doesn't take (`numeric`, `jsonb`).
//!
//! A parameter is declared to PostgreSQL with the type the manifest lists (`pg_type`, what the server
//! inferred when the exporter prepared the file), so a statement whose text alone doesn't type a
//! parameter (`close_stale_pending`'s `$1`, which psycopg declares as `timestamptz` for Python) gets
//! the same plan here. The values go over in binary, through sqlx's own encoders.

use chrono::{DateTime, Utc};
use sqlx::encode::IsNull;
use sqlx::error::BoxDynError;
use sqlx::postgres::types::Oid;
use sqlx::postgres::{PgArgumentBuffer, PgTypeInfo, PgValueFormat, PgValueRef, Postgres};
use sqlx::{Decode, Encode, Type};
use struct_monitors_postgres_core::catalog::Argument;
use uuid::Uuid;

/// The parameter types the manifest lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgType {
    Varchar,
    Name,
    Text,
    Int4,
    Int8,
    Float8,
    Timestamptz,
    Uuid,
    TextArray,
    UuidArray,
}

impl PgType {
    /// A manifest `pg_type`.
    pub fn parse(name: &str) -> Option<PgType> {
        Some(match name {
            "varchar" => PgType::Varchar,
            "name" => PgType::Name,
            "text" => PgType::Text,
            "int4" => PgType::Int4,
            "int8" => PgType::Int8,
            "float8" => PgType::Float8,
            "timestamptz" => PgType::Timestamptz,
            "uuid" => PgType::Uuid,
            "text[]" => PgType::TextArray,
            "uuid[]" => PgType::UuidArray,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            PgType::Varchar => "varchar",
            PgType::Name => "name",
            PgType::Text => "text",
            PgType::Int4 => "int4",
            PgType::Int8 => "int8",
            PgType::Float8 => "float8",
            PgType::Timestamptz => "timestamptz",
            PgType::Uuid => "uuid",
            PgType::TextArray => "text[]",
            PgType::UuidArray => "uuid[]",
        }
    }

    /// The type's OID (`pg_type.oid`), as the parameter is declared.
    pub fn oid(self) -> u32 {
        match self {
            PgType::Varchar => 1043,
            PgType::Name => 19,
            PgType::Text => 25,
            PgType::Int4 => 23,
            PgType::Int8 => 20,
            PgType::Float8 => 701,
            PgType::Timestamptz => 1184,
            PgType::Uuid => 2950,
            PgType::TextArray => 1009,
            PgType::UuidArray => 2951,
        }
    }
}

/// A value the evaluator, or the manifest, supplies for a parameter.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Text(String),
    Int(i64),
    Float(f64),
    Time(DateTime<Utc>),
    Uuid(Uuid),
    Texts(Vec<String>),
    Uuids(Vec<Uuid>),
}

impl Value {
    pub fn text(value: impl Into<String>) -> Value {
        Value::Text(value.into())
    }

    /// `None` as SQL NULL.
    pub fn optional_text(value: Option<&str>) -> Value {
        value.map_or(Value::Null, |text| Value::Text(text.to_string()))
    }

    /// `None` as SQL NULL.
    pub fn optional_time(value: Option<DateTime<Utc>>) -> Value {
        value.map_or(Value::Null, Value::Time)
    }

    /// A manifest `value` (the corpus's cell encoding: `{"$datetime": ...}`, `{"$uuid": ...}`, plain
    /// JSON otherwise) as a parameter of type `ty`.
    pub fn from_manifest(value: &serde_json::Value, ty: PgType) -> Result<Value, String> {
        use serde_json::Value as J;
        let refused = || format!("{value} is no {} value", ty.as_str());
        Ok(match (value, ty) {
            (J::Null, _) => Value::Null,
            (J::String(text), PgType::Varchar | PgType::Name | PgType::Text) => {
                Value::Text(text.clone())
            }
            (J::Number(number), PgType::Int4 | PgType::Int8) => {
                Value::Int(number.as_i64().ok_or_else(refused)?)
            }
            (J::Number(number), PgType::Float8) => {
                Value::Float(number.as_f64().ok_or_else(refused)?)
            }
            (J::Object(_), PgType::Timestamptz) => {
                Value::Time(tagged_time(value).ok_or_else(refused)?)
            }
            (J::Object(_), PgType::Uuid) => Value::Uuid(tagged_uuid(value).ok_or_else(refused)?),
            (J::Array(items), PgType::TextArray) => Value::Texts(
                items
                    .iter()
                    .map(|item| item.as_str().map(str::to_string).ok_or_else(refused))
                    .collect::<Result<_, _>>()?,
            ),
            (J::Array(items), PgType::UuidArray) => Value::Uuids(
                items
                    .iter()
                    .map(|item| tagged_uuid(item).ok_or_else(refused))
                    .collect::<Result<_, _>>()?,
            ),
            _ => return Err(refused()),
        })
    }
}

/// `{"$datetime": "2026-10-02T12:02:30.000000+00:00"}`.
fn tagged_time(value: &serde_json::Value) -> Option<DateTime<Utc>> {
    let text = value.get("$datetime")?.as_str()?;
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

/// `{"$uuid": "11111111-2222-4333-8444-555555555555"}`.
fn tagged_uuid(value: &serde_json::Value) -> Option<Uuid> {
    Uuid::parse_str(value.get("$uuid")?.as_str()?).ok()
}

/// One bound parameter: its declared type and its value in that type.
#[derive(Clone, Debug, PartialEq)]
pub struct Bind {
    ty: PgType,
    value: Typed,
}

#[derive(Clone, Debug, PartialEq)]
enum Typed {
    Null,
    Text(String),
    Int4(i32),
    Int8(i64),
    Float8(f64),
    Time(DateTime<Utc>),
    Uuid(Uuid),
    Texts(Vec<String>),
    Uuids(Vec<Uuid>),
}

pub(super) enum ControlInput<'a> {
    Scalar(Argument<'a>),
    Texts(Vec<&'a str>),
    Uuids(Vec<[u8; 16]>),
}

impl ControlInput<'_> {
    pub(super) fn argument(&self) -> Argument<'_> {
        match self {
            Self::Scalar(value) => *value,
            Self::Texts(values) => Argument::TextArray(values),
            Self::Uuids(values) => Argument::UuidArray(values),
        }
    }
}

impl Bind {
    pub(super) fn control_input(&self) -> Result<ControlInput<'_>, String> {
        Ok(match &self.value {
            Typed::Null => ControlInput::Scalar(Argument::Null),
            Typed::Text(text) => ControlInput::Scalar(Argument::Text(text)),
            Typed::Int4(number) => ControlInput::Scalar(Argument::Int4(*number)),
            Typed::Float8(number) => ControlInput::Scalar(Argument::Float8(*number)),
            Typed::Time(time) => {
                ControlInput::Scalar(Argument::UnixMicros(time.timestamp_micros()))
            }
            Typed::Uuid(id) => ControlInput::Scalar(Argument::Uuid(*id.as_bytes())),
            Typed::Texts(values) => {
                ControlInput::Texts(values.iter().map(String::as_str).collect())
            }
            Typed::Uuids(values) => {
                ControlInput::Uuids(values.iter().map(|id| *id.as_bytes()).collect())
            }
            Typed::Int8(_) => return Err("no int8 parameter in installed control".into()),
        })
    }
}

impl Bind {
    /// `value` as a parameter of type `ty`, or why it can't be one (an integer past `int4`, a
    /// value of another kind).
    pub fn new(ty: PgType, value: &Value) -> Result<Bind, String> {
        let typed = match (value, ty) {
            (Value::Null, _) => Typed::Null,
            (Value::Text(text), PgType::Varchar | PgType::Name | PgType::Text) => {
                Typed::Text(text.clone())
            }
            (Value::Int(number), PgType::Int4) => Typed::Int4(
                i32::try_from(*number)
                    .map_err(|_| format!("{number} is out of range for type integer"))?,
            ),
            (Value::Int(number), PgType::Int8) => Typed::Int8(*number),
            // A builder's integer literal cast to FLOAT (`_seconds(60)`): psycopg and asyncpg send it as float8.
            (Value::Int(number), PgType::Float8) => Typed::Float8(*number as f64),
            (Value::Float(number), PgType::Float8) => Typed::Float8(*number),
            (Value::Time(time), PgType::Timestamptz) => Typed::Time(*time),
            (Value::Uuid(uuid), PgType::Uuid) => Typed::Uuid(*uuid),
            (Value::Texts(items), PgType::TextArray) => Typed::Texts(items.clone()),
            (Value::Uuids(items), PgType::UuidArray) => Typed::Uuids(items.clone()),
            (other, _) => return Err(format!("{other:?} is no {} value", ty.as_str())),
        };
        Ok(Bind { ty, value: typed })
    }

    pub fn ty(&self) -> PgType {
        self.ty
    }

    pub fn is_null(&self) -> bool {
        self.value == Typed::Null
    }
}

impl Type<Postgres> for Bind {
    /// Never used for a bound value: [`Encode::produces`] names each value's own type.
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(Oid(PgType::Text.oid()))
    }

    fn compatible(_: &PgTypeInfo) -> bool {
        true
    }
}

impl Encode<'_, Postgres> for Bind {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        match &self.value {
            Typed::Null => Ok(IsNull::Yes),
            Typed::Text(text) => <&str as Encode<'_, Postgres>>::encode_by_ref(&text.as_str(), buf),
            Typed::Int4(number) => <i32 as Encode<'_, Postgres>>::encode_by_ref(number, buf),
            Typed::Int8(number) => <i64 as Encode<'_, Postgres>>::encode_by_ref(number, buf),
            Typed::Float8(number) => <f64 as Encode<'_, Postgres>>::encode_by_ref(number, buf),
            Typed::Time(time) => <DateTime<Utc> as Encode<'_, Postgres>>::encode_by_ref(time, buf),
            Typed::Uuid(uuid) => <Uuid as Encode<'_, Postgres>>::encode_by_ref(uuid, buf),
            Typed::Texts(items) => <Vec<String> as Encode<'_, Postgres>>::encode_by_ref(items, buf),
            Typed::Uuids(items) => <Vec<Uuid> as Encode<'_, Postgres>>::encode_by_ref(items, buf),
        }
    }

    fn produces(&self) -> Option<PgTypeInfo> {
        Some(PgTypeInfo::with_oid(Oid(self.ty.oid())))
    }

    fn size_hint(&self) -> usize {
        match &self.value {
            Typed::Null => 0,
            Typed::Text(text) => text.len(),
            Typed::Int4(_) => 4,
            Typed::Int8(_) | Typed::Float8(_) | Typed::Time(_) => 8,
            Typed::Uuid(_) => 16,
            Typed::Texts(items) => 20 + items.iter().map(|item| 4 + item.len()).sum::<usize>(),
            Typed::Uuids(items) => 20 + items.len() * 20,
        }
    }
}

const NUMERIC: Oid = Oid(1700);
const JSONB: Oid = Oid(3802);
const JSON: Oid = Oid(114);
/// The version byte that starts `jsonb`'s binary form.
const JSONB_VERSION: u8 = 1;

/// A `numeric` as PostgreSQL prints it (`numeric_out`). Python reads the column as a `Decimal`
/// (`float(row.late_seconds)`, `int(totals.catch_up_points or 0)`); the digits and the scale come over
/// exactly, so [`PgNumeric::as_f64`] is `float(Decimal(text))`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgNumeric(pub String);

impl PgNumeric {
    /// `float(Decimal)`: the nearest double (`NaN` and the infinities as themselves).
    pub fn as_f64(&self) -> f64 {
        match self.0.as_str() {
            "NaN" => f64::NAN,
            "Infinity" => f64::INFINITY,
            "-Infinity" => f64::NEG_INFINITY,
            text => text.parse().unwrap_or(f64::NAN),
        }
    }

    /// `int(Decimal)`: truncated toward zero. `NaN` and the infinities raise in Python (`ValueError`,
    /// `OverflowError`); they are errors here too.
    pub fn as_i64(&self) -> Result<i64, String> {
        let text = self.0.as_str();
        match text {
            "NaN" => return Err("ValueError: cannot convert NaN to integer".to_string()),
            "Infinity" | "-Infinity" => {
                return Err("OverflowError: cannot convert Infinity to integer".to_string())
            }
            _ => {}
        }
        let whole = text.split('.').next().unwrap_or("0");
        whole
            .parse::<i64>()
            .map_err(|_| format!("OverflowError: {text} does not fit a 64-bit integer"))
    }
}

impl Type<Postgres> for PgNumeric {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(NUMERIC)
    }

    fn compatible(ty: &PgTypeInfo) -> bool {
        ty.oid() == Some(NUMERIC)
    }
}

impl Decode<'_, Postgres> for PgNumeric {
    fn decode(value: PgValueRef<'_>) -> Result<PgNumeric, BoxDynError> {
        if value.format() == PgValueFormat::Text {
            return Ok(PgNumeric(value.as_str()?.to_string()));
        }
        numeric_text(value.as_bytes()?).map(PgNumeric)
    }
}

/// `numeric_send`'s form (`ndigits`, `weight`, `sign`, `dscale`, then `ndigits` base-10000 digits) as
/// `numeric_out` prints it (`get_str_from_var`).
pub fn numeric_text(bytes: &[u8]) -> Result<String, BoxDynError> {
    let word = |index: usize| -> Result<i16, BoxDynError> {
        let start = index * 2;
        match bytes.get(start..start + 2) {
            Some(&[high, low]) => Ok(i16::from_be_bytes([high, low])),
            _ => Err("a numeric shorter than its header says".into()),
        }
    };
    let ndigits = usize::try_from(word(0)?).map_err(|_| "a numeric with a negative length")?;
    let weight = i32::from(word(1)?);
    let sign = word(2)? as u16;
    let dscale = usize::try_from(word(3)?).map_err(|_| "a numeric with a negative scale")?;
    match sign {
        0xC000 => return Ok("NaN".to_string()),
        0xD000 => return Ok("Infinity".to_string()),
        0xF000 => return Ok("-Infinity".to_string()),
        0x0000 | 0x4000 => {}
        _ => return Err(format!("a numeric with an unknown sign {sign:#06x}").into()),
    }
    let digits: Vec<i32> = (0..ndigits)
        .map(|index| word(4 + index).map(i32::from))
        .collect::<Result<_, _>>()?;
    let digit = |index: i32| -> i32 {
        usize::try_from(index)
            .ok()
            .and_then(|index| digits.get(index).copied())
            .unwrap_or(0)
    };
    let mut out = String::new();
    if sign == 0x4000 {
        out.push('-');
    }
    let mut position;
    if weight < 0 {
        position = weight + 1;
        out.push('0');
    } else {
        position = 0;
        while position <= weight {
            let value = digit(position);
            let groups = [value / 1000, value / 100 % 10, value / 10 % 10, value % 10];
            let mut started = position > 0;
            for (place, group) in groups.iter().enumerate() {
                started |= *group > 0 || place == 3;
                if started {
                    out.push(char::from(b'0' + u8::try_from(*group).unwrap_or(0)));
                }
            }
            position += 1;
        }
    }
    if dscale > 0 {
        out.push('.');
        let mut fraction = String::new();
        while fraction.len() < dscale {
            let value = digit(position);
            for group in [value / 1000, value / 100 % 10, value / 10 % 10, value % 10] {
                fraction.push(char::from(b'0' + u8::try_from(group).unwrap_or(0)));
            }
            position += 1;
        }
        fraction.truncate(dscale);
        out.push_str(&fraction);
    }
    Ok(out)
}

/// A `jsonb` (or `json`) column as its JSON document, as psycopg hands Python the parsed value.
#[derive(Clone, Debug, PartialEq)]
pub struct PgJsonb(pub serde_json::Value);

impl Type<Postgres> for PgJsonb {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(JSONB)
    }

    fn compatible(ty: &PgTypeInfo) -> bool {
        matches!(ty.oid(), Some(JSONB) | Some(JSON))
    }
}

impl Decode<'_, Postgres> for PgJsonb {
    fn decode(value: PgValueRef<'_>) -> Result<PgJsonb, BoxDynError> {
        let binary_jsonb = value.format() == PgValueFormat::Binary
            && sqlx::ValueRef::type_info(&value).oid() == Some(JSONB);
        let mut bytes = value.as_bytes()?;
        if binary_jsonb {
            bytes = match bytes.split_first() {
                Some((&JSONB_VERSION, rest)) => rest,
                _ => return Err("a jsonb value in an unknown binary version".into()),
            };
        }
        Ok(PgJsonb(serde_json::from_slice(bytes)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numeric(ndigits: i16, weight: i16, sign: u16, dscale: i16, digits: &[i16]) -> String {
        let mut bytes = Vec::new();
        for word in [ndigits, weight, sign as i16, dscale].iter().chain(digits) {
            bytes.extend_from_slice(&word.to_be_bytes());
        }
        numeric_text(&bytes).unwrap()
    }

    #[test]
    fn numerics_print_as_numeric_out_does() {
        // 1450.000000: one digit group 1450, weight 0, scale 6.
        assert_eq!(numeric(1, 0, 0, 6, &[1450]), "1450.000000");
        assert_eq!(numeric(1, 0, 0, 0, &[7]), "7");
        assert_eq!(numeric(0, 0, 0, 0, &[]), "0");
        assert_eq!(numeric(0, 0, 0, 6, &[]), "0.000000");
        // 123456789.5: groups 1 2345 6789 . 5000
        assert_eq!(numeric(4, 2, 0, 1, &[1, 2345, 6789, 5000]), "123456789.5");
        // -0.0000123: weight -2 (the one group is the second after the point), scale 7.
        assert_eq!(numeric(1, -2, 0x4000, 7, &[1230]), "-0.0000123");
        // Groups past the scale are cut: 0.000000123400 at scale 7.
        assert_eq!(numeric(2, -2, 0, 7, &[12, 3400]), "0.0000001");
        assert_eq!(numeric(1, -1, 0, 4, &[5]), "0.0005");
        assert_eq!(numeric(1, 1, 0, 0, &[3]), "30000");
        assert_eq!(numeric(0, 0, 0xC000, 0, &[]), "NaN");
        assert_eq!(PgNumeric("1450.000000".into()).as_f64(), 1450.0);
        assert_eq!(PgNumeric("-12.75".into()).as_i64(), Ok(-12));
        assert!(PgNumeric("NaN".into()).as_i64().is_err());
    }

    #[test]
    fn manifest_values_read_as_their_types() {
        let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert_eq!(
            Value::from_manifest(
                &json(r#"{"$datetime": "2026-10-02T12:02:30.000000+00:00"}"#),
                PgType::Timestamptz
            ),
            Ok(Value::Time(
                DateTime::parse_from_rfc3339("2026-10-02T12:02:30Z")
                    .unwrap()
                    .with_timezone(&Utc)
            ))
        );
        assert_eq!(
            Value::from_manifest(
                &json(r#"[{"$uuid": "11111111-2222-4333-8444-555555555555"}]"#),
                PgType::UuidArray
            ),
            Ok(Value::Uuids(vec![Uuid::parse_str(
                "11111111-2222-4333-8444-555555555555"
            )
            .unwrap()]))
        );
        assert_eq!(
            Value::from_manifest(&json("60"), PgType::Float8),
            Ok(Value::Float(60.0))
        );
        assert_eq!(
            Value::from_manifest(&json("null"), PgType::Uuid),
            Ok(Value::Null)
        );
        assert!(Value::from_manifest(&json("1.5"), PgType::Int4).is_err());
        assert!(Value::from_manifest(&json("\"x\""), PgType::Int4).is_err());
    }

    #[test]
    fn a_bind_declares_its_manifest_type() {
        let bind = Bind::new(PgType::Name, &Value::text("t_contracts")).unwrap();
        assert_eq!(bind.produces().and_then(|ty| ty.oid()), Some(Oid(19)));
        let null = Bind::new(PgType::Timestamptz, &Value::Null).unwrap();
        assert!(null.is_null());
        assert_eq!(null.produces().and_then(|ty| ty.oid()), Some(Oid(1184)));
        assert!(Bind::new(PgType::Int4, &Value::Int(i64::from(i32::MAX) + 1)).is_err());
        assert!(Bind::new(PgType::Int4, &Value::Float(1.0)).is_err());
        assert_eq!(
            Bind::new(PgType::Float8, &Value::Int(60)).unwrap(),
            Bind::new(PgType::Float8, &Value::Float(60.0)).unwrap()
        );
    }
}
