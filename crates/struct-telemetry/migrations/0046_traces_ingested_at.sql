-- Arrival-time cutovers, span arrival view, and late-row rollup repair views.
--
-- Baseline 0001_baseline.sql created otel_traces, otel_logs, observation_spans and
-- observation_events with IngestedAt and idx_ingested_at from the start, so every row in a
-- self-hosted installation carries its insert time.
CREATE VIEW IF NOT EXISTS {database}.ingested_at_cutovers
AS SELECT
    r.1 AS RawTable,
    r.2 AS Since
FROM
(
    SELECT arrayJoin([
        ('otel_traces', toDateTime('1970-01-01 00:00:00', 'UTC')),
        ('otel_logs', toDateTime('1970-01-01 00:00:00', 'UTC'))
    ]) AS r
);

CREATE VIEW IF NOT EXISTS {database}.traces_ingested_at
AS SELECT
    Timestamp,
    IngestedAt
FROM {database}.otel_traces
WHERE Timestamp >= (
    SELECT Since
    FROM {database}.ingested_at_cutovers
    WHERE RawTable = 'otel_traces'
);

-- Arrival sources combining OTLP and typed Observation rows outside refreshable view queries.
CREATE VIEW IF NOT EXISTS {database}.span_metrics_1m_arrivals
AS SELECT
    Timestamp,
    IngestedAt
FROM
(
    SELECT
        Timestamp,
        IngestedAt
    FROM {database}.otel_traces
    WHERE Timestamp >= toDateTime64((
        SELECT Since
        FROM {database}.ingested_at_cutovers
        WHERE RawTable = 'otel_traces'
    ), 9)
    UNION ALL
    SELECT
        Timestamp,
        IngestedAt
    FROM {database}.observation_spans
    WHERE (Completion = 'complete') AND (Timestamp >= toDateTime64((
        SELECT Since
        FROM {database}.ingested_at_cutovers
        WHERE RawTable = 'otel_traces'
    ), 9))
);

CREATE VIEW IF NOT EXISTS {database}.log_counts_1m_arrivals
AS SELECT
    Timestamp,
    TimestampTime,
    IngestedAt
FROM
(
    SELECT
        Timestamp,
        TimestampTime,
        IngestedAt
    FROM {database}.otel_logs
    WHERE (TimestampTime >= (
        SELECT Since
        FROM {database}.ingested_at_cutovers
        WHERE RawTable = 'otel_logs'
    )) AND (Timestamp >= toDateTime64((
        SELECT Since
        FROM {database}.ingested_at_cutovers
        WHERE RawTable = 'otel_logs'
    ), 9))
    UNION ALL
    SELECT
        Timestamp,
        toDateTime(Timestamp) AS TimestampTime,
        IngestedAt
    FROM {database}.observation_events
    WHERE Timestamp >= toDateTime64((
        SELECT Since
        FROM {database}.ingested_at_cutovers
        WHERE RawTable = 'otel_logs'
    ), 9)
);

-- Every minute at :45: recompute R1 minutes older than the 3-minute refresh window that received
-- late rows since the previous repair run (less 60 s insert-publication margin).
CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.span_metrics_1m_repair
REFRESH EVERY 1 MINUTE OFFSET 45 SECOND APPEND TO {database}.span_metrics_1m_mv EMPTY
AS SELECT
    Minute,
    ServiceName,
    SpanName,
    SpanKind,
    StatusCode,
    HttpRoute,
    HttpStatusCode,
    HttpMethod,
    DeploymentEnvironment,
    GenAiProvider,
    GenAiModel,
    GenAiOperation,
    GenAiTool,
    HttpStatusCodeAny,
    DeploymentEnvironmentAny,
    countState() AS Calls,
    countStateIf(StatusCode = 'Error') AS Errors,
    sumState(Duration) AS DurationSumNs,
    minState(Duration) AS DurationMinNs,
    maxState(Duration) AS DurationMaxNs,
    sumForEachState(arrayMap(b -> toUInt64(Duration <= b), [1000000, 2000000, 5000000, 10000000, 25000000, 50000000, 75000000, 100000000, 150000000, 200000000, 250000000, 300000000, 400000000, 500000000, 750000000, 1000000000, 1500000000, 2000000000, 2500000000, 3000000000, 5000000000, 7500000000, 10000000000, 15000000000, 30000000000, 60000000000, 120000000000, 300000000000, 600000000000, 1800000000000])) AS DurationLeCounts,
    now64(3) AS ComputedAt
