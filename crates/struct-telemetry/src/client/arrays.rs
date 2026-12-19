//! Carry large array parameters in the same HTTP request as the statement. A URL can overflow
//! reqwest's URI length even before reaching ClickHouse. Ordinary multipart fields also have a
//! size limit. A file part is a ClickHouse external table, scoped to this one request. All large
//! arrays of a request share one table, a column each in its single row, so a request sends the
//! same few form fields however many arrays a large catalog binds. An array the compiler split
//! into pieces moves as one column, the whole array.

use reqwest::multipart::{Form, Part};
use reqwest::RequestBuilder;

/// Leave room for the endpoint in reqwest's 64 KiB URI.
const INLINE_BYTES: usize = 48 * 1024;
/// Stay below the HTTP form parser's field limit. ClickHouse concatenates repeated query fields.
const QUERY_BYTES: usize = 64 * 1024;
/// The external table that carries the moved arrays.
pub const TABLE: &str = "_struct_arrays";
/// The file name its form part carries, which makes the part an external table.
pub const TABLE_FILE: &str = "arrays.tsv";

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

/// One column of [`TABLE`]: the pairs whose arrays it holds, in order, and their type.
type Column<'a> = (Vec<usize>, &'a str);

/// A request's array parameters as one external table, [`TABLE`].
#[derive(Debug, PartialEq, Eq)]
pub struct External {
    /// The statement, reading each moved array from its column.
    pub statement: String,
    /// Whether each pair moved into the table; the others go as they did.
    pub moved: Vec<bool>,
    /// The table's format and structure, for the request's URL.
    pub settings: Vec<(String, String)>,
    /// The table's one row, the form part named [`TABLE`] with the file name [`TABLE_FILE`].
    pub row: String,
    /// Whether a column holds an array the statement joined from pieces with `arrayConcat`.
    pub joins_pieces: bool,
}

/// `sql` with `pairs` once its generated array placeholders read [`TABLE`]; None when it names
/// none. Every array of a known type moves, however large.
pub fn external(sql: &str, pairs: &[(&str, &str)]) -> Option<External> {
    let mut columns = Vec::new();
    let mut kept = Vec::new();
    let statement = rewrite(sql, pairs, &mut columns, &mut kept);
    if columns.is_empty() {
        return None;
    }
    let (mut moved, settings, row) = table(pairs, &columns);
    // A parameter the statement still names is sent as well.
    for index in kept {
        moved[index] = false;
    }
    Some(External {
        statement,
        moved,
        settings,
        row,
        joins_pieces: columns.iter().any(|(indexes, _)| indexes.len() > 1),
    })
}

/// [`external`], when `pairs` would not fit in the URL; None when [`post`] sends `sql` as it is,
/// its parameters in the URL.
fn moved(sql: &str, pairs: &[(&str, &str)]) -> Option<External> {
    if fits(pairs) {
        return None;
    }
    external(sql, pairs)
}

/// The bytes of the statement [`post`] sends for `sql` with `pairs`: what ClickHouse's
/// `max_query_size` counts.
pub(super) fn statement_bytes(sql: &str, pairs: &[(&str, &str)]) -> usize {
    moved(sql, pairs).map_or(sql.len(), |moved| moved.statement.len())
}

