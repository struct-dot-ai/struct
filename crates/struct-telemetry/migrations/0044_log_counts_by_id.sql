-- The minute log refreshes count Observation events by the IDs each row holds, and look up what the
-- IDs name once per group. Before, they looked it up for every event, which was most of their cost.
-- What they count, the minutes they cover and when they run don't change, and neither do stored
-- counts. MODIFY QUERY keeps each refresh's schedule and its last successful time.
--
-- They group in the order observation_events is sorted (service, ten seconds, encoding), so they
-- finish each group as they read instead of holding every group of the window: with many resources
-- memory follows how many parts they read, not how many minutes.
-- query_plan_join_swap_table = 'false' keeps the catalogs on the side of the join that ClickHouse
-- holds in memory. Where a table has no column statistics the planner sometimes chose the events.

-- Every minute: the last closed minutes of log records.
ALTER TABLE {database}.log_counts_1m_refresh MODIFY QUERY
SELECT
    g.Minute AS Minute,
    if((o.c_ServiceName > toDateTime(0)) AND (g.Minute >= (o.c_ServiceName + toIntervalSecond(120))), '__overflow__', g.ServiceName) AS ServiceName,
    if((o.c_SeverityText > toDateTime(0)) AND (g.Minute >= (o.c_SeverityText + toIntervalSecond(120))), '__overflow__', g.SeverityText) AS SeverityText,
    g.SeverityNumber AS SeverityNumber,
    if((o.c_ScopeName > toDateTime(0)) AND (g.Minute >= (o.c_ScopeName + toIntervalSecond(120))), '__overflow__', g.ScopeName) AS ScopeName,
    if(g.Minute >= (SELECT Since FROM {database}.rollup_dimension_changes WHERE (RollupFamily = 'log_counts') AND (Dimension = 'log.event_name')), if((o.c_EventName > toDateTime(0)) AND (g.Minute >= (o.c_EventName + toIntervalSecond(120))), '__overflow__', g.EventName), '') AS EventName,
    countMergeState(g.Logs) AS Logs,
    now64(3) AS ComputedAt
FROM
(
    SELECT
        toStartOfMinute(l.Timestamp) AS Minute,
        l.ServiceName AS ServiceName,
        l.SeverityText AS SeverityText,
        l.SeverityNumber AS SeverityNumber,
        l.ScopeName AS ScopeName,
        l.EventName AS EventName,
        countState() AS Logs
    FROM {database}.otel_logs AS l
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
    GROUP BY Minute, ServiceName, SeverityText, SeverityNumber, ScopeName, EventName
    UNION ALL
    SELECT
        toStartOfMinute(c.Slot) AS Minute,
        c.ServiceName AS ServiceName,
        e.SeverityText AS SeverityText,
        e.SeverityNumber AS SeverityNumber,
        r.ScopeName AS ScopeName,
        e.EventName AS EventName,
        c.Logs AS Logs
    FROM
    (
        SELECT
            toStartOfInterval(l.Timestamp, toIntervalSecond(10)) AS Slot,
            l.ServiceName AS ServiceName,
            l.EncodingId AS EncodingId,
            l.ResourceId AS ResourceId,
            countState() AS Logs
        FROM {database}.observation_events AS l
        WHERE (l.Timestamp >= greatest(toStartOfMinute(now()) - toIntervalHour(718), least(toStartOfMinute(now()) - toIntervalMinute(3), ifNull(coalesce(toStartOfMinute((
        SELECT max(last_success_time)
        FROM system.view_refreshes
        WHERE (database = '{database}') AND (view = 'log_counts_1m_refresh')
    )), (
        SELECT nullIf(max(Minute), toDateTime(0)) + toIntervalMinute(1)
        FROM {database}.log_counts_1m_mv
    )) - toIntervalMinute(2), toStartOfMinute(now()) - toIntervalHour(3))))) AND (l.Timestamp < toDateTime64(toStartOfMinute(now()), 9))
        GROUP BY ServiceName, Slot, EncodingId, ResourceId
    ) AS c
    INNER JOIN (SELECT EncodingId, EventName, SeverityText, SeverityNumber FROM {database}.observation_encodings FINAL) AS e ON e.EncodingId = c.EncodingId
    INNER JOIN (SELECT ResourceId, ScopeName FROM {database}.observation_resources FINAL) AS r ON r.ResourceId = c.ResourceId
) AS g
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
GROUP BY
    Minute,
    ServiceName,
    SeverityText,
    SeverityNumber,
    ScopeName,
    EventName
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144, max_bytes_before_external_group_by = 268435456, select_sequential_consistency = 1, optimize_aggregation_in_order = 1, query_plan_join_swap_table = 'false';