FROM
(
    SELECT
        toStartOfMinute(t.Timestamp) AS Minute,
        if((o.c_ServiceName > toDateTime(0)) AND (toStartOfMinute(t.Timestamp) >= (o.c_ServiceName + toIntervalSecond(120))), '__overflow__', t.ServiceName) AS ServiceName,
        if((o.c_SpanName > toDateTime(0)) AND (toStartOfMinute(t.Timestamp) >= (o.c_SpanName + toIntervalSecond(120))), '__overflow__', t.SpanName) AS SpanName,
        t.SpanKind AS SpanKind,
        t.StatusCode AS StatusCode,
        if((o.c_HttpRoute > toDateTime(0)) AND (toStartOfMinute(t.Timestamp) >= (o.c_HttpRoute + toIntervalSecond(120))), '__overflow__', t.SpanAttributes['http.route']) AS HttpRoute,
        if((o.c_HttpStatusCode > toDateTime(0)) AND (toStartOfMinute(t.Timestamp) >= (o.c_HttpStatusCode + toIntervalSecond(120))), '__overflow__', t.SpanAttributes['http.response.status_code']) AS HttpStatusCode,
        if((o.c_HttpMethod > toDateTime(0)) AND (toStartOfMinute(t.Timestamp) >= (o.c_HttpMethod + toIntervalSecond(120))), '__overflow__', t.SpanAttributes['http.request.method']) AS HttpMethod,
        if((o.c_DeploymentEnvironment > toDateTime(0)) AND (toStartOfMinute(t.Timestamp) >= (o.c_DeploymentEnvironment + toIntervalSecond(120))), '__overflow__', t.ResourceAttributes['deployment.environment']) AS DeploymentEnvironment,
        if((o.c_GenAiProvider > toDateTime(0)) AND (toStartOfMinute(t.Timestamp) >= (o.c_GenAiProvider + toIntervalSecond(120))), '__overflow__', t.SpanAttributes['gen_ai.provider.name']) AS GenAiProvider,
        if((o.c_GenAiModel > toDateTime(0)) AND (toStartOfMinute(t.Timestamp) >= (o.c_GenAiModel + toIntervalSecond(120))), '__overflow__', t.SpanAttributes['gen_ai.request.model']) AS GenAiModel,
        if((o.c_GenAiOperation > toDateTime(0)) AND (toStartOfMinute(t.Timestamp) >= (o.c_GenAiOperation + toIntervalSecond(120))), '__overflow__', t.SpanAttributes['gen_ai.operation.name']) AS GenAiOperation,
        if((o.c_GenAiTool > toDateTime(0)) AND (toStartOfMinute(t.Timestamp) >= (o.c_GenAiTool + toIntervalSecond(120))), '__overflow__', t.SpanAttributes['gen_ai.tool.name']) AS GenAiTool,
        if(toStartOfMinute(t.Timestamp) >= (
            SELECT Since
            FROM {database}.rollup_dimension_changes
            WHERE (RollupFamily = 'span_metrics') AND (Dimension = 'http.response.status_code')
        ), if((o.c_HttpStatusCode > toDateTime(0)) AND (toStartOfMinute(t.Timestamp) >= (o.c_HttpStatusCode + toIntervalSecond(120))), '__overflow__', if(notEmpty(t.SpanAttributes['http.response.status_code']), t.SpanAttributes['http.response.status_code'], t.SpanAttributes['http.status_code'])), '') AS HttpStatusCodeAny,
        if(toStartOfMinute(t.Timestamp) >= (
            SELECT Since
            FROM {database}.rollup_dimension_changes
            WHERE (RollupFamily = 'span_metrics') AND (Dimension = 'resource.deployment.environment')
        ), if((o.c_DeploymentEnvironment > toDateTime(0)) AND (toStartOfMinute(t.Timestamp) >= (o.c_DeploymentEnvironment + toIntervalSecond(120))), '__overflow__', if(notEmpty(t.ResourceAttributes['deployment.environment.name']), t.ResourceAttributes['deployment.environment.name'], t.ResourceAttributes['deployment.environment'])), '') AS DeploymentEnvironmentAny,
        t.Duration AS Duration
    FROM {database}.span_metrics_1m_source AS t
    CROSS JOIN
    (
        SELECT
            minIf(RecordedAt, Dimension = 'service.name') AS c_ServiceName,
            minIf(RecordedAt, Dimension = 'span.name') AS c_SpanName,
            minIf(RecordedAt, Dimension = 'http.route') AS c_HttpRoute,
            minIf(RecordedAt, Dimension = 'http.response.status_code') AS c_HttpStatusCode,
            minIf(RecordedAt, Dimension = 'http.request.method') AS c_HttpMethod,
            minIf(RecordedAt, Dimension = 'resource.deployment.environment') AS c_DeploymentEnvironment,
            minIf(RecordedAt, Dimension = 'gen_ai.provider.name') AS c_GenAiProvider,
            minIf(RecordedAt, Dimension = 'gen_ai.request.model') AS c_GenAiModel,
            minIf(RecordedAt, Dimension = 'gen_ai.operation.name') AS c_GenAiOperation,
            minIf(RecordedAt, Dimension = 'gen_ai.tool.name') AS c_GenAiTool
        FROM {database}.rollup_overflow_mv
        WHERE RollupFamily = 'span_metrics'
    ) AS o
    WHERE (t.Timestamp >= toDateTime64(ifNull((
        SELECT toStartOfMinute(minOrNull(Timestamp))
        FROM {database}.span_metrics_1m_arrivals
        WHERE (IngestedAt >= toDateTime64(coalesce((
            SELECT max(last_success_time)
            FROM system.view_refreshes
            WHERE (database = '{database}') AND (view = 'span_metrics_1m_repair')
        ), now() - toIntervalMinute(10)) - toIntervalSecond(60), 9))
          AND (Timestamp >= toDateTime64(greatest(toStartOfMinute(now()) - toIntervalHour(718), (
              SELECT Since FROM {database}.ingested_at_cutovers WHERE RawTable = 'otel_traces'
          )), 9))
          AND (Timestamp < toDateTime64(toStartOfMinute(now()) - toIntervalMinute(2), 9))
    ), toDateTime('2100-01-01 00:00:00', 'UTC')), 9))
      AND (t.Timestamp < toDateTime64(ifNull((
        SELECT toStartOfMinute(maxOrNull(Timestamp)) + toIntervalMinute(1)
        FROM {database}.span_metrics_1m_arrivals
        WHERE (IngestedAt >= toDateTime64(coalesce((
            SELECT max(last_success_time)
            FROM system.view_refreshes
            WHERE (database = '{database}') AND (view = 'span_metrics_1m_repair')
        ), now() - toIntervalMinute(10)) - toIntervalSecond(60), 9))
          AND (Timestamp >= toDateTime64(greatest(toStartOfMinute(now()) - toIntervalHour(718), (
              SELECT Since FROM {database}.ingested_at_cutovers WHERE RawTable = 'otel_traces'
          )), 9))
          AND (Timestamp < toDateTime64(toStartOfMinute(now()) - toIntervalMinute(2), 9))
    ), toDateTime('1970-01-01 00:00:00', 'UTC')), 9))
      AND (toStartOfMinute(t.Timestamp) IN (
        SELECT DISTINCT toStartOfMinute(Timestamp)
        FROM {database}.span_metrics_1m_arrivals
        WHERE (IngestedAt >= toDateTime64(coalesce((
            SELECT max(last_success_time)
            FROM system.view_refreshes
            WHERE (database = '{database}') AND (view = 'span_metrics_1m_repair')
        ), now() - toIntervalMinute(10)) - toIntervalSecond(60), 9))
          AND (Timestamp >= toDateTime64(greatest(toStartOfMinute(now()) - toIntervalHour(718), (
              SELECT Since FROM {database}.ingested_at_cutovers WHERE RawTable = 'otel_traces'
          )), 9))
          AND (Timestamp < toDateTime64(toStartOfMinute(now()) - toIntervalMinute(2), 9))
    ))
      AND ((t.Timestamp < (
        SELECT Since
        FROM {database}.rollup_dimension_changes
        WHERE (RollupFamily = 'span_metrics') AND (Dimension = 'struct.capture.completion')
    )) OR (t.CaptureCompletion != 'incomplete'))
)
GROUP BY
    Minute,
    ServiceName,
    SpanName,
    SpanKind,
    StatusCode,
    HttpRoute,
    HttpStatusCode,
    HttpMethod,
    DeploymentEnvironment,
    GenAiProvider,
    GenAiModel,
    GenAiOperation,
    GenAiTool,
    HttpStatusCodeAny,
    DeploymentEnvironmentAny
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144, max_bytes_before_external_group_by = 268435456, select_sequential_consistency = 1;

