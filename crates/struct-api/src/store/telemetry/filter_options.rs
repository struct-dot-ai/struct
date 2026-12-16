//! Distinct values for session filter dropdowns (`GET /api/telemetry/sessions/filter-options`).
//!
//! Mirrors `TelemetryService.get_session_filter_options` on the `traces` view in the reader's read
//! scope (`TelemetryReader::scope`). One installation's scope adds no share predicate or share
//! setting; a scoped reader attaches its share setting and fixed settings automatically on every
//! read.

use struct_ql::scope::ReadScope;
use struct_ql::{ParamValue, ReadRequest, Row, RowValue, SettingValue};

use super::{ReadError, Telemetry};

/// Prefix of user-defined custom metadata attributes on spans and resources.
pub const METADATA_PREFIX: &str = "struct.metadata.";

/// Default lookback window in hours (30 days).
pub const DEFAULT_WINDOW_HOURS: i64 = 720;
/// Maximum lookback window in hours (90 days).
pub const MAX_WINDOW_HOURS: i64 = 24 * 90;
/// Default maximum number of values returned.
pub const DEFAULT_LIMIT: i64 = 10;
/// Maximum number of values returned.
pub const MAX_LIMIT: i64 = 50;
/// Per-statement execution time limit sent to ClickHouse, in seconds.
pub const MAX_EXECUTION_TIME_SECONDS: i64 = 30;

/// Every `kind` query value accepted by `GET /api/telemetry/sessions/filter-options`, in contract
/// order.
pub const FILTER_OPTION_KINDS: [&str; 8] = [
    "agent_name",
    "model",
    "tool",
    "provider",
    "metadata_key",
    "metadata_value",
    "resource_metadata_key",
    "resource_metadata_value",
];

/// Which session filter dimension to list values for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterOptionKind {
    AgentName,
    Model,
    Tool,
    Provider,
    MetadataKey,
    MetadataValue,
    ResourceMetadataKey,
    ResourceMetadataValue,
}

impl FilterOptionKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "agent_name" => Some(Self::AgentName),
            "model" => Some(Self::Model),
            "tool" => Some(Self::Tool),
            "provider" => Some(Self::Provider),
            "metadata_key" => Some(Self::MetadataKey),
            "metadata_value" => Some(Self::MetadataValue),
            "resource_metadata_key" => Some(Self::ResourceMetadataKey),
            "resource_metadata_value" => Some(Self::ResourceMetadataValue),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::AgentName => "agent_name",
            Self::Model => "model",
            Self::Tool => "tool",
            Self::Provider => "provider",
            Self::MetadataKey => "metadata_key",
            Self::MetadataValue => "metadata_value",
            Self::ResourceMetadataKey => "resource_metadata_key",
            Self::ResourceMetadataValue => "resource_metadata_value",
        }
    }

    /// Whether this kind requires a non-empty `key` query parameter.
    pub fn requires_key(self) -> bool {
        matches!(self, Self::MetadataValue | Self::ResourceMetadataValue)
    }
}

/// Parameters for one filter-options lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterOptionsRequest {
    pub kind: FilterOptionKind,
    pub search: Option<String>,
    pub key: Option<String>,
    pub window_hours: u32,
    pub limit: u32,
}

/// The prefixes `scope` holds back that can start a metadata key (one under [`METADATA_PREFIX`],
/// or one that the prefix itself starts with), each once, in the scope's order.
fn hidden_metadata_prefixes(scope: &ReadScope) -> Vec<String> {
    let mut prefixes: Vec<String> = Vec::new();
    for hidden in &scope.hidden {
        let reaches = hidden.starts_with(METADATA_PREFIX) || METADATA_PREFIX.starts_with(hidden);
        if reaches && !prefixes.iter().any(|known| known == hidden) {
            prefixes.push(hidden.clone());
        }
    }
    prefixes
}

fn read_settings(scope: &ReadScope) -> Vec<(String, SettingValue)> {
    let mut settings = vec![(
        "max_execution_time".into(),
        SettingValue::Int(MAX_EXECUTION_TIME_SECONDS),
    )];
    settings.extend(scope.settings());
    settings
}