-- Every hour: the last three hours of minutes, for records that arrive late.
ALTER TABLE {database}.log_counts_1m_sweep MODIFY QUERY
SELECT
    g.Minute AS Minute,
    if((o.c_ServiceName > toDateTime(0)) AND (g.Minute >= (o.c_ServiceName + toIntervalSecond(120))), '__overflow__', g.ServiceName) AS ServiceName,
    if((o.c_SeverityText > toDateTime(0)) AND (g.Minute >= (o.c_SeverityText + toIntervalSecond(120))), '__overflow__', g.SeverityText) AS SeverityText,
    g.SeverityNumber AS SeverityNumber,
    if((o.c_ScopeName > toDateTime(0)) AND (g.Minute >= (o.c_ScopeName + toIntervalSecond(120))), '__overflow__', g.ScopeName) AS ScopeName,
    if(g.Minute >= (SELECT Since FROM {database}.rollup_dimension_changes WHERE (RollupFamily = 'log_counts') AND (Dimension = 'log.event_name')), if((o.c_EventName > toDateTime(0)) AND (g.Minute >= (o.c_EventName + toIntervalSecond(120))), '__overflow__', g.EventName), '') AS EventName,
    countMergeState(g.Logs) AS Logs,
    now64(3) AS ComputedAt
FROM
(
    SELECT
        toStartOfMinute(l.Timestamp) AS Minute,
        l.ServiceName AS ServiceName,
        l.SeverityText AS SeverityText,
        l.SeverityNumber AS SeverityNumber,
        l.ScopeName AS ScopeName,
        l.EventName AS EventName,
        countState() AS Logs
    FROM {database}.otel_logs AS l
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
    GROUP BY Minute, ServiceName, SeverityText, SeverityNumber, ScopeName, EventName
    UNION ALL
    SELECT
        toStartOfMinute(c.Slot) AS Minute,
        c.ServiceName AS ServiceName,
        e.SeverityText AS SeverityText,
        e.SeverityNumber AS SeverityNumber,
        r.ScopeName AS ScopeName,
        e.EventName AS EventName,
        c.Logs AS Logs
    FROM
    (
        SELECT
            toStartOfInterval(l.Timestamp, toIntervalSecond(10)) AS Slot,
            l.ServiceName AS ServiceName,
            l.EncodingId AS EncodingId,
            l.ResourceId AS ResourceId,
            countState() AS Logs
        FROM {database}.observation_events AS l
        WHERE (l.Timestamp >= greatest(toStartOfMinute(now()) - toIntervalHour(718), least(toStartOfHour(now()) - toIntervalHour(3), ifNull(toStartOfHour(coalesce(toStartOfMinute((
        SELECT max(last_success_time)
        FROM system.view_refreshes
        WHERE (database = '{database}') AND (view = 'log_counts_1m_sweep')
    )), (
        SELECT nullIf(max(Minute), toDateTime(0)) + toIntervalMinute(1)
        FROM {database}.log_counts_1m_mv
    ))) - toIntervalHour(2), toStartOfHour(now()) - toIntervalHour(3))))) AND (l.Timestamp < toDateTime64(toStartOfMinute(now()), 9))
        GROUP BY ServiceName, Slot, EncodingId, ResourceId
    ) AS c
    INNER JOIN (SELECT EncodingId, EventName, SeverityText, SeverityNumber FROM {database}.observation_encodings FINAL) AS e ON e.EncodingId = c.EncodingId
    INNER JOIN (SELECT ResourceId, ScopeName FROM {database}.observation_resources FINAL) AS r ON r.ResourceId = c.ResourceId
) AS g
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
GROUP BY
    Minute,
    ServiceName,
    SeverityText,
    SeverityNumber,
    ScopeName,
    EventName
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144, max_bytes_before_external_group_by = 268435456, select_sequential_consistency = 1, optimize_aggregation_in_order = 1, query_plan_join_swap_table = 'false';

-- The refreshes read the tables themselves now, and nothing else read this view.
DROP VIEW IF EXISTS {database}.log_counts_1m_source;
