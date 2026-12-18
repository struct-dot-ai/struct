CREATE DATABASE IF NOT EXISTS obs;
CREATE TABLE IF NOT EXISTS obs.observation_events
(
    `ServiceName` LowCardinality(String) CODEC(ZSTD(1)),
    `EncodingId` UInt64 CODEC(ZSTD(1)),
    `BindingId` UInt64 CODEC(ZSTD(1)),
    `ResourceId` UInt64 CODEC(ZSTD(1)),
    `Timestamp` DateTime64(9) CODEC(Delta(8), ZSTD(1)),
    `TraceId` FixedString(16) CODEC(ZSTD(1)),
    `SpanId` FixedString(8) CODEC(ZSTD(1)),
    `TraceFlags` UInt8 CODEC(ZSTD(1)),
    `EnclosingSpanId` FixedString(8) CODEC(ZSTD(1)),
    `BatchSeed` FixedString(16) CODEC(ZSTD(1)),
    `Position` UInt16 CODEC(ZSTD(1)),
    `StatePack` UInt32 CODEC(ZSTD(1)),
    `Int1` Int64 CODEC(ZSTD(1)),
    `Int2` Int64 CODEC(ZSTD(1)),
    `Int3` Int64 CODEC(ZSTD(1)),
    `Int4` Int64 CODEC(ZSTD(1)),
    `Int5` Int64 CODEC(ZSTD(1)),
    `Int6` Int64 CODEC(ZSTD(1)),
    `Int7` Int64 CODEC(ZSTD(1)),
    `Int8` Int64 CODEC(ZSTD(1)),
    `Float1` Float64 CODEC(ZSTD(1)),
    `Float2` Float64 CODEC(ZSTD(1)),
    `Float3` Float64 CODEC(ZSTD(1)),
    `Float4` Float64 CODEC(ZSTD(1)),
    `Float5` Float64 CODEC(ZSTD(1)),
    `Float6` Float64 CODEC(ZSTD(1)),
    `Float7` Float64 CODEC(ZSTD(1)),
    `Float8` Float64 CODEC(ZSTD(1)),
    `Bools` UInt8 CODEC(ZSTD(1)),
    `Str1` String CODEC(ZSTD(1)),
    `Str2` String CODEC(ZSTD(1)),
    `Str3` String CODEC(ZSTD(1)),
    `Str4` String CODEC(ZSTD(1)),
    `Str5` String CODEC(ZSTD(1)),
    `Str6` String CODEC(ZSTD(1)),
    `Str7` String CODEC(ZSTD(1)),
    `Str8` String CODEC(ZSTD(1)),
    `IngestedAt` DateTime64(9) DEFAULT now64(9) CODEC(ZSTD(1)),
    INDEX idx_trace_id TraceId TYPE bloom_filter(0.001) GRANULARITY 1,
    INDEX idx_ingested_at IngestedAt TYPE minmax GRANULARITY 1
)
ENGINE = MergeTree
PARTITION BY toDate(Timestamp)
PRIMARY KEY (ServiceName, toStartOfInterval(Timestamp, toIntervalSecond(10)))
ORDER BY (ServiceName, toStartOfInterval(Timestamp, toIntervalSecond(10)), EncodingId, Timestamp)
TTL toDateTime(Timestamp) + toIntervalDay(30)
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1;
ALTER TABLE obs.observation_events
    ADD INDEX IF NOT EXISTS idx_batch_seed BatchSeed TYPE bloom_filter(0.001) GRANULARITY 1;