/// Build the ClickHouse [`ReadRequest`] for `request` in `scope`.
///
/// Returns `None` when the requested attribute key is held back by `scope.hides` (or when a
/// metadata-value lookup has no key), meaning the route answers an empty list without querying
/// ClickHouse.
pub fn build_read(request: &FilterOptionsRequest, scope: &ReadScope) -> Option<ReadRequest> {
    let search = request.search.as_deref().filter(|s| !s.is_empty());
    let settings = read_settings(scope);

    match request.kind {
        FilterOptionKind::AgentName
        | FilterOptionKind::Model
        | FilterOptionKind::Tool
        | FilterOptionKind::Provider => {
            let (attr_key, op_filter) = match request.kind {
                FilterOptionKind::AgentName => (
                    "gen_ai.agent.name",
                    "SpanAttributes['gen_ai.operation.name'] = 'invoke_agent'",
                ),
                FilterOptionKind::Model => (
                    "gen_ai.request.model",
                    "SpanAttributes['gen_ai.operation.name'] = 'chat'",
                ),
                FilterOptionKind::Tool => (
                    "gen_ai.tool.name",
                    "SpanAttributes['gen_ai.operation.name'] = 'execute_tool'",
                ),
                FilterOptionKind::Provider => (
                    "gen_ai.provider.name",
                    "SpanAttributes['gen_ai.operation.name'] = 'chat'",
                ),
                _ => unreachable!(),
            };
            if scope.hides(attr_key) {
                return None;
            }
            let column = format!("SpanAttributes['{attr_key}']");
            let mut conditions = vec![
                op_filter.to_string(),
                "Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR".to_string(),
            ];
            let mut parameters = vec![
                (
                    "window_hours".into(),
                    ParamValue::Int(i128::from(request.window_hours)),
                ),
                ("limit".into(), ParamValue::Int(i128::from(request.limit))),
            ];
            // ClickHouse's Map-column optimizer fails when both `!= ''` and `ILIKE` appear on the
            // same Map element in one WHERE clause, and `GROUP BY` uses the Map expression rather
            // than the `value` alias for the same reason.
            if let Some(search) = search {
                conditions.push(format!("{column} ILIKE {{search:String}}"));
                parameters.push(("search".into(), ParamValue::Str(format!("%{search}%"))));
            } else {
                conditions.push(format!("{column} != ''"));
            }
            let where_clause = conditions.join(" AND ");
            let sql = format!(
                "SELECT {column} AS value, count() AS c \
                 FROM traces \
                 WHERE {where_clause} \
                 GROUP BY {column} \
                 ORDER BY c DESC \
                 LIMIT {{limit:UInt32}}"
            );
            Some(ReadRequest {
                sql,
                parameters,
                settings,
            })
        }
        FilterOptionKind::MetadataKey | FilterOptionKind::ResourceMetadataKey => {
            let (map_column, inner_where) = match request.kind {
                FilterOptionKind::MetadataKey => (
                    "SpanAttributes",
                    "SpanAttributes['gen_ai.operation.name'] = 'invoke_agent' \
                     AND Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR",
                ),
                FilterOptionKind::ResourceMetadataKey => (
                    "ResourceAttributes",
                    "Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR",
                ),
                _ => unreachable!(),
            };
            let mut outer_where = "startsWith(key, {prefix:String})".to_string();
            let mut parameters = vec![
                (
                    "window_hours".into(),
                    ParamValue::Int(i128::from(request.window_hours)),
                ),
                ("limit".into(), ParamValue::Int(i128::from(request.limit))),
                ("prefix".into(), ParamValue::Str(METADATA_PREFIX.into())),
            ];
            if let Some(search) = search {
                outer_where.push_str(" AND key ILIKE {search:String}");
                parameters.push((
                    "search".into(),
                    ParamValue::Str(format!("%{METADATA_PREFIX}{search}%")),
                ));
            }
            // Keys the scope holds back are left out before the keys are ranked and cut to the
            // limit, so they never take a place a key that is shown could have had. One
            // installation's scope holds nothing back, and its statement is the hosted one.
            for (n, hidden) in hidden_metadata_prefixes(scope).into_iter().enumerate() {
                outer_where.push_str(&format!(" AND NOT startsWith(key, {{hidden_{n}:String}})"));
                parameters.push((format!("hidden_{n}"), ParamValue::Str(hidden)));
            }
            let sql = format!(
                "SELECT key, count() AS c \
                 FROM (SELECT arrayJoin(mapKeys({map_column})) AS key \
                 FROM traces WHERE {inner_where}) \
                 WHERE {outer_where} \
                 GROUP BY key \
                 ORDER BY c DESC \
                 LIMIT {{limit:UInt32}}"
            );
            Some(ReadRequest {
                sql,
                parameters,
                settings,
            })
        }
        FilterOptionKind::MetadataValue | FilterOptionKind::ResourceMetadataValue => {
            let metadata_key = request.key.as_deref().filter(|k| !k.is_empty())?;
            let full_key = format!("{METADATA_PREFIX}{metadata_key}");
            if scope.hides(&full_key) {
                return None;
            }
            let (map_column, mut conditions) = match request.kind {
                FilterOptionKind::MetadataValue => (
                    "SpanAttributes",
                    vec![
                        "SpanAttributes['gen_ai.operation.name'] = 'invoke_agent'".to_string(),
                        "SpanAttributes[{full_key:String}] != ''".to_string(),
                        "Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR".to_string(),
                    ],
                ),
                FilterOptionKind::ResourceMetadataValue => (
                    "ResourceAttributes",
                    vec![
                        "ResourceAttributes[{full_key:String}] != ''".to_string(),
                        "Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR".to_string(),
                    ],
                ),
                _ => unreachable!(),
            };
            let mut parameters = vec![
                ("full_key".into(), ParamValue::Str(full_key)),
                (
                    "window_hours".into(),
                    ParamValue::Int(i128::from(request.window_hours)),
                ),
                ("limit".into(), ParamValue::Int(i128::from(request.limit))),
            ];
            if let Some(search) = search {
                conditions.push(format!(
                    "{map_column}[{{full_key:String}}] ILIKE {{search:String}}"
                ));
                parameters.push(("search".into(), ParamValue::Str(format!("%{search}%"))));
            }
            let where_clause = conditions.join(" AND ");
            let sql = format!(
                "SELECT {map_column}[{{full_key:String}}] AS value, count() AS c \
                 FROM traces \
                 WHERE {where_clause} \
                 GROUP BY value \
                 ORDER BY c DESC \
                 LIMIT {{limit:UInt32}}"
            );
            Some(ReadRequest {
                sql,
                parameters,
                settings,
            })
        }
    }
}