-- Every minute at :45: recompute R2 minutes older than the 3-minute refresh window that received
-- late log records since the previous repair run (less 60 s insert-publication margin).
CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.log_counts_1m_repair
REFRESH EVERY 1 MINUTE OFFSET 45 SECOND APPEND TO {database}.log_counts_1m_mv EMPTY
AS SELECT
    Minute,
    ServiceName,
    SeverityText,
    SeverityNumber,
    ScopeName,
    EventName,
    countState() AS Logs,
    now64(3) AS ComputedAt
FROM
(
    SELECT
        toStartOfMinute(l.Timestamp) AS Minute,
        if((o.c_ServiceName > toDateTime(0)) AND (toStartOfMinute(l.Timestamp) >= (o.c_ServiceName + toIntervalSecond(120))), '__overflow__', l.ServiceName) AS ServiceName,
        if((o.c_SeverityText > toDateTime(0)) AND (toStartOfMinute(l.Timestamp) >= (o.c_SeverityText + toIntervalSecond(120))), '__overflow__', l.SeverityText) AS SeverityText,
        l.SeverityNumber AS SeverityNumber,
        if((o.c_ScopeName > toDateTime(0)) AND (toStartOfMinute(l.Timestamp) >= (o.c_ScopeName + toIntervalSecond(120))), '__overflow__', l.ScopeName) AS ScopeName,
        if(toStartOfMinute(l.Timestamp) >= (
            SELECT Since
            FROM {database}.rollup_dimension_changes
            WHERE (RollupFamily = 'log_counts') AND (Dimension = 'log.event_name')
        ), if((o.c_EventName > toDateTime(0)) AND (toStartOfMinute(l.Timestamp) >= (o.c_EventName + toIntervalSecond(120))), '__overflow__', l.EventName), '') AS EventName
    FROM {database}.log_counts_1m_source AS l
    CROSS JOIN
    (
        SELECT
            minIf(RecordedAt, Dimension = 'service.name') AS c_ServiceName,
            minIf(RecordedAt, Dimension = 'severity_text') AS c_SeverityText,
            minIf(RecordedAt, Dimension = 'scope.name') AS c_ScopeName,
            minIf(RecordedAt, Dimension = 'log.event_name') AS c_EventName
        FROM {database}.rollup_overflow_mv
        WHERE RollupFamily = 'log_counts'
    ) AS o
    WHERE (l.TimestampTime >= ifNull((
        SELECT toStartOfMinute(minOrNull(Timestamp))
        FROM {database}.log_counts_1m_arrivals
        WHERE (IngestedAt >= toDateTime64(coalesce((
            SELECT max(last_success_time)
            FROM system.view_refreshes
            WHERE (database = '{database}') AND (view = 'log_counts_1m_repair')
        ), now() - toIntervalMinute(10)) - toIntervalSecond(60), 9))
          AND (TimestampTime >= greatest(toStartOfMinute(now()) - toIntervalHour(718), (
              SELECT Since FROM {database}.ingested_at_cutovers WHERE RawTable = 'otel_logs'
          )))
          AND (TimestampTime < toStartOfMinute(now()) - toIntervalMinute(2))
          AND (Timestamp >= toDateTime64(greatest(toStartOfMinute(now()) - toIntervalHour(718), (
              SELECT Since FROM {database}.ingested_at_cutovers WHERE RawTable = 'otel_logs'
          )), 9))
          AND (Timestamp < toDateTime64(toStartOfMinute(now()) - toIntervalMinute(2), 9))
    ), toDateTime('2100-01-01 00:00:00', 'UTC')))
      AND (l.TimestampTime < ifNull((
        SELECT toStartOfMinute(maxOrNull(Timestamp)) + toIntervalMinute(1)
        FROM {database}.log_counts_1m_arrivals
        WHERE (IngestedAt >= toDateTime64(coalesce((
            SELECT max(last_success_time)
            FROM system.view_refreshes
            WHERE (database = '{database}') AND (view = 'log_counts_1m_repair')
        ), now() - toIntervalMinute(10)) - toIntervalSecond(60), 9))
          AND (TimestampTime >= greatest(toStartOfMinute(now()) - toIntervalHour(718), (
              SELECT Since FROM {database}.ingested_at_cutovers WHERE RawTable = 'otel_logs'
          )))
          AND (TimestampTime < toStartOfMinute(now()) - toIntervalMinute(2))
          AND (Timestamp >= toDateTime64(greatest(toStartOfMinute(now()) - toIntervalHour(718), (
              SELECT Since FROM {database}.ingested_at_cutovers WHERE RawTable = 'otel_logs'
          )), 9))
          AND (Timestamp < toDateTime64(toStartOfMinute(now()) - toIntervalMinute(2), 9))
    ), toDateTime('1970-01-01 00:00:00', 'UTC')))
      AND (l.Timestamp >= toDateTime64(ifNull((
        SELECT toStartOfMinute(minOrNull(Timestamp))
        FROM {database}.log_counts_1m_arrivals
        WHERE (IngestedAt >= toDateTime64(coalesce((
            SELECT max(last_success_time)
            FROM system.view_refreshes
            WHERE (database = '{database}') AND (view = 'log_counts_1m_repair')
        ), now() - toIntervalMinute(10)) - toIntervalSecond(60), 9))
          AND (TimestampTime >= greatest(toStartOfMinute(now()) - toIntervalHour(718), (
              SELECT Since FROM {database}.ingested_at_cutovers WHERE RawTable = 'otel_logs'
          )))
          AND (TimestampTime < toStartOfMinute(now()) - toIntervalMinute(2))
          AND (Timestamp >= toDateTime64(greatest(toStartOfMinute(now()) - toIntervalHour(718), (
              SELECT Since FROM {database}.ingested_at_cutovers WHERE RawTable = 'otel_logs'
          )), 9))
          AND (Timestamp < toDateTime64(toStartOfMinute(now()) - toIntervalMinute(2), 9))
    ), toDateTime('2100-01-01 00:00:00', 'UTC')), 9))
      AND (l.Timestamp < toDateTime64(ifNull((
        SELECT toStartOfMinute(maxOrNull(Timestamp)) + toIntervalMinute(1)
        FROM {database}.log_counts_1m_arrivals
        WHERE (IngestedAt >= toDateTime64(coalesce((
            SELECT max(last_success_time)
            FROM system.view_refreshes
            WHERE (database = '{database}') AND (view = 'log_counts_1m_repair')
        ), now() - toIntervalMinute(10)) - toIntervalSecond(60), 9))
          AND (TimestampTime >= greatest(toStartOfMinute(now()) - toIntervalHour(718), (
              SELECT Since FROM {database}.ingested_at_cutovers WHERE RawTable = 'otel_logs'
          )))
          AND (TimestampTime < toStartOfMinute(now()) - toIntervalMinute(2))
          AND (Timestamp >= toDateTime64(greatest(toStartOfMinute(now()) - toIntervalHour(718), (
              SELECT Since FROM {database}.ingested_at_cutovers WHERE RawTable = 'otel_logs'
          )), 9))
          AND (Timestamp < toDateTime64(toStartOfMinute(now()) - toIntervalMinute(2), 9))
    ), toDateTime('1970-01-01 00:00:00', 'UTC')), 9))
      AND (toStartOfMinute(l.Timestamp) IN (
        SELECT DISTINCT toStartOfMinute(Timestamp)
        FROM {database}.log_counts_1m_arrivals
        WHERE (IngestedAt >= toDateTime64(coalesce((
            SELECT max(last_success_time)
            FROM system.view_refreshes
            WHERE (database = '{database}') AND (view = 'log_counts_1m_repair')
        ), now() - toIntervalMinute(10)) - toIntervalSecond(60), 9))
          AND (TimestampTime >= greatest(toStartOfMinute(now()) - toIntervalHour(718), (
              SELECT Since FROM {database}.ingested_at_cutovers WHERE RawTable = 'otel_logs'
          )))
          AND (TimestampTime < toStartOfMinute(now()) - toIntervalMinute(2))
          AND (Timestamp >= toDateTime64(greatest(toStartOfMinute(now()) - toIntervalHour(718), (
              SELECT Since FROM {database}.ingested_at_cutovers WHERE RawTable = 'otel_logs'
          )), 9))
          AND (Timestamp < toDateTime64(toStartOfMinute(now()) - toIntervalMinute(2), 9))
    ))
)
GROUP BY
    Minute,
    ServiceName,
    SeverityText,
    SeverityNumber,
    ScopeName,
    EventName
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144, max_bytes_before_external_group_by = 268435456, select_sequential_consistency = 1, query_plan_join_swap_table = 'false';

