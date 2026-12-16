//! Carry large array parameters in the same HTTP request as the statement. A URL can overflow
//! reqwest's URI length even before reaching ClickHouse. Ordinary multipart fields also have a
//! size limit. A file part is a ClickHouse external table, scoped to this one request.

use reqwest::multipart::{Form, Part};
use reqwest::RequestBuilder;

/// Leave room for the endpoint in reqwest's 64 KiB URI.
const INLINE_BYTES: usize = 48 * 1024;
/// Stay below the HTTP form parser's field limit. ClickHouse concatenates repeated query fields.
const QUERY_BYTES: usize = 64 * 1024;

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

pub(super) fn post(request: RequestBuilder, sql: &str, pairs: &[(&str, &str)]) -> RequestBuilder {
    if fits(pairs) {
        return request.query(pairs).body(sql.to_owned());
    }

    let mut types = vec![None; pairs.len()];
    let statement = rewrite(sql, pairs, &mut types);
    if types.iter().all(Option::is_none) {
        return request.query(pairs).body(sql.to_owned());
    }

    let mut form = Form::new();
    for chunk in statement.as_bytes().chunks(QUERY_BYTES) {
        form = form.part("query", Part::bytes(chunk.to_vec()));
    }
    let mut settings = Vec::new();
    for (index, (&(key, value), kind)) in pairs.iter().zip(types).enumerate() {
        if let Some(kind) = kind {
            // A single row, one typed array. Its TabSeparated spelling is the same escaped
            // array literal as the bound parameter, including quotes, tabs and newlines.
            let table = format!("_struct_array_{index}");
            settings.push((format!("{table}_format"), "TabSeparated".to_owned()));
            settings.push((format!("{table}_structure"), format!("items {kind}")));
            form = form.part(table, Part::text(value.to_owned()).file_name("array.tsv"));
        } else {
            settings.push((key.to_owned(), value.to_owned()));
        }
    }
    request.query(&settings).multipart(form)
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
                "(TraceId IN (SELECT arrayJoin(items) FROM _struct_array_{index}))"
            ));
            i += TRACE.len();
        } else {
            statement.push_str(before);
            // Keep the array a scalar even on the right of IN, where a bare subquery
            // would instead mean a set containing one array.
            statement.push_str(&format!(
                "identity((SELECT items FROM _struct_array_{index}))"
            ));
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
                "{untouched}WHERE NOT (TraceId IN (SELECT arrayJoin(items) FROM _struct_array_0)) \
             AND has(identity((SELECT items FROM _struct_array_0)), ServiceName)"
            )
        );
    }
}
