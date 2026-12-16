//! The two column types the store binds and reads by hand, so their values stay exact without more
//! sqlx features than struct-ingest uses: `timestamptz` as UTC microseconds ([`PgTime`]) and `jsonb`
//! as struct-ql's ordered JSON, integers apart from floats ([`PgJson`]). `uuid` columns are bound as
//! text and cast in SQL (`CAST($n AS uuid)`), and read as `::text`, PostgreSQL's lowercase form.

use sqlx::encode::IsNull;
use sqlx::error::BoxDynError;
use sqlx::postgres::types::Oid;
use sqlx::postgres::{PgArgumentBuffer, PgTypeInfo, PgValueFormat, PgValueRef, Postgres};
use sqlx::{Decode, Encode, Type, ValueRef};
use struct_ql::json::Json;
use struct_ql::Timestamp;

const TIMESTAMPTZ: Oid = Oid(1184);
const JSONB: Oid = Oid(3802);
const JSON: Oid = Oid(114);
/// 2000-01-01T00:00:00Z, PostgreSQL's epoch for `timestamptz`, in Unix microseconds.
const PG_EPOCH_UNIX_MICROS: i64 = 946_684_800_000_000;
/// The version byte that starts `jsonb`'s binary form.
const JSONB_VERSION: u8 = 1;

/// A `timestamptz`: microseconds since PostgreSQL's epoch on the wire, exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PgTime(pub(crate) Timestamp);

impl Type<Postgres> for PgTime {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(TIMESTAMPTZ)
    }

    fn compatible(ty: &PgTypeInfo) -> bool {
        ty.oid() == Some(TIMESTAMPTZ)
    }
}

impl Encode<'_, Postgres> for PgTime {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        let micros = self
            .0
            .unix_micros()
            .checked_sub(PG_EPOCH_UNIX_MICROS)
            .ok_or("a time before PostgreSQL's timestamptz range")?;
        buf.extend_from_slice(&micros.to_be_bytes());
        Ok(IsNull::No)
    }

    fn size_hint(&self) -> usize {
        8
    }
}

impl Decode<'_, Postgres> for PgTime {
    fn decode(value: PgValueRef<'_>) -> Result<PgTime, BoxDynError> {
        if value.format() != PgValueFormat::Binary {
            // Every statement the store runs is prepared, and prepared results are binary.
            return Err("a timestamptz in text form".into());
        }
        let bytes: [u8; 8] = value
            .as_bytes()?
            .try_into()
            .map_err(|_| "a timestamptz that isn't 8 bytes")?;
        let micros = i64::from_be_bytes(bytes);
        // ±infinity and times outside Python's `datetime` (years 1 to 9999) fail, as psycopg does.
        micros
            .checked_add(PG_EPOCH_UNIX_MICROS)
            .and_then(Timestamp::from_unix_micros)
            .map(PgTime)
            .ok_or_else(|| {
                format!("a timestamptz outside Python's datetime range ({micros} us after 2000)")
                    .into()
            })
    }
}

/// A `jsonb` document. Written as Python's `json.dumps` text, which is what SQLAlchemy sends, and
/// read from PostgreSQL's text as Python's `json.loads` reads it: `jsonb` keeps a number's text as
/// `numeric` (`25.0` stays a float, `25` an integer) and neither key order nor duplicate keys.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PgJson(pub(crate) Json);

impl Type<Postgres> for PgJson {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(JSONB)
    }

    fn compatible(ty: &PgTypeInfo) -> bool {
        matches!(ty.oid(), Some(JSONB) | Some(JSON))
    }
}

impl Encode<'_, Postgres> for PgJson {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        buf.push(JSONB_VERSION);
        buf.extend_from_slice(struct_monitors::pyjson::dumps(&self.0, false, true).as_bytes());
        Ok(IsNull::No)
    }
}

impl Decode<'_, Postgres> for PgJson {
    fn decode(value: PgValueRef<'_>) -> Result<PgJson, BoxDynError> {
        let binary_jsonb =
            value.format() == PgValueFormat::Binary && value.type_info().oid() == Some(JSONB);
        let mut bytes = value.as_bytes()?;
        if binary_jsonb {
            bytes = match bytes.split_first() {
                Some((&JSONB_VERSION, rest)) => rest,
                _ => return Err("a jsonb value in an unknown binary version".into()),
            };
        }
        let text = std::str::from_utf8(bytes)?;
        Json::parse(text).map(PgJson).map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_epoch_is_2000_01_01() {
        let epoch = Timestamp::parse_iso("2000-01-01T00:00:00+00:00").unwrap();
        assert_eq!(epoch.unix_micros(), PG_EPOCH_UNIX_MICROS);
    }

    #[test]
    fn jsonb_text_is_pythons_json_dumps() {
        let doc = Json::parse(r#"{"a":25.0,"b":1e-07,"c":"é","d":[1,null,true]}"#).unwrap();
        let mut buf = PgArgumentBuffer::default();
        assert!(matches!(
            PgJson(doc).encode_by_ref(&mut buf).unwrap(),
            IsNull::No
        ));
        assert_eq!(buf.first(), Some(&JSONB_VERSION));
        // `ensure_ascii`: the e-acute is written as a backslash escape.
        let expected = format!(
            "{{\"a\":25.0,\"b\":1e-07,\"c\":\"{}u00e9\",\"d\":[1,null,true]}}",
            '\\'
        );
        assert_eq!(std::str::from_utf8(&buf[1..]).unwrap(), expected);
    }
}
