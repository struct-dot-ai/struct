//! Carry large array parameters in the same HTTP request as the statement. A URL can overflow
//! reqwest's URI length even before reaching ClickHouse. Ordinary multipart fields also have a
//! size limit. A file part is a ClickHouse external table, scoped to this one request. All large
//! arrays of a request share one table, a column each in its single row, so a request sends the
//! same few form fields however many arrays a large catalog binds.

use reqwest::multipart::{Form, Part};
use reqwest::RequestBuilder;

/// Leave room for the endpoint in reqwest's 64 KiB URI.
const INLINE_BYTES: usize = 48 * 1024;
/// Stay below the HTTP form parser's field limit. ClickHouse concatenates repeated query fields.
const QUERY_BYTES: usize = 64 * 1024;
/// The external table that carries the moved arrays.
const TABLE: &str = "_struct_arrays";

/// Bound percent encoding (one to three bytes per byte) without first allocating a huge URL.
fn fits(pairs: &[(&str, &str)]) -> bool {
    let size: usize = pairs.iter().map(|(k, v)| k.len() + v.len() + 2).sum();
    if size <= INLINE_BYTES / 3 || size > INLINE_BYTES {
        return size <= INLINE_BYTES;
    }
    let escaped = pairs
        .iter()
        .flat_map(|(k, v)| k.bytes().chain(v.bytes()))
        .filter(|c| !c.is_ascii_alphanumeric() && !matches!(c, b' ' | b'_' | b'-' | b'.' | b'*'))
        .count();
    size + 2 * escaped <= INLINE_BYTES
}

/// The statement as [`post`] sends `sql` with `pairs`, with the type of each pair it moves into an
/// external table; None when it sends `sql` as it is, its parameters in the URL.
fn moved<'a>(sql: &'a str, pairs: &[(&str, &str)]) -> Option<(String, Vec<Option<&'a str>>)> {
    if fits(pairs) {
        return None;
    }
    let mut types = vec![None; pairs.len()];
    let statement = rewrite(sql, pairs, &mut types);
    (!types.iter().all(Option::is_none)).then_some((statement, types))
}

/// The bytes of the statement [`post`] sends for `sql` with `pairs`: what ClickHouse's
/// `max_query_size` counts.
pub(super) fn statement_bytes(sql: &str, pairs: &[(&str, &str)]) -> usize {
    moved(sql, pairs).map_or(sql.len(), |(statement, _)| statement.len())
}

pub(super) fn post(request: RequestBuilder, sql: &str, pairs: &[(&str, &str)]) -> RequestBuilder {
    let Some((statement, types)) = moved(sql, pairs) else {
        return request.query(pairs).body(sql.to_owned());
    };

    let mut form = Form::new();
    for chunk in statement.as_bytes().chunks(QUERY_BYTES) {
        form = form.part("query", Part::bytes(chunk.to_vec()));
    }
    let (settings, row) = external(pairs, &types);
    form = form.part(TABLE, Part::text(row).file_name("arrays.tsv"));
    request.query(&settings).multipart(form)
}

/// The URL settings of a request whose arrays of a known type move into [`TABLE`], and that
/// table's one row. Each array keeps its escaped TabSeparated spelling, the same as the bound
/// parameter's, so a tab or newline inside a string never ends its column.
fn external(pairs: &[(&str, &str)], types: &[Option<&str>]) -> (Vec<(String, String)>, String) {
    let mut settings = Vec::new();
    let mut columns = Vec::new();
    let mut row = Vec::new();
    for (index, (&(key, value), kind)) in pairs.iter().zip(types).enumerate() {
        if let Some(kind) = kind {
            columns.push(format!("a{index} {kind}"));
            row.push(value);
        } else {
            settings.push((key.to_owned(), value.to_owned()));
        }
    }
    settings.push((format!("{TABLE}_format"), "TabSeparated".to_owned()));
    settings.push((format!("{TABLE}_structure"), columns.join(", ")));
    (settings, row.join("\t"))
}