fn extract_values(kind: FilterOptionKind, rows: &[Row], scope: &ReadScope) -> Vec<String> {
    match kind {
        FilterOptionKind::MetadataKey | FilterOptionKind::ResourceMetadataKey => rows
            .iter()
            .filter_map(|row| match row.get("key") {
                Some(RowValue::Str(key)) if !scope.hides(key) => key.strip_prefix(METADATA_PREFIX),
                _ => None,
            })
            .map(str::to_owned)
            .collect(),
        _ => rows
            .iter()
            .filter_map(|row| match row.get("value") {
                Some(RowValue::Str(value)) if !value.is_empty() => Some(value.clone()),
                _ => None,
            })
            .collect(),
    }
}

/// Run one session filter-options lookup against `telemetry`.
pub async fn session_filter_options(
    telemetry: &Telemetry,
    request: &FilterOptionsRequest,
) -> Result<Vec<String>, ReadError> {
    let scope = telemetry.scope();
    let Some(read) = build_read(request, scope) else {
        return Ok(Vec::new());
    };
    // The route logs a failure's text and answers without it: a refusal's code and name, never
    // ClickHouse's words, which can quote the statement's values.
    let rows = telemetry.reader.query(&read).await.map_err(|failure| {
        if failure.busy {
            ReadError::Busy(failure.logged)
        } else {
            ReadError::Failed(failure.logged)
        }
    })?;
    Ok(extract_values(request.kind, &rows, scope))
}

