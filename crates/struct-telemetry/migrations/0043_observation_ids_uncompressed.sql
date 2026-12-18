-- Trace and span IDs are random, so ZSTD stores them no smaller and only costs CPU on every
-- insert and merge. New parts store them as they are. Parts already written keep ZSTD until a
-- merge rewrites them, so nothing is rewritten now.
ALTER TABLE {database}.observation_events
    MODIFY COLUMN TraceId CODEC(NONE),
    MODIFY COLUMN SpanId CODEC(NONE);
