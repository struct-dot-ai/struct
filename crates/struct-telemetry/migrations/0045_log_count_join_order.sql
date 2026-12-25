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
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144, max_bytes_before_external_group_by = 268435456, select_sequential_consistency = 1, query_plan_join_swap_table='false';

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
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144, max_bytes_before_external_group_by = 268435456, select_sequential_consistency = 1, query_plan_join_swap_table='false';
