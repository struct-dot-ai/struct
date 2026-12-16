-- The Observation consumer's dead letters, when there is no queue: one row per record it refused
-- or batch it parked, beside the typed rows, kept 14 days. Timestamp is when ingest accepted the
-- batch; WrittenAt, when the row was stored. Envelope is the whole dead letter, which decodes alone;
-- the other columns are for finding rows. The runner sets the deduplication window on a plain
-- engine, as on the other tables writers insert into, so a retried insert is stored once.
CREATE TABLE IF NOT EXISTS {database}.observation_dead_letters
(
    `Timestamp` DateTime64(3) CODEC(Delta(8), ZSTD(1)),
    `Reason` LowCardinality(String),
    `Kind` Enum8('record' = 0, 'batch' = 1),
    `Envelope` String CODEC(ZSTD(1)),
    `WrittenAt` DateTime64(3) DEFAULT now64(3)
)
ENGINE = MergeTree
PARTITION BY toDate(Timestamp)
ORDER BY (Reason, Timestamp)
TTL toDateTime(Timestamp) + toIntervalDay(14)
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1;