pub(super) fn post(request: RequestBuilder, sql: &str, pairs: &[(&str, &str)]) -> RequestBuilder {
    let Some(moved) = moved(sql, pairs) else {
        return request.query(pairs).body(sql.to_owned());
    };

    let mut form = Form::new();
    for chunk in moved.statement.as_bytes().chunks(QUERY_BYTES) {
        form = form.part("query", Part::bytes(chunk.to_vec()));
    }
    form = form.part(TABLE, Part::text(moved.row).file_name(TABLE_FILE));
    let settings: Vec<(&str, &str)> = pairs
        .iter()
        .zip(&moved.moved)
        .filter(|(_, moved)| !**moved)
        .map(|(pair, _)| *pair)
        .chain(moved.settings.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .collect();
    request.query(&settings).multipart(form)
}

/// Which pairs move into [`TABLE`]'s `columns`, the table's settings and its one row. Each column
/// keeps its arrays' escaped TabSeparated spelling, the same as the bound parameters', so a tab or
/// newline inside a string never ends it; a column of several arrays holds their items in order,
/// in one array. An empty piece, `[]` or only whitespace between its brackets, adds no item.
fn table(
    pairs: &[(&str, &str)],
    columns: &[Column<'_>],
) -> (Vec<bool>, Vec<(String, String)>, String) {
    let mut moved = vec![false; pairs.len()];
    let mut structure = Vec::new();
    let mut row = Vec::new();
    for (ordinal, (indexes, kind)) in columns.iter().enumerate() {
        structure.push(format!("a{ordinal} {kind}"));
        let items: Vec<&str> = indexes
            .iter()
            .filter_map(|&index| {
                if let Some(flag) = moved.get_mut(index) {
                    *flag = true;
                }
                let (_, value) = pairs.get(index)?;
                value.strip_prefix('[')?.strip_suffix(']')
            })
            .filter(|items| {
                !items
                    .trim_matches(|c: char| c.is_ascii_whitespace())
                    .is_empty()
            })
            .collect();
        row.push(format!("[{}]", items.join(",")));
    }
    let settings = vec![
        (format!("{TABLE}_format"), "TabSeparated".to_owned()),
        (format!("{TABLE}_structure"), structure.join(", ")),
    ];
    (moved, settings, row.join("\t"))
}

/// Whether `value` is one whole array literal: its opening `[` closes at its last byte, outside
/// quoted text. Anything else is sent as it is, for ClickHouse to accept or refuse.
fn whole_array(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.first() != Some(&b'[') {
        return false;
    }
    let mut depth = 0usize;
    let mut quote = None;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        match quote {
            Some(q) => {
                if c == b'\\' {
                    i += 1;
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                b'\'' | b'"' | b'`' => quote = Some(c),
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        return i == bytes.len() - 1;
                    }
                }
                _ => {}
            },
        }
        i += 1;
    }
    false
}

/// The pair and type of a generated array placeholder `{name:Type}` at the start of `text`, and
/// its length; None for any other text or a parameter that is not an array literal.
fn placeholder<'a>(text: &'a str, pairs: &[(&str, &str)]) -> Option<(usize, &'a str, usize)> {
    let parameter = text.strip_prefix('{')?.split_once('}')?.0;
    let Some((name, kind @ ("Array(String)" | "Array(UInt64)" | "Array(Float64)"))) =
        parameter.split_once(':')
    else {
        return None;
    };
    let index = pairs
        .iter()
        .position(|(key, _)| key.strip_prefix("param_") == Some(name))?;
    if !pairs[index].1.starts_with('[') {
        return None;
    }
    Some((index, kind, parameter.len() + 2))
}

/// `arrayConcat(` of placeholders of one type at the start of `text`, as the compiler splits a
/// long array: their pairs, the type and the call's length. ClickHouse folds the concatenation of
/// constants while it analyzes a statement, holding every piece and the whole as values many
/// times their size, so the pieces travel as the one array they make.
fn pieces<'a>(text: &'a str, pairs: &[(&str, &str)]) -> Option<(Vec<usize>, &'a str, usize)> {
    const CALL: &str = "arrayConcat(";
    let mut rest = text.strip_prefix(CALL)?;
    let mut indexes = Vec::new();
    let mut kind = None;
    loop {
        let (index, piece, length) = placeholder(rest, pairs)?;
        if kind.is_some_and(|kind| kind != piece) {
            return None;
        }
        kind = Some(piece);
        indexes.push(index);
        rest = rest.get(length..)?;
        if let Some(after) = rest.strip_prefix(')') {
            return Some((indexes, kind?, text.len() - after.len()));
        }
        rest = rest.strip_prefix(", ")?;
    }
}