#[cfg(test)]
mod tests {
    use super::*;
    use struct_ql::scope::Words;

    fn single() -> ReadScope {
        ReadScope::single("default")
    }

    fn scoped_with_hidden(hidden: Vec<String>) -> ReadScope {
        ReadScope::with_share(
            "shared_db",
            "SQL_share",
            "s-1",
            "struct.share",
            hidden,
            Words {
                owner: "owner".into(),
                place: "place".into(),
            },
        )
    }

    fn req(kind: FilterOptionKind) -> FilterOptionsRequest {
        FilterOptionsRequest {
            kind,
            search: None,
            key: None,
            window_hours: 720,
            limit: 10,
        }
    }

    #[test]
    fn builds_standard_queries_without_search() {
        for (kind, column, op) in [
            (
                FilterOptionKind::AgentName,
                "SpanAttributes['gen_ai.agent.name']",
                "invoke_agent",
            ),
            (
                FilterOptionKind::Model,
                "SpanAttributes['gen_ai.request.model']",
                "chat",
            ),
            (
                FilterOptionKind::Tool,
                "SpanAttributes['gen_ai.tool.name']",
                "execute_tool",
            ),
            (
                FilterOptionKind::Provider,
                "SpanAttributes['gen_ai.provider.name']",
                "chat",
            ),
        ] {
            let read = build_read(&req(kind), &single()).unwrap();
            assert_eq!(
                read.sql,
                format!(
                    "SELECT {column} AS value, count() AS c FROM traces \
                     WHERE SpanAttributes['gen_ai.operation.name'] = '{op}' \
                     AND Timestamp > now() - INTERVAL {{window_hours:UInt32}} HOUR \
                     AND {column} != '' \
                     GROUP BY {column} ORDER BY c DESC LIMIT {{limit:UInt32}}"
                )
            );
            assert_eq!(
                read.parameters,
                vec![
                    ("window_hours".into(), ParamValue::Int(720)),
                    ("limit".into(), ParamValue::Int(10)),
                ]
            );
            assert_eq!(
                read.settings,
                vec![("max_execution_time".into(), SettingValue::Int(30))]
            );
        }
    }

    #[test]
    fn standard_query_with_search_omits_not_empty_for_map_optimizer() {
        let mut r = req(FilterOptionKind::Model);
        r.search = Some("claude".into());
        r.window_hours = 24;
        r.limit = 5;
        let read = build_read(&r, &single()).unwrap();
        assert!(!read.sql.contains("!= ''"), "{}", read.sql);
        assert!(read
            .sql
            .contains("AND SpanAttributes['gen_ai.request.model'] ILIKE {search:String}"));
        assert!(read
            .sql
            .contains("GROUP BY SpanAttributes['gen_ai.request.model']"));
        assert_eq!(
            read.parameters,
            vec![
                ("window_hours".into(), ParamValue::Int(24)),
                ("limit".into(), ParamValue::Int(5)),
                ("search".into(), ParamValue::Str("%claude%".into())),
            ]
        );
    }

    #[test]
    fn empty_search_is_treated_as_no_search() {
        let mut r = req(FilterOptionKind::AgentName);
        r.search = Some(String::new());
        let read = build_read(&r, &single()).unwrap();
        assert!(read.sql.contains("!= ''"));
        assert!(!read.sql.contains("ILIKE"));
        assert_eq!(read.parameters.len(), 2);
    }