-- Every minute at :55 after span_metrics_1m_repair: recompute every closed R3 span hour whose R1
-- minutes received a newer ComputedAt snapshot.
CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.span_metrics_1h_repair
REFRESH EVERY 1 MINUTE OFFSET 55 SECOND DEPENDS ON {database}.span_metrics_1m_repair APPEND TO {database}.span_metrics_1h_mv EMPTY
AS SELECT
    toStartOfHour(m.Minute) AS Hour,
    m.ServiceName AS ServiceName,
    m.SpanName AS SpanName,
    m.SpanKind AS SpanKind,
    m.StatusCode AS StatusCode,
    m.HttpRoute AS HttpRoute,
    m.HttpStatusCode AS HttpStatusCode,
    m.HttpMethod AS HttpMethod,
    m.DeploymentEnvironment AS DeploymentEnvironment,
    m.GenAiProvider AS GenAiProvider,
    m.GenAiModel AS GenAiModel,
    m.GenAiOperation AS GenAiOperation,
    m.GenAiTool AS GenAiTool,
    m.HttpStatusCodeAny AS HttpStatusCodeAny,
    m.DeploymentEnvironmentAny AS DeploymentEnvironmentAny,
    countMergeState(m.Calls) AS Calls,
    countMergeState(m.Errors) AS Errors,
    sumMergeState(m.DurationSumNs) AS DurationSumNs,
    minMergeState(m.DurationMinNs) AS DurationMinNs,
    maxMergeState(m.DurationMaxNs) AS DurationMaxNs,
    sumForEachMergeState(m.DurationLeCounts) AS DurationLeCounts,
    now64(3) AS ComputedAt