/// Replace generated array placeholders, never quoted text. A repeated use reads the same table.
/// Only an ordinal and a known type enter the SQL or the external table description.
fn rewrite<'a>(sql: &'a str, pairs: &[(&str, &str)], types: &mut [Option<&'a str>]) -> String {
    let mut statement = String::with_capacity(sql.len());
    let mut start = 0;
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' | b'`' => {
                i = crate::migrations::skip_quoted(bytes, i);
                continue;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i += sql[i..].find('\n').unwrap_or(bytes.len() - i);
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += sql[i + 2..].find("*/").map_or(bytes.len() - i, |n| n + 4);
                continue;
            }
            b'{' => {}
            _ => {
                i += 1;
                continue;
            }
        }
        let open = i;
        i += 1;
        let Some((parameter, _)) = sql[i..].split_once('}') else {
            break;
        };
        let Some((name, kind @ ("Array(String)" | "Array(UInt64)" | "Array(Float64)"))) =
            parameter.split_once(':')
        else {
            continue;
        };
        let Some(index) = pairs.iter().position(|(key, value)| {
            key.strip_prefix("param_") == Some(name) && value.starts_with('[')
        }) else {
            continue;
        };
        types[index] = Some(kind);
        i += parameter.len() + 1;
        let before = &sql[start..open];
        // Struct QL compares TraceId, a non-nullable String, by exact membership. Build a set
        // once instead of making has() scan the entire array for each log or span.
        const TRACE: &str = ", TraceId)";
        if let Some(head) = before.strip_suffix("has(").filter(|head| {
            kind == "Array(String)"
                && sql[i..].starts_with(TRACE)
                && !head.ends_with(|c: char| c.is_alphanumeric() || c == '_')
        }) {
            statement.push_str(head);
            statement.push_str(&format!(
                "(TraceId IN (SELECT arrayJoin(a{index}) FROM {TABLE}))"
            ));
            i += TRACE.len();
        } else {
            statement.push_str(before);
            // Keep the array a scalar even on the right of IN, where a bare subquery
            // would instead mean a set containing one array.
            statement.push_str(&format!("identity((SELECT a{index} FROM {TABLE}))"));
        }
        start = i;
    }
    statement.push_str(&sql[start..]);
    statement
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_statement_bytes_are_those_sent_after_large_arrays_move_into_the_body() {
        let sql = "SELECT 1 WHERE has({xs:Array(UInt64)}, number)";
        let small = "[1,2,3]".to_string();
        assert_eq!(statement_bytes(sql, &[("param_xs", &small)]), sql.len());
        let items: Vec<String> = (0..20_000).map(|n| n.to_string()).collect();
        let large = format!("[{}]", items.join(","));
        let moved = "SELECT 1 WHERE has(identity((SELECT a0 FROM _struct_arrays)), number)";
        assert_eq!(statement_bytes(sql, &[("param_xs", &large)]), moved.len());
        // A large parameter no placeholder names stays in the URL, and the statement as it is.
        assert_eq!(statement_bytes("SELECT 1", &[("param_xs", &large)]), 8);
    }

    #[test]
    fn the_url_budget_counts_all_parameters_after_percent_encoding() {
        let plain = "a".repeat(24000);
        let escaped = "☂".repeat(8000);
        assert!(fits(&[("param_p0", &plain)]));
        assert!(!fits(&[("param_p0", &escaped)]));
        assert!(!fits(&[
            ("param_p0", &plain),
            ("param_p1", &plain),
            ("param_p2", &plain)
        ]));
    }

    #[test]
    fn only_bound_placeholders_are_rewritten_and_repeated_uses_share_the_array() {
        let untouched = r#"SELECT 'x''{xs:Array(String)}', "a{xs:Array(String)}", {unknown:Array(String)}, {other:String}
            /* has({xs:Array(String)}, TraceId) */ -- {xs:Array(String)}
            "#;
        let sql = format!(
            "{untouched}WHERE NOT has({{xs:Array(String)}}, TraceId) AND has({{xs:Array(String)}}, ServiceName)"
        );
        let mut types = [None];
        let actual = rewrite(&sql, &[("param_xs", "['item']")], &mut types);
        assert_eq!(types, [Some("Array(String)")]);
        assert_eq!(
            actual,
            format!(
                "{untouched}WHERE NOT (TraceId IN (SELECT arrayJoin(a0) FROM _struct_arrays)) \
             AND has(identity((SELECT a0 FROM _struct_arrays)), ServiceName)"
            )
        );
    }

    #[test]
    fn every_moved_array_shares_one_external_table_however_many_there_are() {
        let names: Vec<String> = (0..2_000).map(|n| format!("param_p{n}")).collect();
        let mut pairs: Vec<(&str, &str)> = vec![("database", "telemetry")];
        pairs.extend(names.iter().map(|name| (name.as_str(), "['a\\\tb']")));
        let mut types = vec![Some("Array(String)"); pairs.len()];
        types[0] = None;
        let (settings, row) = external(&pairs, &types);
        assert_eq!(settings.len(), 3);
        assert_eq!(settings[0], ("database".to_owned(), "telemetry".to_owned()));
        assert_eq!(settings[1].0, "_struct_arrays_format");
        let structure = &settings[2].1;
        assert!(structure.starts_with("a1 Array(String), a2 Array(String), "));
        assert!(structure.ends_with(", a2000 Array(String)"));
        assert_eq!(row.split("']\t['").count(), 2_000);
    }
}