    #[test]
    fn metadata_key_and_resource_metadata_key_queries_match_hosted() {
        let mut span_req = req(FilterOptionKind::MetadataKey);
        span_req.search = Some("env".into());
        let span_read = build_read(&span_req, &single()).unwrap();
        assert_eq!(
            span_read.sql,
            "SELECT key, count() AS c \
             FROM (SELECT arrayJoin(mapKeys(SpanAttributes)) AS key FROM traces \
             WHERE SpanAttributes['gen_ai.operation.name'] = 'invoke_agent' \
             AND Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR) \
             WHERE startsWith(key, {prefix:String}) AND key ILIKE {search:String} \
             GROUP BY key ORDER BY c DESC LIMIT {limit:UInt32}"
        );
        assert_eq!(
            span_read.parameters,
            vec![
                ("window_hours".into(), ParamValue::Int(720)),
                ("limit".into(), ParamValue::Int(10)),
                ("prefix".into(), ParamValue::Str("struct.metadata.".into())),
                (
                    "search".into(),
                    ParamValue::Str("%struct.metadata.env%".into())
                ),
            ]
        );

        let res_req = req(FilterOptionKind::ResourceMetadataKey);
        let res_read = build_read(&res_req, &single()).unwrap();
        assert_eq!(
            res_read.sql,
            "SELECT key, count() AS c \
             FROM (SELECT arrayJoin(mapKeys(ResourceAttributes)) AS key FROM traces \
             WHERE Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR) \
             WHERE startsWith(key, {prefix:String}) \
             GROUP BY key ORDER BY c DESC LIMIT {limit:UInt32}"
        );
        assert_eq!(
            res_read.parameters,
            vec![
                ("window_hours".into(), ParamValue::Int(720)),
                ("limit".into(), ParamValue::Int(10)),
                ("prefix".into(), ParamValue::Str("struct.metadata.".into())),
            ]
        );
    }

    #[test]
    fn metadata_value_and_resource_metadata_value_queries_match_hosted() {
        let mut span_req = req(FilterOptionKind::MetadataValue);
        span_req.key = Some("env".into());
        span_req.search = Some("prod".into());
        let span_read = build_read(&span_req, &single()).unwrap();
        assert_eq!(
            span_read.sql,
            "SELECT SpanAttributes[{full_key:String}] AS value, count() AS c FROM traces \
             WHERE SpanAttributes['gen_ai.operation.name'] = 'invoke_agent' \
             AND SpanAttributes[{full_key:String}] != '' \
             AND Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR \
             AND SpanAttributes[{full_key:String}] ILIKE {search:String} \
             GROUP BY value ORDER BY c DESC LIMIT {limit:UInt32}"
        );
        assert_eq!(
            span_read.parameters,
            vec![
                (
                    "full_key".into(),
                    ParamValue::Str("struct.metadata.env".into())
                ),
                ("window_hours".into(), ParamValue::Int(720)),
                ("limit".into(), ParamValue::Int(10)),
                ("search".into(), ParamValue::Str("%prod%".into())),
            ]
        );

        let mut res_req = req(FilterOptionKind::ResourceMetadataValue);
        res_req.key = Some("team".into());
        let res_read = build_read(&res_req, &single()).unwrap();
        assert_eq!(
            res_read.sql,
            "SELECT ResourceAttributes[{full_key:String}] AS value, count() AS c FROM traces \
             WHERE ResourceAttributes[{full_key:String}] != '' \
             AND Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR \
             GROUP BY value ORDER BY c DESC LIMIT {limit:UInt32}"
        );
        assert_eq!(
            res_read.parameters,
            vec![
                (
                    "full_key".into(),
                    ParamValue::Str("struct.metadata.team".into())
                ),
                ("window_hours".into(), ParamValue::Int(720)),
                ("limit".into(), ParamValue::Int(10)),
            ]
        );
    }