FROM {database}.span_metrics_1m_mv AS m
FINAL
WHERE (m.Minute >= toStartOfHour(greatest(toStartOfMinute(now()) - toIntervalHour(718), (
    SELECT Since
    FROM {database}.ingested_at_cutovers
    WHERE RawTable = 'otel_traces'
))))
  AND (m.Minute < toStartOfHour(now()))
  AND (toStartOfHour(m.Minute) IN (
    SELECT DISTINCT toStartOfHour(Minute)
    FROM {database}.span_metrics_1m_mv
    WHERE (Minute >= toStartOfHour(greatest(toStartOfMinute(now()) - toIntervalHour(718), (
        SELECT Since
        FROM {database}.ingested_at_cutovers
        WHERE RawTable = 'otel_traces'
    ))))
      AND (Minute < toStartOfHour(now()))
      AND (ComputedAt >= least(
        coalesce((
            SELECT max(last_success_time)
            FROM system.view_refreshes
            WHERE (database = '{database}') AND (view = 'span_metrics_1h_repair')
        ), now() - toIntervalMinute(10)),
        coalesce((
            SELECT max(last_success_time)
            FROM system.view_refreshes
            WHERE (database = '{database}') AND (view = 'span_metrics_1m_repair')
        ), now() - toIntervalMinute(10))
    ) - toIntervalSecond(60))
))
GROUP BY
    Hour,
    ServiceName,
    SpanName,
    SpanKind,
    StatusCode,
    HttpRoute,
    HttpStatusCode,
    HttpMethod,
    DeploymentEnvironment,
    GenAiProvider,
    GenAiModel,
    GenAiOperation,
    GenAiTool,
    HttpStatusCodeAny,
    DeploymentEnvironmentAny
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144, select_sequential_consistency = 1;

