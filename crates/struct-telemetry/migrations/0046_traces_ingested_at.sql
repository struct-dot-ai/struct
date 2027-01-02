-- Arrival-time cutovers per raw table and the span arrival view the planner's late-row probe
-- reads. Baseline 0001_baseline.sql created otel_traces and otel_logs with IngestedAt and
-- idx_ingested_at from the start, so every row in a self-hosted installation carries its insert
-- time.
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