    #[test]
    fn scope_hides_suppresses_hidden_keys_and_values() {
        let scope = scoped_with_hidden(vec![
            "struct.metadata.secret".into(),
            "gen_ai.tool.name".into(),
        ]);
        // Hidden standard attribute short-circuits before querying.
        assert!(build_read(&req(FilterOptionKind::Tool), &scope).is_none());
        // Non-hidden standard attribute includes the scope's share setting.
        let model = build_read(&req(FilterOptionKind::Model), &scope).unwrap();
        assert_eq!(
            model.settings,
            vec![
                ("max_execution_time".into(), SettingValue::Int(30)),
                ("SQL_share".into(), SettingValue::Str("s-1".into())),
            ]
        );
        // Hidden metadata value short-circuits.
        let mut hidden_val = req(FilterOptionKind::MetadataValue);
        hidden_val.key = Some("secret".into());
        assert!(build_read(&hidden_val, &scope).is_none());
        let mut hidden_res = req(FilterOptionKind::ResourceMetadataValue);
        hidden_res.key = Some("secret_token".into());
        assert!(build_read(&hidden_res, &scope).is_none());
        // Visible metadata value proceeds.
        let mut visible_val = req(FilterOptionKind::MetadataValue);
        visible_val.key = Some("env".into());
        assert!(build_read(&visible_val, &scope).is_some());

        // Hidden keys returned by ClickHouse are filtered out before prefix stripping.
        let rows = vec![
            Row::new(vec![(
                "key".into(),
                RowValue::Str("struct.metadata.secret".into()),
            )]),
            Row::new(vec![(
                "key".into(),
                RowValue::Str("struct.metadata.env".into()),
            )]),
            Row::new(vec![("key".into(), RowValue::Str("other.key".into()))]),
        ];
        assert_eq!(
            extract_values(FilterOptionKind::MetadataKey, &rows, &scope),
            vec!["env".to_string()]
        );
    }

    #[test]
    fn hidden_metadata_keys_are_left_out_before_the_limit() {
        // With limit=1, a hidden key that is the most frequent must not take the one place: the
        // statement leaves it out before it ranks and cuts. Prefixes that can't start a metadata
        // key add nothing, and each prefix is sent once.
        let scope = scoped_with_hidden(vec![
            "struct.metadata.secret".into(),
            "gen_ai.tool.name".into(),
            "struct.".into(),
            "struct.metadata.secret".into(),
        ]);
        let mut request = req(FilterOptionKind::ResourceMetadataKey);
        request.limit = 1;
        let read = build_read(&request, &scope).unwrap();
        assert_eq!(
            read.sql,
            "SELECT key, count() AS c \
             FROM (SELECT arrayJoin(mapKeys(ResourceAttributes)) AS key FROM traces \
             WHERE Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR) \
             WHERE startsWith(key, {prefix:String}) \
             AND NOT startsWith(key, {hidden_0:String}) \
             AND NOT startsWith(key, {hidden_1:String}) \
             GROUP BY key ORDER BY c DESC LIMIT {limit:UInt32}"
        );
        assert_eq!(
            read.parameters,
            vec![
                ("window_hours".into(), ParamValue::Int(720)),
                ("limit".into(), ParamValue::Int(1)),
                ("prefix".into(), ParamValue::Str("struct.metadata.".into())),
                (
                    "hidden_0".into(),
                    ParamValue::Str("struct.metadata.secret".into())
                ),
                ("hidden_1".into(), ParamValue::Str("struct.".into())),
            ]
        );
        // A search goes before the exclusions; one installation hides nothing and keeps the
        // hosted statement.
        let mut searched = req(FilterOptionKind::MetadataKey);
        searched.search = Some("env".into());
        let read = build_read(
            &searched,
            &scoped_with_hidden(vec!["struct.metadata.x".into()]),
        )
        .unwrap();
        assert!(read.sql.contains(
            "WHERE startsWith(key, {prefix:String}) AND key ILIKE {search:String} \
             AND NOT startsWith(key, {hidden_0:String}) GROUP BY key"
        ));
        let single_read = build_read(&searched, &single()).unwrap();
        assert!(!single_read.sql.contains("hidden_"), "{}", single_read.sql);
    }

    #[test]
    fn extract_values_drops_empty_and_non_string_values() {
        let rows = vec![
            Row::new(vec![("value".into(), RowValue::Str("agent-a".into()))]),
            Row::new(vec![("value".into(), RowValue::Str(String::new()))]),
            Row::new(vec![("value".into(), RowValue::Null)]),
            Row::new(vec![("value".into(), RowValue::Str("agent-b".into()))]),
        ];
        assert_eq!(
            extract_values(FilterOptionKind::AgentName, &rows, &single()),
            vec!["agent-a".to_string(), "agent-b".to_string()]
        );
    }
}
