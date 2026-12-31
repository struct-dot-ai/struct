ALTER TABLE {database}.span_metrics_1m_refresh MODIFY QUERY
SELECT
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
    WHERE ((t.Timestamp >= greatest(toStartOfMinute(now()) - toIntervalHour(718), least(toStartOfMinute(now()) - toIntervalMinute(3), ifNull(coalesce(toStartOfMinute((
        SELECT max(last_success_time)
        FROM system.view_refreshes
        WHERE (database = '{database}') AND (view = 'span_metrics_1m_refresh')
    )), (
        SELECT nullIf(max(Minute), toDateTime(0)) + toIntervalMinute(1)
        FROM {database}.span_metrics_1m_mv
    )) - toIntervalMinute(2), toStartOfMinute(now()) - toIntervalHour(3))))) AND (t.Timestamp < toDateTime64(toStartOfMinute(now()), 9))) AND ((t.Timestamp < (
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

ALTER TABLE {database}.span_metrics_1m_sweep MODIFY QUERY
SELECT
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
    WHERE ((t.Timestamp >= greatest(toStartOfMinute(now()) - toIntervalHour(718), least(toStartOfHour(now()) - toIntervalHour(3), ifNull(toStartOfHour(coalesce(toStartOfMinute((
        SELECT max(last_success_time)
        FROM system.view_refreshes
        WHERE (database = '{database}') AND (view = 'span_metrics_1m_sweep')
    )), (
        SELECT nullIf(max(Minute), toDateTime(0)) + toIntervalMinute(1)
        FROM {database}.span_metrics_1m_mv
    ))) - toIntervalHour(2), toStartOfHour(now()) - toIntervalHour(3))))) AND (t.Timestamp < toDateTime64(toStartOfMinute(now()), 9))) AND ((t.Timestamp < (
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

ALTER TABLE {database}.log_counts_1m_refresh MODIFY QUERY
SELECT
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
    WHERE (l.TimestampTime >= greatest(toStartOfMinute(now()) - toIntervalHour(718), least(toStartOfMinute(now()) - toIntervalMinute(3), ifNull(coalesce(toStartOfMinute((
        SELECT max(last_success_time)
        FROM system.view_refreshes
        WHERE (database = '{database}') AND (view = 'log_counts_1m_refresh')
    )), (
        SELECT nullIf(max(Minute), toDateTime(0)) + toIntervalMinute(1)
        FROM {database}.log_counts_1m_mv
    )) - toIntervalMinute(2), toStartOfMinute(now()) - toIntervalHour(3))))) AND (l.TimestampTime < toStartOfMinute(now())) AND (l.Timestamp >= greatest(toStartOfMinute(now()) - toIntervalHour(718), least(toStartOfMinute(now()) - toIntervalMinute(3), ifNull(coalesce(toStartOfMinute((
        SELECT max(last_success_time)
        FROM system.view_refreshes
        WHERE (database = '{database}') AND (view = 'log_counts_1m_refresh')
    )), (
        SELECT nullIf(max(Minute), toDateTime(0)) + toIntervalMinute(1)
        FROM {database}.log_counts_1m_mv
    )) - toIntervalMinute(2), toStartOfMinute(now()) - toIntervalHour(3))))) AND (l.Timestamp < toDateTime64(toStartOfMinute(now()), 9))
)
GROUP BY
    Minute,
    ServiceName,
    SeverityText,
    SeverityNumber,
    ScopeName,
    EventName
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144, max_bytes_before_external_group_by = 268435456, select_sequential_consistency = 1;

ALTER TABLE {database}.log_counts_1m_sweep MODIFY QUERY
SELECT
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
    WHERE (l.TimestampTime >= greatest(toStartOfMinute(now()) - toIntervalHour(718), least(toStartOfHour(now()) - toIntervalHour(3), ifNull(toStartOfHour(coalesce(toStartOfMinute((
        SELECT max(last_success_time)
        FROM system.view_refreshes
        WHERE (database = '{database}') AND (view = 'log_counts_1m_sweep')
    )), (
        SELECT nullIf(max(Minute), toDateTime(0)) + toIntervalMinute(1)
        FROM {database}.log_counts_1m_mv
    ))) - toIntervalHour(2), toStartOfHour(now()) - toIntervalHour(3))))) AND (l.TimestampTime < toStartOfMinute(now())) AND (l.Timestamp >= greatest(toStartOfMinute(now()) - toIntervalHour(718), least(toStartOfHour(now()) - toIntervalHour(3), ifNull(toStartOfHour(coalesce(toStartOfMinute((
        SELECT max(last_success_time)
        FROM system.view_refreshes
        WHERE (database = '{database}') AND (view = 'log_counts_1m_sweep')
    )), (
        SELECT nullIf(max(Minute), toDateTime(0)) + toIntervalMinute(1)
        FROM {database}.log_counts_1m_mv
    ))) - toIntervalHour(2), toStartOfHour(now()) - toIntervalHour(3))))) AND (l.Timestamp < toDateTime64(toStartOfMinute(now()), 9))
)
GROUP BY
    Minute,
    ServiceName,
    SeverityText,
    SeverityNumber,
    ScopeName,
    EventName
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144, max_bytes_before_external_group_by = 268435456, select_sequential_consistency = 1;