-- Every minute at :55 after log_counts_1m_repair: recompute every closed R3 log hour whose R2
-- minutes received a newer ComputedAt snapshot.
CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.log_counts_1h_repair
REFRESH EVERY 1 MINUTE OFFSET 55 SECOND DEPENDS ON {database}.log_counts_1m_repair APPEND TO {database}.log_counts_1h_mv EMPTY
AS SELECT
    toStartOfHour(m.Minute) AS Hour,
    m.ServiceName AS ServiceName,
    m.SeverityText AS SeverityText,
    m.SeverityNumber AS SeverityNumber,
    m.ScopeName AS ScopeName,
    m.EventName AS EventName,
    countMergeState(m.Logs) AS Logs,
    now64(3) AS ComputedAt
FROM {database}.log_counts_1m_mv AS m
FINAL
WHERE (m.Minute >= toStartOfHour(greatest(toStartOfMinute(now()) - toIntervalHour(718), (
    SELECT Since
    FROM {database}.ingested_at_cutovers
    WHERE RawTable = 'otel_logs'
))))
  AND (m.Minute < toStartOfHour(now()))
  AND (toStartOfHour(m.Minute) IN (
    SELECT DISTINCT toStartOfHour(Minute)
    FROM {database}.log_counts_1m_mv
    WHERE (Minute >= toStartOfHour(greatest(toStartOfMinute(now()) - toIntervalHour(718), (
        SELECT Since
        FROM {database}.ingested_at_cutovers
        WHERE RawTable = 'otel_logs'
    ))))
      AND (Minute < toStartOfHour(now()))
      AND (ComputedAt >= least(
        coalesce((
            SELECT max(last_success_time)
            FROM system.view_refreshes
            WHERE (database = '{database}') AND (view = 'log_counts_1h_repair')
        ), now() - toIntervalMinute(10)),
        coalesce((
            SELECT max(last_success_time)
            FROM system.view_refreshes
            WHERE (database = '{database}') AND (view = 'log_counts_1m_repair')
        ), now() - toIntervalMinute(10))
    ) - toIntervalSecond(60))
))
GROUP BY
    Hour,
    ServiceName,
    SeverityText,
    SeverityNumber,
    ScopeName,
    EventName
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144, select_sequential_consistency = 1;