/// Replace generated array placeholders, never quoted text. A repeated use reads the same column.
/// Only an ordinal and a known type enter the SQL or the external table description.
/// `kept` gets the pairs of placeholders left as they are.
fn rewrite<'a>(
    sql: &'a str,
    pairs: &[(&str, &str)],
    columns: &mut Vec<Column<'a>>,
    kept: &mut Vec<usize>,
) -> String {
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
            b'{' | b'a' => {}
            _ => {
                i += 1;
                continue;
            }
        }
        let identifier = |c: char| c.is_alphanumeric() || c == '_';
        let found = if bytes[i] == b'a' {
            if sql[..i].ends_with(identifier) {
                None
            } else {
                pieces(&sql[i..], pairs)
            }
        } else {
            placeholder(&sql[i..], pairs).map(|(index, kind, length)| (vec![index], kind, length))
        };
        let Some((indexes, kind, length)) = found else {
            i += 1;
            continue;
        };
        // A parameter that is not one whole array stays where it is, and so does every piece
        // joined with it.
        if indexes.iter().any(|&index| !whole_array(pairs[index].1)) {
            kept.extend(indexes);
            i += length;
            continue;
        }
        let column = match columns.iter().position(|(c, _)| *c == indexes) {
            Some(column) => column,
            None => {
                columns.push((indexes, kind));
                columns.len() - 1
            }
        };
        let before = &sql[start..i];
        i += length;
        // Struct QL compares TraceId, a non-nullable String, by exact membership. Build a set
        // once instead of making has() scan the entire array for each log or span.
        const TRACE: &str = ", TraceId)";
        if let Some(head) = before.strip_suffix("has(").filter(|head| {
            kind == "Array(String)" && sql[i..].starts_with(TRACE) && !head.ends_with(identifier)
        }) {
            statement.push_str(head);
            statement.push_str(&format!(
                "(TraceId IN (SELECT arrayJoin(a{column}) FROM {TABLE}))"
            ));
            i += TRACE.len();
        } else {
            statement.push_str(before);
            // Keep the array a scalar even on the right of IN, where a bare subquery
            // would instead mean a set containing one array.
            statement.push_str(&format!("identity((SELECT a{column} FROM {TABLE}))"));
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
        let mut columns = Vec::new();
        let actual = rewrite(
            &sql,
            &[("param_xs", "['item']")],
            &mut columns,
            &mut Vec::new(),
        );
        assert_eq!(columns, [(vec![0], "Array(String)")]);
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
        let columns: Vec<Column<'_>> = (1..pairs.len())
            .map(|index| (vec![index], "Array(String)"))
            .collect();
        let (moved, settings, row) = table(&pairs, &columns);
        assert_eq!(moved.iter().filter(|moved| !**moved).count(), 1);
        assert!(!moved[0]);
        assert_eq!(settings.len(), 2);
        assert_eq!(settings[0].0, "_struct_arrays_format");
        let structure = &settings[1].1;
        assert!(structure.starts_with("a0 Array(String), a1 Array(String), "));
        assert!(structure.ends_with(", a1999 Array(String)"));
        assert_eq!(row.split("']\t['").count(), 2_000);
    }

    #[test]
    fn a_parameter_that_is_not_one_whole_array_is_sent_as_it_is() {
        // Over 48 KiB, so it would not fit in the URL, and open with no closing bracket.
        let items: Vec<String> = (0..12_000).map(|n| n.to_string()).collect();
        let unclosed = format!("[{}", items.join(","));
        let closed_early = format!("[{}]]", items.join(","));
        let quoted = "['a]', 'b\\'c]']".to_string();
        assert!(whole_array(&quoted));
        assert!(!whole_array(&unclosed));
        assert!(!whole_array(&closed_early));
        assert!(!whole_array("['a]"));
        let whole = format!("[{}]", items.join(","));
        for bad in [&unclosed, &closed_early] {
            let pairs = [("param_p0", bad.as_str()), ("param_p1", whole.as_str())];
            assert!(!fits(&pairs));
            let alone = "SELECT has({p0:Array(UInt64)}, x)";
            assert_eq!(external(alone, &pairs), None);
            assert_eq!(statement_bytes(alone, &pairs), alone.len());
            // Every piece joined with it stays too; a whole array used elsewhere still moves.
            let joined = "SELECT arrayConcat({p0:Array(UInt64)}, {p1:Array(UInt64)}), \
                          has({p1:Array(UInt64)}, x)";
            let moved = external(joined, &pairs).unwrap();
            assert_eq!(
                moved.statement,
                "SELECT arrayConcat({p0:Array(UInt64)}, {p1:Array(UInt64)}), \
                 has(identity((SELECT a0 FROM _struct_arrays)), x)"
            );
            // The whole array is read from the table and still sent for the joined use.
            assert_eq!(moved.moved, [false, false]);
            assert!(!moved.joins_pieces);
        }
    }

    #[test]
    fn a_split_array_moves_as_the_one_array_its_pieces_make() {
        let pairs = [
            ("param_p0", "[1,2]"),
            ("param_p1", "[]"),
            ("param_p2", "[3]"),
            ("param_p3", "['a\\\tb']"),
            ("param_p4", "['c']"),
            ("param_n", "7"),
        ];
        let sql = "SELECT transform(x, arrayConcat({p0:Array(UInt64)}, {p1:Array(UInt64)}, \
                   {p2:Array(UInt64)}), [1], 0), has(arrayConcat({p3:Array(String)}, \
                   {p4:Array(String)}), TraceId), arrayConcat({p0:Array(UInt64)}, {p1:Array(UInt64)}, \
                   {p2:Array(UInt64)}), notarrayConcat({p2:Array(UInt64)}), \
                   arrayConcat({p2:Array(UInt64)}, {p4:Array(String)}), {n:UInt64}";
        let mut columns = Vec::new();
        let actual = rewrite(sql, &pairs, &mut columns, &mut Vec::new());
        assert_eq!(
            actual,
            "SELECT transform(x, identity((SELECT a0 FROM _struct_arrays)), [1], 0), \
             (TraceId IN (SELECT arrayJoin(a1) FROM _struct_arrays)), \
             identity((SELECT a0 FROM _struct_arrays)), \
             notarrayConcat(identity((SELECT a2 FROM _struct_arrays))), \
             arrayConcat(identity((SELECT a2 FROM _struct_arrays)), \
             identity((SELECT a3 FROM _struct_arrays))), {n:UInt64}"
        );
        assert_eq!(
            columns,
            [
                (vec![0, 1, 2], "Array(UInt64)"),
                (vec![3, 4], "Array(String)"),
                (vec![2], "Array(UInt64)"),
                (vec![4], "Array(String)"),
            ]
        );
        let moved = external(sql, &pairs).unwrap();
        assert_eq!(moved.statement, actual);
        assert_eq!(moved.moved, [true, true, true, true, true, false]);
        assert_eq!(
            moved.settings[1].1,
            "a0 Array(UInt64), a1 Array(String), a2 Array(UInt64), a3 Array(String)"
        );
        assert_eq!(moved.row, "[1,2,3]\t['a\\\tb','c']\t[3]\t['c']");
        assert!(moved.joins_pieces);
        // Whitespace-only pieces first, between and last add no item; quoted whitespace stays.
        let pairs = [
            ("param_e0", "[ ]"),
            ("param_e1", "[  ]"),
            ("param_n", "[1, 2]"),
            ("param_s0", "[ ]"),
            ("param_s1", "[' ', ' a ']"),
        ];
        let sql = "SELECT arrayConcat({e0:Array(UInt64)}, {n:Array(UInt64)}), \
                   arrayConcat({n:Array(UInt64)}, {e1:Array(UInt64)}, {n:Array(UInt64)}), \
                   arrayConcat({n:Array(UInt64)}, {e0:Array(UInt64)}), \
                   arrayConcat({e0:Array(UInt64)}, {e1:Array(UInt64)}), \
                   arrayConcat({s0:Array(String)}, {s1:Array(String)})";
        let moved = external(sql, &pairs).unwrap();
        assert_eq!(moved.row, "[1, 2]\t[1, 2,1, 2]\t[1, 2]\t[]\t[' ', ' a ']");
        assert_eq!(moved.moved, [true; 5]);
        let single = external(
            "SELECT has({p3:Array(String)}, x)",
            &[("param_p3", "['c']")],
        )
        .unwrap();
        assert!(!single.joins_pieces);
        assert_eq!(external("SELECT {n:UInt64}", &pairs), None);
    }
}
