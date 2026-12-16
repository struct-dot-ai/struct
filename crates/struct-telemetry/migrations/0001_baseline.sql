-- Struct's telemetry schema in ClickHouse: where a new installation starts.
--
-- The runner applies this file, then every later file, in order, when Struct starts.
-- {database} stands for the ClickHouse database Struct is configured to use.
-- A statement may run more than once: a migration that stopped part-way runs again from its
-- first statement, so every statement here leaves what already exists as it is.

-- ============================================================================================
-- Raw telemetry, as the OpenTelemetry Collector's ClickHouse exporter inserts it
-- ============================================================================================
-- The exporter runs with create_schema: false, so these tables must exist before it starts.
-- Their columns are the exporter's (every column its INSERT names), then Struct's additions.
-- Rows are kept 30 days, a day's partition dropped whole.

-- Spans. CaptureCompletion is a span's struct.capture.completion attribute, and
-- IngestedAt is when ClickHouse stored the span.
CREATE TABLE IF NOT EXISTS {database}.otel_traces
(
    `Timestamp` DateTime64(9) CODEC(Delta(8), ZSTD(1)),
    `TraceId` String CODEC(ZSTD(1)),
    `SpanId` String CODEC(ZSTD(1)),
    `ParentSpanId` String CODEC(ZSTD(1)),
    `TraceState` String CODEC(ZSTD(1)),
    `SpanName` LowCardinality(String) CODEC(ZSTD(1)),
    `SpanKind` LowCardinality(String) CODEC(ZSTD(1)),
    `ServiceName` LowCardinality(String) CODEC(ZSTD(1)),
    `ResourceAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `ScopeName` String CODEC(ZSTD(1)),
    `ScopeVersion` String CODEC(ZSTD(1)),
    `SpanAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `Duration` UInt64 CODEC(ZSTD(1)),
    `StatusCode` LowCardinality(String) CODEC(ZSTD(1)),
    `StatusMessage` String CODEC(ZSTD(1)),
    `Events.Timestamp` Array(DateTime64(9)) CODEC(ZSTD(1)),
    `Events.Name` Array(LowCardinality(String)) CODEC(ZSTD(1)),
    `Events.Attributes` Array(Map(LowCardinality(String), String)) CODEC(ZSTD(1)),
    `Links.TraceId` Array(String) CODEC(ZSTD(1)),
    `Links.SpanId` Array(String) CODEC(ZSTD(1)),
    `Links.TraceState` Array(String) CODEC(ZSTD(1)),
    `Links.Attributes` Array(Map(LowCardinality(String), String)) CODEC(ZSTD(1)),
    `CaptureCompletion` LowCardinality(String) MATERIALIZED SpanAttributes['struct.capture.completion'] CODEC(ZSTD(1)),
    `IngestedAt` DateTime64(9) DEFAULT now64(9),
    INDEX idx_trace_id TraceId TYPE bloom_filter(0.001) GRANULARITY 1,
    INDEX idx_res_attr_key mapKeys(ResourceAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_res_attr_value mapValues(ResourceAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_span_attr_key mapKeys(SpanAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_span_attr_value mapValues(SpanAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_duration Duration TYPE minmax GRANULARITY 1,
    INDEX idx_op_name SpanAttributes['gen_ai.operation.name'] TYPE set(64) GRANULARITY 1,
    INDEX idx_conversation_id SpanAttributes['gen_ai.conversation.id'] TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_provider_name SpanAttributes['gen_ai.provider.name'] TYPE set(64) GRANULARITY 1,
    INDEX idx_tool_name SpanAttributes['gen_ai.tool.name'] TYPE set(64) GRANULARITY 1,
    INDEX idx_request_model SpanAttributes['gen_ai.request.model'] TYPE set(64) GRANULARITY 1,
    INDEX idx_ingested_at IngestedAt TYPE minmax GRANULARITY 1
)
ENGINE = MergeTree
PARTITION BY toDate(Timestamp)
ORDER BY (ServiceName, SpanName, toDateTime(Timestamp))
TTL toDateTime(Timestamp) + toIntervalDay(30)
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1;

-- Log records. IngestedAt is when ClickHouse stored the record, EventName the record's
-- event name, CaptureEventId its log.record.uid attribute, read when it is asked for.
CREATE TABLE IF NOT EXISTS {database}.otel_logs
(
    `Timestamp` DateTime64(9) CODEC(Delta(8), ZSTD(1)),
    `TimestampTime` DateTime DEFAULT toDateTime(Timestamp),
    `TraceId` String CODEC(ZSTD(1)),
    `SpanId` String CODEC(ZSTD(1)),
    `TraceFlags` UInt8,
    `SeverityText` LowCardinality(String) CODEC(ZSTD(1)),
    `SeverityNumber` UInt8,
    `ServiceName` LowCardinality(String) CODEC(ZSTD(1)),
    `Body` String CODEC(ZSTD(1)),
    `ResourceSchemaUrl` LowCardinality(String) CODEC(ZSTD(1)),
    `ResourceAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `ScopeSchemaUrl` LowCardinality(String) CODEC(ZSTD(1)),
    `ScopeName` String CODEC(ZSTD(1)),
    `ScopeVersion` LowCardinality(String) CODEC(ZSTD(1)),
    `ScopeAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `LogAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `IngestedAt` DateTime64(9) DEFAULT now64(9),
    `EventName` LowCardinality(String) DEFAULT '',
    `CaptureEventId` String ALIAS LogAttributes['log.record.uid'],
    INDEX idx_trace_id TraceId TYPE bloom_filter(0.001) GRANULARITY 1,
    INDEX idx_res_attr_key mapKeys(ResourceAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_res_attr_value mapValues(ResourceAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_scope_attr_key mapKeys(ScopeAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_scope_attr_value mapValues(ScopeAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_log_attr_key mapKeys(LogAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_log_attr_value mapValues(LogAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_body Body TYPE tokenbf_v1(32768, 3, 0) GRANULARITY 8,
    INDEX idx_log_attr_value_tokens mapValues(LogAttributes) TYPE tokenbf_v1(32768, 3, 0) GRANULARITY 8,
    INDEX idx_log_conversation_id LogAttributes['gen_ai.conversation.id'] TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_ingested_at IngestedAt TYPE minmax GRANULARITY 1
)
ENGINE = MergeTree
PARTITION BY toDate(TimestampTime)
PRIMARY KEY (ServiceName, TimestampTime)
ORDER BY (ServiceName, TimestampTime, Timestamp)
TTL TimestampTime + toIntervalDay(30)
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1;

-- Gauge points. SeriesHash identifies a point's series: its service, resource,
-- scope, metric name and attributes.
CREATE TABLE IF NOT EXISTS {database}.otel_metrics_gauge
(
    `ResourceAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `ResourceSchemaUrl` String CODEC(ZSTD(1)),
    `ScopeName` String CODEC(ZSTD(1)),
    `ScopeVersion` String CODEC(ZSTD(1)),
    `ScopeAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `ScopeDroppedAttrCount` UInt32 CODEC(ZSTD(1)),
    `ScopeSchemaUrl` String CODEC(ZSTD(1)),
    `ServiceName` LowCardinality(String) CODEC(ZSTD(1)),
    `MetricName` String CODEC(ZSTD(1)),
    `MetricDescription` String CODEC(ZSTD(1)),
    `MetricUnit` String CODEC(ZSTD(1)),
    `Attributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `StartTimeUnix` DateTime64(9) CODEC(Delta(8), ZSTD(1)),
    `TimeUnix` DateTime64(9) CODEC(Delta(8), ZSTD(1)),
    `Value` Float64 CODEC(ZSTD(1)),
    `Flags` UInt32 CODEC(ZSTD(1)),
    `Exemplars.FilteredAttributes` Array(Map(LowCardinality(String), String)) CODEC(ZSTD(1)),
    `Exemplars.TimeUnix` Array(DateTime64(9)) CODEC(ZSTD(1)),
    `Exemplars.Value` Array(Float64) CODEC(ZSTD(1)),
    `Exemplars.SpanId` Array(String) CODEC(ZSTD(1)),
    `Exemplars.TraceId` Array(String) CODEC(ZSTD(1)),
    `SeriesHash` UInt64 MATERIALIZED cityHash64(ServiceName, ResourceSchemaUrl, toString(mapSort(ResourceAttributes)), ScopeName, ScopeVersion, ScopeSchemaUrl, toString(mapSort(ScopeAttributes)), MetricName, toString(mapSort(Attributes))) CODEC(ZSTD(1)),
    INDEX idx_res_attr_key mapKeys(ResourceAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_res_attr_value mapValues(ResourceAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_scope_attr_key mapKeys(ScopeAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_scope_attr_value mapValues(ScopeAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_attr_key mapKeys(Attributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_attr_value mapValues(Attributes) TYPE bloom_filter(0.01) GRANULARITY 1
)
ENGINE = MergeTree
PARTITION BY toDate(TimeUnix)
ORDER BY (ServiceName, MetricName, Attributes, toUnixTimestamp64Nano(TimeUnix))
TTL toDateTime(TimeUnix) + toIntervalDay(30)
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1;

-- Sum (counter) points, with SeriesHash as on gauges.
CREATE TABLE IF NOT EXISTS {database}.otel_metrics_sum
(
    `ResourceAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `ResourceSchemaUrl` String CODEC(ZSTD(1)),
    `ScopeName` String CODEC(ZSTD(1)),
    `ScopeVersion` String CODEC(ZSTD(1)),
    `ScopeAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `ScopeDroppedAttrCount` UInt32 CODEC(ZSTD(1)),
    `ScopeSchemaUrl` String CODEC(ZSTD(1)),
    `ServiceName` LowCardinality(String) CODEC(ZSTD(1)),
    `MetricName` String CODEC(ZSTD(1)),
    `MetricDescription` String CODEC(ZSTD(1)),
    `MetricUnit` String CODEC(ZSTD(1)),
    `Attributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `StartTimeUnix` DateTime64(9) CODEC(Delta(8), ZSTD(1)),
    `TimeUnix` DateTime64(9) CODEC(Delta(8), ZSTD(1)),
    `Value` Float64 CODEC(ZSTD(1)),
    `Flags` UInt32 CODEC(ZSTD(1)),
    `Exemplars.FilteredAttributes` Array(Map(LowCardinality(String), String)) CODEC(ZSTD(1)),
    `Exemplars.TimeUnix` Array(DateTime64(9)) CODEC(ZSTD(1)),
    `Exemplars.Value` Array(Float64) CODEC(ZSTD(1)),
    `Exemplars.SpanId` Array(String) CODEC(ZSTD(1)),
    `Exemplars.TraceId` Array(String) CODEC(ZSTD(1)),
    `AggregationTemporality` Int32 CODEC(ZSTD(1)),
    `IsMonotonic` Bool CODEC(Delta(1), ZSTD(1)),
    `SeriesHash` UInt64 MATERIALIZED cityHash64(ServiceName, ResourceSchemaUrl, toString(mapSort(ResourceAttributes)), ScopeName, ScopeVersion, ScopeSchemaUrl, toString(mapSort(ScopeAttributes)), MetricName, toString(mapSort(Attributes))) CODEC(ZSTD(1)),
    INDEX idx_res_attr_key mapKeys(ResourceAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_res_attr_value mapValues(ResourceAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_scope_attr_key mapKeys(ScopeAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_scope_attr_value mapValues(ScopeAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_attr_key mapKeys(Attributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_attr_value mapValues(Attributes) TYPE bloom_filter(0.01) GRANULARITY 1
)
ENGINE = MergeTree
PARTITION BY toDate(TimeUnix)
ORDER BY (ServiceName, MetricName, Attributes, toUnixTimestamp64Nano(TimeUnix))
TTL toDateTime(TimeUnix) + toIntervalDay(30)
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1;

-- Explicit-bucket histogram points, with SeriesHash as on gauges.
CREATE TABLE IF NOT EXISTS {database}.otel_metrics_histogram
(
    `ResourceAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `ResourceSchemaUrl` String CODEC(ZSTD(1)),
    `ScopeName` String CODEC(ZSTD(1)),
    `ScopeVersion` String CODEC(ZSTD(1)),
    `ScopeAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `ScopeDroppedAttrCount` UInt32 CODEC(ZSTD(1)),
    `ScopeSchemaUrl` String CODEC(ZSTD(1)),
    `ServiceName` LowCardinality(String) CODEC(ZSTD(1)),
    `MetricName` String CODEC(ZSTD(1)),
    `MetricDescription` String CODEC(ZSTD(1)),
    `MetricUnit` String CODEC(ZSTD(1)),
    `Attributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `StartTimeUnix` DateTime64(9) CODEC(Delta(8), ZSTD(1)),
    `TimeUnix` DateTime64(9) CODEC(Delta(8), ZSTD(1)),
    `Count` UInt64 CODEC(Delta(8), ZSTD(1)),
    `Sum` Float64 CODEC(ZSTD(1)),
    `BucketCounts` Array(UInt64) CODEC(ZSTD(1)),
    `ExplicitBounds` Array(Float64) CODEC(ZSTD(1)),
    `Exemplars.FilteredAttributes` Array(Map(LowCardinality(String), String)) CODEC(ZSTD(1)),
    `Exemplars.TimeUnix` Array(DateTime64(9)) CODEC(ZSTD(1)),
    `Exemplars.Value` Array(Float64) CODEC(ZSTD(1)),
    `Exemplars.SpanId` Array(String) CODEC(ZSTD(1)),
    `Exemplars.TraceId` Array(String) CODEC(ZSTD(1)),
    `Flags` UInt32 CODEC(ZSTD(1)),
    `Min` Float64 CODEC(ZSTD(1)),
    `Max` Float64 CODEC(ZSTD(1)),
    `AggregationTemporality` Int32 CODEC(ZSTD(1)),
    `SeriesHash` UInt64 MATERIALIZED cityHash64(ServiceName, ResourceSchemaUrl, toString(mapSort(ResourceAttributes)), ScopeName, ScopeVersion, ScopeSchemaUrl, toString(mapSort(ScopeAttributes)), MetricName, toString(mapSort(Attributes))) CODEC(ZSTD(1)),
    INDEX idx_res_attr_key mapKeys(ResourceAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_res_attr_value mapValues(ResourceAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_scope_attr_key mapKeys(ScopeAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_scope_attr_value mapValues(ScopeAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_attr_key mapKeys(Attributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_attr_value mapValues(Attributes) TYPE bloom_filter(0.01) GRANULARITY 1
)
ENGINE = MergeTree
PARTITION BY toDate(TimeUnix)
ORDER BY (ServiceName, MetricName, Attributes, toUnixTimestamp64Nano(TimeUnix))
TTL toDateTime(TimeUnix) + toIntervalDay(30)
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1;

-- Exponential histogram points, with SeriesHash as on gauges.
CREATE TABLE IF NOT EXISTS {database}.otel_metrics_exponential_histogram
(
    `ResourceAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `ResourceSchemaUrl` String CODEC(ZSTD(1)),
    `ScopeName` String CODEC(ZSTD(1)),
    `ScopeVersion` String CODEC(ZSTD(1)),
    `ScopeAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `ScopeDroppedAttrCount` UInt32 CODEC(ZSTD(1)),
    `ScopeSchemaUrl` String CODEC(ZSTD(1)),
    `ServiceName` LowCardinality(String) CODEC(ZSTD(1)),
    `MetricName` String CODEC(ZSTD(1)),
    `MetricDescription` String CODEC(ZSTD(1)),
    `MetricUnit` String CODEC(ZSTD(1)),
    `Attributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `StartTimeUnix` DateTime64(9) CODEC(Delta(8), ZSTD(1)),
    `TimeUnix` DateTime64(9) CODEC(Delta(8), ZSTD(1)),
    `Count` UInt64 CODEC(Delta(8), ZSTD(1)),
    `Sum` Float64 CODEC(ZSTD(1)),
    `Scale` Int32 CODEC(ZSTD(1)),
    `ZeroCount` UInt64 CODEC(ZSTD(1)),
    `PositiveOffset` Int32 CODEC(ZSTD(1)),
    `PositiveBucketCounts` Array(UInt64) CODEC(ZSTD(1)),
    `NegativeOffset` Int32 CODEC(ZSTD(1)),
    `NegativeBucketCounts` Array(UInt64) CODEC(ZSTD(1)),
    `Exemplars.FilteredAttributes` Array(Map(LowCardinality(String), String)) CODEC(ZSTD(1)),
    `Exemplars.TimeUnix` Array(DateTime64(9)) CODEC(ZSTD(1)),
    `Exemplars.Value` Array(Float64) CODEC(ZSTD(1)),
    `Exemplars.SpanId` Array(String) CODEC(ZSTD(1)),
    `Exemplars.TraceId` Array(String) CODEC(ZSTD(1)),
    `Flags` UInt32 CODEC(ZSTD(1)),
    `Min` Float64 CODEC(ZSTD(1)),
    `Max` Float64 CODEC(ZSTD(1)),
    `AggregationTemporality` Int32 CODEC(ZSTD(1)),
    `SeriesHash` UInt64 MATERIALIZED cityHash64(ServiceName, ResourceSchemaUrl, toString(mapSort(ResourceAttributes)), ScopeName, ScopeVersion, ScopeSchemaUrl, toString(mapSort(ScopeAttributes)), MetricName, toString(mapSort(Attributes))) CODEC(ZSTD(1)),
    INDEX idx_res_attr_key mapKeys(ResourceAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_res_attr_value mapValues(ResourceAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_scope_attr_key mapKeys(ScopeAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_scope_attr_value mapValues(ScopeAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_attr_key mapKeys(Attributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_attr_value mapValues(Attributes) TYPE bloom_filter(0.01) GRANULARITY 1
)
ENGINE = MergeTree
PARTITION BY toDate(TimeUnix)
ORDER BY (ServiceName, MetricName, Attributes, toUnixTimestamp64Nano(TimeUnix))
TTL toDateTime(TimeUnix) + toIntervalDay(30)
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1;

-- Summary points.
CREATE TABLE IF NOT EXISTS {database}.otel_metrics_summary
(
    `ResourceAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `ResourceSchemaUrl` String CODEC(ZSTD(1)),
    `ScopeName` String CODEC(ZSTD(1)),
    `ScopeVersion` String CODEC(ZSTD(1)),
    `ScopeAttributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `ScopeDroppedAttrCount` UInt32 CODEC(ZSTD(1)),
    `ScopeSchemaUrl` String CODEC(ZSTD(1)),
    `ServiceName` LowCardinality(String) CODEC(ZSTD(1)),
    `MetricName` String CODEC(ZSTD(1)),
    `MetricDescription` String CODEC(ZSTD(1)),
    `MetricUnit` String CODEC(ZSTD(1)),
    `Attributes` Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    `StartTimeUnix` DateTime64(9) CODEC(Delta(8), ZSTD(1)),
    `TimeUnix` DateTime64(9) CODEC(Delta(8), ZSTD(1)),
    `Count` UInt64 CODEC(Delta(8), ZSTD(1)),
    `Sum` Float64 CODEC(ZSTD(1)),
    `ValueAtQuantiles.Quantile` Array(Float64) CODEC(ZSTD(1)),
    `ValueAtQuantiles.Value` Array(Float64) CODEC(ZSTD(1)),
    `Flags` UInt32 CODEC(ZSTD(1)),
    INDEX idx_res_attr_key mapKeys(ResourceAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_res_attr_value mapValues(ResourceAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_scope_attr_key mapKeys(ScopeAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_scope_attr_value mapValues(ScopeAttributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_attr_key mapKeys(Attributes) TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_attr_value mapValues(Attributes) TYPE bloom_filter(0.01) GRANULARITY 1
)
ENGINE = MergeTree
PARTITION BY toDate(TimeUnix)
ORDER BY (ServiceName, MetricName, Attributes, toUnixTimestamp64Nano(TimeUnix))
TTL toDateTime(TimeUnix) + toIntervalDay(30)
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1;

-- ============================================================================================
-- Observations, as the Observation writer inserts them
-- ============================================================================================
-- Typed rows: each Observation's fields sit in numbered value slots that its encoding names.
-- Records are kept 30 days; a catalog row 30 days after it was last seen.

-- One row per Observation event.
CREATE TABLE IF NOT EXISTS {database}.observation_events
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

-- One row per contribution to an Observation span.
CREATE TABLE IF NOT EXISTS {database}.observation_spans
(
    `ServiceName` LowCardinality(String) CODEC(ZSTD(1)),
    `EncodingId` UInt64 CODEC(ZSTD(1)),
    `BindingId` UInt64 CODEC(ZSTD(1)),
    `ResourceId` UInt64 CODEC(ZSTD(1)),
    `Contribution` UInt8 CODEC(ZSTD(1)),
    `Contributions` UInt16 CODEC(ZSTD(1)),
    `Timestamp` DateTime64(9) CODEC(Delta(8), ZSTD(1)),
    `Duration` UInt64 CODEC(ZSTD(1)),
    `TraceId` FixedString(16) CODEC(ZSTD(1)),
    `SpanId` FixedString(8) CODEC(ZSTD(1)),
    `ParentSpanId` FixedString(8) CODEC(ZSTD(1)),
    `TraceFlags` UInt8 CODEC(ZSTD(1)),
    `TraceState` String DEFAULT '' CODEC(ZSTD(1)),
    `StatusCode` Enum8('Unset' = 0, 'Ok' = 1, 'Error' = 2) CODEC(ZSTD(1)),
    `StatusMessage` String CODEC(ZSTD(1)),
    `Completion` Enum8('complete' = 0, 'stopped' = 1, 'expired' = 2, 'shutdown' = 3) CODEC(ZSTD(1)),
    `ContributionCompletion` Enum8('complete' = 0, 'stopped' = 1, 'expired' = 2, 'shutdown' = 3) CODEC(ZSTD(1)),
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
    `Links.TraceId` Array(FixedString(16)) CODEC(ZSTD(1)),
    `Links.SpanId` Array(FixedString(8)) CODEC(ZSTD(1)),
    `Links.TraceState` Array(String) CODEC(ZSTD(1)),
    `Links.Attributes` Array(Map(LowCardinality(String), String)) CODEC(ZSTD(1)),
    `IngestedAt` DateTime64(9) DEFAULT now64(9) CODEC(ZSTD(1)),
    INDEX idx_trace_id TraceId TYPE bloom_filter(0.001) GRANULARITY 1,
    INDEX idx_duration Duration TYPE minmax GRANULARITY 1,
    INDEX idx_ingested_at IngestedAt TYPE minmax GRANULARITY 1
)
ENGINE = MergeTree
PARTITION BY toDate(Timestamp)
ORDER BY (ServiceName, EncodingId, Timestamp)
TTL toDateTime(Timestamp) + toIntervalDay(30)
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1;

-- What an EncodingId names: the Observation's output and its field slots.
CREATE TABLE IF NOT EXISTS {database}.observation_encodings
(
    `EncodingId` UInt64,
    `DefinitionId` String,
    `OutputId` String,
    `EventName` String,
    `SeverityText` String,
    `SeverityNumber` UInt8,
    `SpanKind` String,
    `SpanNameLiteral` String,
    `SpanNameField` Int16,
    `MetricName` String,
    `MetricKind` LowCardinality(String),
    `MetricUnit` String,
    `MetricDescription` String,
    `AggregationTemporality` Int32,
    `IsMonotonic` Bool,
    `ExplicitBounds` Array(Float64),
    `FieldNames` Array(String),
    `FieldSlots` Array(LowCardinality(String)),
    `StaticAttributes` Map(LowCardinality(String), String),
    `LastSeen` DateTime
)
ENGINE = ReplacingMergeTree(LastSeen)
ORDER BY (EncodingId)
TTL LastSeen + toIntervalDay(30)
SETTINGS index_granularity = 8192;

-- What a BindingId names: the Observation and where in the code it is captured.
CREATE TABLE IF NOT EXISTS {database}.observation_bindings
(
    `BindingId` UInt64,
    `EncodingId` UInt64,
    `ObservationId` String,
    `Owner` String,
    `PublicationRevision` UInt64,
    `CodeFunctionName` Nullable(String),
    `CodeFilePath` Nullable(String),
    `CodeLineNumber` Nullable(UInt64),
    `LastSeen` DateTime
)
ENGINE = ReplacingMergeTree(LastSeen)
ORDER BY (BindingId)
TTL LastSeen + toIntervalDay(30)
SETTINGS index_granularity = 8192;

-- What a ResourceId names: the resource and scope of the records.
CREATE TABLE IF NOT EXISTS {database}.observation_resources
(
    `ResourceId` UInt64,
    `ResourceSchemaUrl` String,
    `ResourceAttributes` Map(LowCardinality(String), String),
    `ScopeName` String,
    `ScopeVersion` String,
    `ScopeSchemaUrl` String,
    `ScopeAttributes` Map(LowCardinality(String), String),
    `LastSeen` DateTime
)
ENGINE = ReplacingMergeTree(LastSeen)
ORDER BY (ResourceId)
TTL LastSeen + toIntervalDay(30)
SETTINGS index_granularity = 8192;

-- ============================================================================================
-- Rollups
-- ============================================================================================
-- Refreshable views below write them, off the insert path: each run recomputes whole buckets
-- and appends them, and the newest computation of a bucket replaces older ones
-- (ReplacingMergeTree on ComputedAt), so readers read them FINAL.

-- Spans per minute by service, operation, kind, status and common HTTP and
-- GenAI attributes: calls, errors, durations and duration buckets. Kept 30 days.
CREATE TABLE IF NOT EXISTS {database}.span_metrics_1m_mv
(
    `Minute` DateTime,
    `ServiceName` LowCardinality(String),
    `SpanName` LowCardinality(String),
    `SpanKind` LowCardinality(String),
    `StatusCode` LowCardinality(String),
    `HttpRoute` LowCardinality(String),
    `HttpStatusCode` LowCardinality(String),
    `HttpStatusCodeAny` LowCardinality(String),
    `DeploymentEnvironmentAny` LowCardinality(String),
    `HttpMethod` LowCardinality(String),
    `DeploymentEnvironment` LowCardinality(String),
    `GenAiProvider` LowCardinality(String),
    `GenAiModel` LowCardinality(String),
    `GenAiOperation` LowCardinality(String),
    `GenAiTool` LowCardinality(String),
    `Calls` AggregateFunction(count),
    `Errors` AggregateFunction(count),
    `DurationSumNs` AggregateFunction(sum, UInt64),
    `DurationMinNs` AggregateFunction(min, UInt64),
    `DurationMaxNs` AggregateFunction(max, UInt64),
    `DurationLeCounts` AggregateFunction(sumForEach, Array(UInt64)),
    `ComputedAt` DateTime64(3)
)
ENGINE = ReplacingMergeTree(ComputedAt)
PARTITION BY toDate(Minute)
PRIMARY KEY (ServiceName, Minute, SpanName, SpanKind, StatusCode, HttpRoute, HttpStatusCode, HttpMethod, DeploymentEnvironment, GenAiProvider, GenAiModel, GenAiOperation, GenAiTool)
ORDER BY (ServiceName, Minute, SpanName, SpanKind, StatusCode, HttpRoute, HttpStatusCode, HttpMethod, DeploymentEnvironment, GenAiProvider, GenAiModel, GenAiOperation, GenAiTool, HttpStatusCodeAny, DeploymentEnvironmentAny)
TTL Minute + toIntervalDay(30)
SETTINGS ttl_only_drop_parts = 1, index_granularity = 8192;

-- The same per hour, from the minutes. Kept 365 days.
CREATE TABLE IF NOT EXISTS {database}.span_metrics_1h_mv
(
    `Hour` DateTime,
    `ServiceName` LowCardinality(String),
    `SpanName` LowCardinality(String),
    `SpanKind` LowCardinality(String),
    `StatusCode` LowCardinality(String),
    `HttpRoute` LowCardinality(String),
    `HttpStatusCode` LowCardinality(String),
    `HttpStatusCodeAny` LowCardinality(String),
    `DeploymentEnvironmentAny` LowCardinality(String),
    `HttpMethod` LowCardinality(String),
    `DeploymentEnvironment` LowCardinality(String),
    `GenAiProvider` LowCardinality(String),
    `GenAiModel` LowCardinality(String),
    `GenAiOperation` LowCardinality(String),
    `GenAiTool` LowCardinality(String),
    `Calls` AggregateFunction(count),
    `Errors` AggregateFunction(count),
    `DurationSumNs` AggregateFunction(sum, UInt64),
    `DurationMinNs` AggregateFunction(min, UInt64),
    `DurationMaxNs` AggregateFunction(max, UInt64),
    `DurationLeCounts` AggregateFunction(sumForEach, Array(UInt64)),
    `ComputedAt` DateTime64(3)
)
ENGINE = ReplacingMergeTree(ComputedAt)
PARTITION BY toYYYYMM(Hour)
PRIMARY KEY (ServiceName, Hour, SpanName, SpanKind, StatusCode, HttpRoute, HttpStatusCode, HttpMethod, DeploymentEnvironment, GenAiProvider, GenAiModel, GenAiOperation, GenAiTool)
ORDER BY (ServiceName, Hour, SpanName, SpanKind, StatusCode, HttpRoute, HttpStatusCode, HttpMethod, DeploymentEnvironment, GenAiProvider, GenAiModel, GenAiOperation, GenAiTool, HttpStatusCodeAny, DeploymentEnvironmentAny)
TTL Hour + toIntervalDay(365)
SETTINGS ttl_only_drop_parts = 1, index_granularity = 8192;

-- Log records per minute by service, severity, scope and event name. Kept 30 days.
CREATE TABLE IF NOT EXISTS {database}.log_counts_1m_mv
(
    `Minute` DateTime,
    `ServiceName` LowCardinality(String),
    `SeverityText` LowCardinality(String),
    `SeverityNumber` UInt8,
    `ScopeName` LowCardinality(String),
    `Logs` AggregateFunction(count),
    `ComputedAt` DateTime64(3),
    `EventName` LowCardinality(String)
)
ENGINE = ReplacingMergeTree(ComputedAt)
PARTITION BY toDate(Minute)
PRIMARY KEY (ServiceName, Minute, SeverityNumber, SeverityText, ScopeName)
ORDER BY (ServiceName, Minute, SeverityNumber, SeverityText, ScopeName, EventName)
TTL Minute + toIntervalDay(30)
SETTINGS ttl_only_drop_parts = 1, index_granularity = 8192;

-- The same per hour, from the minutes. Kept 365 days.
CREATE TABLE IF NOT EXISTS {database}.log_counts_1h_mv
(
    `Hour` DateTime,
    `ServiceName` LowCardinality(String),
    `SeverityText` LowCardinality(String),
    `SeverityNumber` UInt8,
    `ScopeName` LowCardinality(String),
    `Logs` AggregateFunction(count),
    `ComputedAt` DateTime64(3),
    `EventName` LowCardinality(String)
)
ENGINE = ReplacingMergeTree(ComputedAt)
PARTITION BY toYYYYMM(Hour)
PRIMARY KEY (ServiceName, Hour, SeverityNumber, SeverityText, ScopeName)
ORDER BY (ServiceName, Hour, SeverityNumber, SeverityText, ScopeName, EventName)
TTL Hour + toIntervalDay(365)
SETTINGS ttl_only_drop_parts = 1, index_granularity = 8192;

-- Each metric series per hour: first, last, minimum, maximum, sum and increase.
-- Kept 365 days.
CREATE TABLE IF NOT EXISTS {database}.metric_series_1h_mv
(
    `Hour` DateTime,
    `MetricType` LowCardinality(String),
    `MetricName` String,
    `ServiceName` LowCardinality(String),
    `SeriesId` UInt64,
    `ResourceSchemaUrl` String,
    `ResourceAttributes` Map(LowCardinality(String), String),
    `ScopeName` String,
    `ScopeVersion` String,
    `ScopeSchemaUrl` String,
    `ScopeAttributes` Map(LowCardinality(String), String),
    `Attributes` Map(LowCardinality(String), String),
    `MetricUnit` String,
    `FirstAggregationTemporality` Int32,
    `AggregationTemporality` Int32,
    `IsMonotonic` Bool,
    `Samples` UInt64,
    `FirstTime` DateTime64(9),
    `FirstValue` Float64,
    `LastTime` DateTime64(9),
    `LastValue` Float64,
    `MinValue` Float64,
    `MaxValue` Float64,
    `SumValue` Float64,
    `Increase` Float64,
    `Resets` UInt32,
    `FirstExplicitBounds` Array(Float64),
    `ExplicitBounds` Array(Float64),
    `FirstCount` UInt64,
    `FirstSum` Float64,
    `FirstBucketCounts` Array(UInt64),
    `LastCount` UInt64,
    `LastSum` Float64,
    `LastBucketCounts` Array(UInt64),
    `CountIncrease` Float64,
    `SumIncrease` Float64,
    `BucketIncrease` Array(Float64),
    `ComputedAt` DateTime64(3)
)
ENGINE = ReplacingMergeTree(ComputedAt)
PARTITION BY toYYYYMM(Hour)
ORDER BY (MetricName, MetricType, ServiceName, SeriesId, Hour)
TTL Hour + toIntervalDay(365)
SETTINGS ttl_only_drop_parts = 1, index_granularity = 8192;

-- Dimensions with more than 2,000 distinct values in an hour. From two minutes
-- after a dimension is recorded, the minute rollups store its values as __overflow__,
-- and queries on it read raw rows. A record is permanent.
CREATE TABLE IF NOT EXISTS {database}.rollup_overflow_mv
(
    `RollupFamily` LowCardinality(String),
    `Dimension` LowCardinality(String),
    `DistinctValues` UInt64,
    `DetectedAt` DateTime,
    `RecordedAt` DateTime DEFAULT now()
)
ENGINE = ReplacingMergeTree(DetectedAt)
ORDER BY (RollupFamily, Dimension)
SETTINGS index_granularity = 8192;

-- ============================================================================================
-- What the refreshes read
-- ============================================================================================

-- The time from which the rollups hold each of these dimensions; the planner reads raw rows
-- for earlier times. A new installation has every dimension from the start.
CREATE VIEW IF NOT EXISTS {database}.rollup_dimension_changes
AS SELECT
    r.1 AS RollupFamily,
    r.2 AS Dimension,
    r.3 AS Since
FROM
(
    SELECT arrayJoin([('log_counts', 'log.event_name', toDateTime('1970-01-01 00:00:00', 'UTC')), ('span_metrics', 'http.response.status_code', toDateTime('1970-01-01 00:00:00', 'UTC')), ('span_metrics', 'resource.deployment.environment', toDateTime('1970-01-01 00:00:00', 'UTC')), ('span_metrics', 'struct.capture.completion', toDateTime('1970-01-01 00:00:00', 'UTC'))]) AS r
);

-- Spans from both sources, for the span refreshes: raw spans, and typed
-- Observation spans joined to their catalogs, a span of several contributions as one span.
-- Its expressions decode each field the rollups read, written out for each field.
CREATE VIEW IF NOT EXISTS {database}.span_metrics_1m_source
SQL SECURITY INVOKER
AS SELECT
    Timestamp,
    ServiceName,
    SpanName,
    SpanKind,
    StatusCode,
    Duration,
    CaptureCompletion,
    SpanAttributes,
    ResourceAttributes
FROM
(
    SELECT
        Timestamp,
        ServiceName,
        SpanName,
        SpanKind,
        StatusCode,
        Duration,
        CaptureCompletion,
        SpanAttributes,
        ResourceAttributes
    FROM {database}.otel_traces
    UNION ALL
    SELECT
        s.Timestamp AS Timestamp,
        s.ServiceName AS ServiceName,
        if(if(if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) >= 0, ((if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) >= 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) < 8) AND startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1], 'Str') AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1)), 0)), 15) IN (0, 8)) AND (multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1], 7))), 'true', 'false'), '') != '')), e.SpanNameLiteral != ''), if(if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) >= 0, multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1], 7))), 'true', 'false'), ''), e.SpanNameLiteral), e.SpanNameLiteral) AS SpanName,
        e.SpanKind AS SpanKind,
        toString(s.StatusCode) AS StatusCode,
        s.Duration AS Duration,
        if(s.Completion = 'complete', 'complete', 'incomplete') AS CaptureCompletion,
        CAST(map('http.route', if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'http.route'), '', e.StaticAttributes['http.route'])), 'http.response.status_code', if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'http.response.status_code'), '', e.StaticAttributes['http.response.status_code'])), 'http.request.method', if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'http.request.method'), '', e.StaticAttributes['http.request.method'])), 'gen_ai.provider.name', if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'gen_ai.provider.name'), '', e.StaticAttributes['gen_ai.provider.name'])), 'gen_ai.request.model', if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'gen_ai.request.model'), '', e.StaticAttributes['gen_ai.request.model'])), 'gen_ai.operation.name', if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'gen_ai.operation.name'), '', e.StaticAttributes['gen_ai.operation.name'])), 'gen_ai.tool.name', if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'gen_ai.tool.name'), '', e.StaticAttributes['gen_ai.tool.name'])), 'http.status_code', if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'http.status_code'), '', e.StaticAttributes['http.status_code']))), 'Map(LowCardinality(String), String)') AS SpanAttributes,
        r.ResourceAttributes AS ResourceAttributes
    FROM {database}.observation_spans AS s
    INNER JOIN
    (
        SELECT
            EncodingId,
            SpanKind,
            SpanNameLiteral,
            SpanNameField,
            FieldNames,
            FieldSlots,
            StaticAttributes
        FROM {database}.observation_encodings
        FINAL
    ) AS e ON e.EncodingId = s.EncodingId
    INNER JOIN
    (
        SELECT
            ResourceId,
            ResourceAttributes
        FROM {database}.observation_resources
        FINAL
    ) AS r ON r.ResourceId = s.ResourceId
    WHERE (s.Contributions = 1) AND (s.Completion = 'complete')
    UNION ALL
    SELECT * EXCEPT Copies
    FROM
    (
        SELECT
            s.Timestamp AS Timestamp,
            countIf(s.Contribution = 0) AS Copies,
            any(s.ServiceName) AS ServiceName,
            ifNull(nullIf(argMaxIf(if(if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) >= 0, multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1], 7))), 'true', 'false'), ''), e.SpanNameLiteral), s.Contribution, if(if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) >= 0, ((if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) >= 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) < 8) AND startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1], 'Str') AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1)), 0)), 15) IN (0, 8)) AND (multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), e.SpanNameField, -1) + 1], 7))), 'true', 'false'), '') != '')), e.SpanNameLiteral != '')), ''), argMin(e.SpanNameLiteral, s.Contribution)) AS SpanName,
            argMin(e.SpanKind, s.Contribution) AS SpanKind,
            any(toString(s.StatusCode)) AS StatusCode,
            any(s.Duration) AS Duration,
            any(if(s.Completion = 'complete', 'complete', 'incomplete')) AS CaptureCompletion,
            CAST(map('http.route', argMaxIf(if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'http.route'), '', e.StaticAttributes['http.route'])), s.Contribution, if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0) > 0, ((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.route'), 0) - 1), 0)), 15) IN (0, 8))), (NOT has(e.FieldNames, 'http.route')) AND mapContains(e.StaticAttributes, 'http.route'))), 'http.response.status_code', argMaxIf(if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'http.response.status_code'), '', e.StaticAttributes['http.response.status_code'])), s.Contribution, if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0) > 0, ((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.response.status_code'), 0) - 1), 0)), 15) IN (0, 8))), (NOT has(e.FieldNames, 'http.response.status_code')) AND mapContains(e.StaticAttributes, 'http.response.status_code'))), 'http.request.method', argMaxIf(if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'http.request.method'), '', e.StaticAttributes['http.request.method'])), s.Contribution, if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0) > 0, ((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.request.method'), 0) - 1), 0)), 15) IN (0, 8))), (NOT has(e.FieldNames, 'http.request.method')) AND mapContains(e.StaticAttributes, 'http.request.method'))), 'gen_ai.provider.name', argMaxIf(if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'gen_ai.provider.name'), '', e.StaticAttributes['gen_ai.provider.name'])), s.Contribution, if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0) > 0, ((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.provider.name'), 0) - 1), 0)), 15) IN (0, 8))), (NOT has(e.FieldNames, 'gen_ai.provider.name')) AND mapContains(e.StaticAttributes, 'gen_ai.provider.name'))), 'gen_ai.request.model', argMaxIf(if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'gen_ai.request.model'), '', e.StaticAttributes['gen_ai.request.model'])), s.Contribution, if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0) > 0, ((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.request.model'), 0) - 1), 0)), 15) IN (0, 8))), (NOT has(e.FieldNames, 'gen_ai.request.model')) AND mapContains(e.StaticAttributes, 'gen_ai.request.model'))), 'gen_ai.operation.name', argMaxIf(if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'gen_ai.operation.name'), '', e.StaticAttributes['gen_ai.operation.name'])), s.Contribution, if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0) > 0, ((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.operation.name'), 0) - 1), 0)), 15) IN (0, 8))), (NOT has(e.FieldNames, 'gen_ai.operation.name')) AND mapContains(e.StaticAttributes, 'gen_ai.operation.name'))), 'gen_ai.tool.name', argMaxIf(if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'gen_ai.tool.name'), '', e.StaticAttributes['gen_ai.tool.name'])), s.Contribution, if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0) > 0, ((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'gen_ai.tool.name'), 0) - 1), 0)), 15) IN (0, 8))), (NOT has(e.FieldNames, 'gen_ai.tool.name')) AND mapContains(e.StaticAttributes, 'gen_ai.tool.name'))), 'http.status_code', argMaxIf(if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0) > 0, if(((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0) - 1), 0)), 15) IN (0, 8))), multiIf((e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int1', toString(s.Int1), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int2', toString(s.Int2), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int3', toString(s.Int3), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int4', toString(s.Int4), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int5', toString(s.Int5), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int6', toString(s.Int6), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int7', toString(s.Int7), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Int8', toString(s.Int8), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')), (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str1', s.Str1, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str2', s.Str2, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str3', s.Str3, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str4', s.Str4, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str5', s.Str5, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str6', s.Str6, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str7', s.Str7, (e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)]) = 'Str8', s.Str8, startsWith(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)], 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(e.FieldSlots[if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0)], 7))), 'true', 'false'), ''), ''), if(has(e.FieldNames, 'http.status_code'), '', e.StaticAttributes['http.status_code'])), s.Contribution, if(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0) > 0, ((if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0) > 0) AND (if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0) <= 8) AND (bitAnd(bitShiftRight(s.StatePack, 4 * greatest(toInt64(if(length(e.FieldNames) = length(e.FieldSlots), indexOf(e.FieldNames, 'http.status_code'), 0) - 1), 0)), 15) IN (0, 8))), (NOT has(e.FieldNames, 'http.status_code')) AND mapContains(e.StaticAttributes, 'http.status_code')))), 'Map(LowCardinality(String), String)') AS SpanAttributes,
            argMin(r.ResourceAttributes, s.Contribution) AS ResourceAttributes
        FROM {database}.observation_spans AS s
        INNER JOIN
        (
            SELECT
                EncodingId,
                SpanKind,
                SpanNameLiteral,
                SpanNameField,
                FieldNames,
                FieldSlots,
                StaticAttributes
            FROM {database}.observation_encodings
            FINAL
        ) AS e ON e.EncodingId = s.EncodingId
        INNER JOIN
        (
            SELECT
                ResourceId,
                ResourceAttributes
            FROM {database}.observation_resources
            FINAL
        ) AS r ON r.ResourceId = s.ResourceId
        WHERE (s.Contributions > 1) AND (s.Completion = 'complete')
        GROUP BY
            s.Timestamp,
            s.TraceId,
            s.SpanId
        HAVING uniqExact(s.Contribution) = any(s.Contributions)
    )
    ARRAY JOIN range(Copies) AS Copy
);

-- Log records from both sources, for the log refreshes.
CREATE VIEW IF NOT EXISTS {database}.log_counts_1m_source
SQL SECURITY INVOKER
AS SELECT
    Timestamp,
    TimestampTime,
    ServiceName,
    SeverityText,
    SeverityNumber,
    ScopeName,
    EventName
FROM
(
    SELECT
        Timestamp,
        TimestampTime,
        ServiceName,
        SeverityText,
        SeverityNumber,
        ScopeName,
        EventName
    FROM {database}.otel_logs
    UNION ALL
    SELECT
        s.Timestamp AS Timestamp,
        toDateTime(s.Timestamp) AS TimestampTime,
        s.ServiceName AS ServiceName,
        e.SeverityText AS SeverityText,
        e.SeverityNumber AS SeverityNumber,
        r.ScopeName AS ScopeName,
        e.EventName AS EventName
    FROM {database}.observation_events AS s
    INNER JOIN
    (
        SELECT
            EncodingId,
            EventName,
            SeverityText,
            SeverityNumber
        FROM {database}.observation_encodings
        FINAL
    ) AS e ON e.EncodingId = s.EncodingId
    INNER JOIN
    (
        SELECT
            ResourceId,
            ScopeName
        FROM {database}.observation_resources
        FINAL
    ) AS r ON r.ResourceId = s.ResourceId
);

-- Each gauge, sum and histogram series per hour, for the metric refresh.
CREATE VIEW IF NOT EXISTS {database}.metric_series_1h_source
SQL SECURITY INVOKER
AS SELECT
    Hour,
    MetricType,
    MetricName,
    ServiceName,
    SeriesId,
    ResourceSchemaUrl,
    ResourceAttributes,
    ScopeName,
    ScopeVersion,
    ScopeSchemaUrl,
    ScopeAttributes,
    Attributes,
    MetricUnit,
    FirstAggregationTemporality,
    AggregationTemporality,
    IsMonotonic,
    Samples,
    FirstTime,
    FirstValue,
    LastTime,
    LastValue,
    MinValue,
    MaxValue,
    SumValue,
    Increase,
    Resets,
    FirstExplicitBounds,
    ExplicitBounds,
    FirstCount,
    FirstSum,
    FirstBucketCounts,
    LastCount,
    LastSum,
    LastBucketCounts,
    CountIncrease,
    SumIncrease,
    BucketIncrease,
    ComputedAt
FROM
(
    SELECT
        toStartOfHour(s.TimeUnix) AS Hour,
        'gauge' AS MetricType,
        s.MetricName AS MetricName,
        s.ServiceName AS ServiceName,
        s.SeriesHash AS SeriesId,
        any(s.ResourceSchemaUrl) AS ResourceSchemaUrl,
        any(s.ResourceAttributes) AS ResourceAttributes,
        any(s.ScopeName) AS ScopeName,
        any(s.ScopeVersion) AS ScopeVersion,
        any(s.ScopeSchemaUrl) AS ScopeSchemaUrl,
        any(s.ScopeAttributes) AS ScopeAttributes,
        any(s.Attributes) AS Attributes,
        argMax(s.MetricUnit, s.TimeUnix) AS MetricUnit,
        (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Value, toInt32(0))))[1]).3 AS FirstAggregationTemporality,
        (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Value, toInt32(0))))[-1]).3 AS AggregationTemporality,
        false AS IsMonotonic,
        count() AS Samples,
        min(s.TimeUnix) AS FirstTime,
        argMin(s.Value, (s.TimeUnix, s.Value)) AS FirstValue,
        max(s.TimeUnix) AS LastTime,
        argMax(s.Value, (s.TimeUnix, s.Value)) AS LastValue,
        min(s.Value) AS MinValue,
        max(s.Value) AS MaxValue,
        sum(s.Value) AS SumValue,
        0. AS Increase,
        toUInt32(0) AS Resets,
        CAST([], 'Array(Float64)') AS FirstExplicitBounds,
        CAST([], 'Array(Float64)') AS ExplicitBounds,
        toUInt64(0) AS FirstCount,
        0. AS FirstSum,
        CAST([], 'Array(UInt64)') AS FirstBucketCounts,
        toUInt64(0) AS LastCount,
        0. AS LastSum,
        CAST([], 'Array(UInt64)') AS LastBucketCounts,
        0. AS CountIncrease,
        0. AS SumIncrease,
        CAST([], 'Array(Float64)') AS BucketIncrease,
        now64(3) AS ComputedAt
    FROM {database}.otel_metrics_gauge AS s
    WHERE 1
    GROUP BY
        Hour,
        MetricName,
        ServiceName,
        SeriesId
    UNION ALL
    SELECT
        toStartOfHour(s.TimeUnix) AS Hour,
        'sum' AS MetricType,
        s.MetricName AS MetricName,
        s.ServiceName AS ServiceName,
        s.SeriesHash AS SeriesId,
        any(s.ResourceSchemaUrl) AS ResourceSchemaUrl,
        any(s.ResourceAttributes) AS ResourceAttributes,
        any(s.ScopeName) AS ScopeName,
        any(s.ScopeVersion) AS ScopeVersion,
        any(s.ScopeSchemaUrl) AS ScopeSchemaUrl,
        any(s.ScopeAttributes) AS ScopeAttributes,
        any(s.Attributes) AS Attributes,
        argMax(s.MetricUnit, s.TimeUnix) AS MetricUnit,
        (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Value, s.AggregationTemporality)))[1]).3 AS FirstAggregationTemporality,
        (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Value, s.AggregationTemporality)))[-1]).3 AS AggregationTemporality,
        argMax(s.IsMonotonic, s.TimeUnix) AS IsMonotonic,
        count() AS Samples,
        min(s.TimeUnix) AS FirstTime,
        argMin(s.Value, (s.TimeUnix, s.Value)) AS FirstValue,
        max(s.TimeUnix) AS LastTime,
        argMax(s.Value, (s.TimeUnix, s.Value)) AS LastValue,
        min(s.Value) AS MinValue,
        max(s.Value) AS MaxValue,
        sum(s.Value) AS SumValue,
        if(((arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Value, s.AggregationTemporality)))[1]).3) = 1, (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Value, s.AggregationTemporality)))[1]).2, 0.) + arraySum(arrayMap((c, p) -> multiIf((c.3) = 1, c.2, (c.2) < (p.2), c.2, (c.2) - (p.2)), arrayPopFront(arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Value, s.AggregationTemporality)))), arrayPopBack(arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Value, s.AggregationTemporality)))))) AS Increase,
        toUInt32(arrayCount((c, p) -> (((c.3) != 1) AND ((c.2) < (p.2))), arrayPopFront(arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Value, s.AggregationTemporality)))), arrayPopBack(arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Value, s.AggregationTemporality)))))) AS Resets,
        CAST([], 'Array(Float64)') AS FirstExplicitBounds,
        CAST([], 'Array(Float64)') AS ExplicitBounds,
        toUInt64(0) AS FirstCount,
        0. AS FirstSum,
        CAST([], 'Array(UInt64)') AS FirstBucketCounts,
        toUInt64(0) AS LastCount,
        0. AS LastSum,
        CAST([], 'Array(UInt64)') AS LastBucketCounts,
        0. AS CountIncrease,
        0. AS SumIncrease,
        CAST([], 'Array(Float64)') AS BucketIncrease,
        now64(3) AS ComputedAt
    FROM {database}.otel_metrics_sum AS s
    WHERE 1
    GROUP BY
        Hour,
        MetricName,
        ServiceName,
        SeriesId
    UNION ALL
    SELECT
        toStartOfHour(s.TimeUnix) AS Hour,
        'histogram' AS MetricType,
        s.MetricName AS MetricName,
        s.ServiceName AS ServiceName,
        s.SeriesHash AS SeriesId,
        any(s.ResourceSchemaUrl) AS ResourceSchemaUrl,
        any(s.ResourceAttributes) AS ResourceAttributes,
        any(s.ScopeName) AS ScopeName,
        any(s.ScopeVersion) AS ScopeVersion,
        any(s.ScopeSchemaUrl) AS ScopeSchemaUrl,
        any(s.ScopeAttributes) AS ScopeAttributes,
        any(s.Attributes) AS Attributes,
        argMax(s.MetricUnit, s.TimeUnix) AS MetricUnit,
        (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[1]).6 AS FirstAggregationTemporality,
        (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[-1]).6 AS AggregationTemporality,
        false AS IsMonotonic,
        count() AS Samples,
        min(s.TimeUnix) AS FirstTime,
        0. AS FirstValue,
        max(s.TimeUnix) AS LastTime,
        0. AS LastValue,
        0. AS MinValue,
        0. AS MaxValue,
        0. AS SumValue,
        0. AS Increase,
        toUInt32(arrayCount((c, p) -> (((c.6) != 1) AND (((c.2) < (p.2)) OR ((c.5) != (p.5)) OR (length(c.4) != length(p.4)))), arrayPopFront(arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))), arrayPopBack(arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))))) AS Resets,
        (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[1]).5 AS FirstExplicitBounds,
        (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[-1]).5 AS ExplicitBounds,
        (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[1]).2 AS FirstCount,
        (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[1]).3 AS FirstSum,
        (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[1]).4 AS FirstBucketCounts,
        (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[-1]).2 AS LastCount,
        (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[-1]).3 AS LastSum,
        (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[-1]).4 AS LastBucketCounts,
        if(((arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[1]).6) = 1, toFloat64((arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[1]).2), 0.) + arraySum(arrayMap((c, p) -> if(((c.6) = 1) OR (((c.2) < (p.2)) OR ((c.5) != (p.5)) OR (length(c.4) != length(p.4))), toFloat64(c.2), toFloat64(c.2) - toFloat64(p.2)), arrayPopFront(arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))), arrayPopBack(arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))))) AS CountIncrease,
        if(((arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[1]).6) = 1, (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[1]).3, 0.) + arraySum(arrayMap((c, p) -> if(((c.6) = 1) OR (((c.2) < (p.2)) OR ((c.5) != (p.5)) OR (length(c.4) != length(p.4))), c.3, (c.3) - (p.3)), arrayPopFront(arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))), arrayPopBack(arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))))) AS SumIncrease,
        arrayReduce('sumForEach', arrayConcat([if(((arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[1]).6) = 1, arrayMap(x -> toFloat64(x), (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[1]).4), arrayMap(x -> 0., (arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))[1]).4))], arrayMap((c, p) -> if(((c.6) = 1) OR (((c.2) < (p.2)) OR ((c.5) != (p.5)) OR (length(c.4) != length(p.4))), arrayMap(x -> toFloat64(x), c.4), arrayMap((x, y) -> (toFloat64(x) - toFloat64(y)), c.4, p.4)), arrayPopFront(arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality)))), arrayPopBack(arraySort(p -> (p.1, p.2), groupArray((s.TimeUnix, s.Count, s.Sum, s.BucketCounts, s.ExplicitBounds, s.AggregationTemporality))))))) AS BucketIncrease,
        now64(3) AS ComputedAt
    FROM {database}.otel_metrics_histogram AS s
    WHERE 1
    GROUP BY
        Hour,
        MetricName,
        ServiceName,
        SeriesId
);

-- ============================================================================================
-- The refreshes
-- ============================================================================================
-- Each run recomputes from where the previous successful run stopped (or, after a restart,
-- from where its table's buckets end), so a missed run is caught up by the next.

-- Every minute: the last closed minutes of spans.
CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.span_metrics_1m_refresh
REFRESH EVERY 1 MINUTE OFFSET 30 SECOND APPEND TO {database}.span_metrics_1m_mv EMPTY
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
    WHERE ((t.Timestamp >= greatest(toStartOfMinute(now()) - toIntervalHour(718), least(toStartOfMinute(now()) - toIntervalMinute(3), ifNull(coalesce(toStartOfMinute((
        SELECT max(last_success_time)
        FROM system.view_refreshes
        WHERE (database = '{database}') AND (view = 'span_metrics_1m_refresh')
    )), (
        SELECT nullIf(max(Minute), toDateTime(0)) + toIntervalMinute(1)
        FROM {database}.span_metrics_1m_mv
    )) - toIntervalMinute(2), toStartOfMinute(now()) - toIntervalHour(3))))) AND (t.Timestamp < toStartOfMinute(now()))) AND ((t.Timestamp < (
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

-- Every hour: the last three hours of minutes, for spans that arrive late.
CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.span_metrics_1m_sweep
REFRESH EVERY 1 HOUR OFFSET 5 MINUTE APPEND TO {database}.span_metrics_1m_mv EMPTY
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
    WHERE ((t.Timestamp >= greatest(toStartOfMinute(now()) - toIntervalHour(718), least(toStartOfHour(now()) - toIntervalHour(3), ifNull(toStartOfHour(coalesce(toStartOfMinute((
        SELECT max(last_success_time)
        FROM system.view_refreshes
        WHERE (database = '{database}') AND (view = 'span_metrics_1m_sweep')
    )), (
        SELECT nullIf(max(Minute), toDateTime(0)) + toIntervalMinute(1)
        FROM {database}.span_metrics_1m_mv
    ))) - toIntervalHour(2), toStartOfHour(now()) - toIntervalHour(3))))) AND (t.Timestamp < toStartOfMinute(now()))) AND ((t.Timestamp < (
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

-- Every minute: the last closed minutes of log records.
CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.log_counts_1m_refresh
REFRESH EVERY 1 MINUTE OFFSET 30 SECOND APPEND TO {database}.log_counts_1m_mv EMPTY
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
    )) - toIntervalMinute(2), toStartOfMinute(now()) - toIntervalHour(3))))) AND (l.Timestamp < toStartOfMinute(now()))
)
GROUP BY
    Minute,
    ServiceName,
    SeverityText,
    SeverityNumber,
    ScopeName,
    EventName
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144, max_bytes_before_external_group_by = 268435456, select_sequential_consistency = 1;

-- Every hour: the last three hours of minutes, for records that arrive late.
CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.log_counts_1m_sweep
REFRESH EVERY 1 HOUR OFFSET 5 MINUTE APPEND TO {database}.log_counts_1m_mv EMPTY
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
    ))) - toIntervalHour(2), toStartOfHour(now()) - toIntervalHour(3))))) AND (l.Timestamp < toStartOfMinute(now()))
)
GROUP BY
    Minute,
    ServiceName,
    SeverityText,
    SeverityNumber,
    ScopeName,
    EventName
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144, max_bytes_before_external_group_by = 268435456, select_sequential_consistency = 1;

-- Every hour: the last closed hours of spans, from the minutes.
CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.span_metrics_1h_refresh
REFRESH EVERY 1 HOUR OFFSET 15 MINUTE APPEND TO {database}.span_metrics_1h_mv EMPTY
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
WHERE (m.Minute >= greatest(toStartOfHour(now()) - toIntervalHour(718), least(toStartOfHour(now()) - toIntervalHour(3), ifNull(coalesce(toStartOfHour((
    SELECT max(last_success_time)
    FROM system.view_refreshes
    WHERE (database = '{database}') AND (view = 'span_metrics_1h_refresh')
)), (
    SELECT nullIf(max(Hour), toDateTime(0)) + toIntervalHour(1)
    FROM {database}.span_metrics_1h_mv
)) - toIntervalHour(2), toStartOfHour(now()) - toIntervalHour(3))))) AND (m.Minute < (toStartOfHour(now()) + toIntervalSecond((
    SELECT throwIf(ifNull(toStartOfMinute((
            SELECT max(last_success_time)
            FROM system.view_refreshes
            WHERE (database = '{database}') AND (view = 'span_metrics_1m_refresh')
        )), toDateTime(0)) < toStartOfHour(now()), 'span_metrics_1m_refresh has not succeeded since this hour started; R3 waits for it')
))))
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
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144;

-- Every hour: the last closed hours of log records, from the minutes.
CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.log_counts_1h_refresh
REFRESH EVERY 1 HOUR OFFSET 15 MINUTE APPEND TO {database}.log_counts_1h_mv EMPTY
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
WHERE (m.Minute >= greatest(toStartOfHour(now()) - toIntervalHour(718), least(toStartOfHour(now()) - toIntervalHour(3), ifNull(coalesce(toStartOfHour((
    SELECT max(last_success_time)
    FROM system.view_refreshes
    WHERE (database = '{database}') AND (view = 'log_counts_1h_refresh')
)), (
    SELECT nullIf(max(Hour), toDateTime(0)) + toIntervalHour(1)
    FROM {database}.log_counts_1h_mv
)) - toIntervalHour(2), toStartOfHour(now()) - toIntervalHour(3))))) AND (m.Minute < (toStartOfHour(now()) + toIntervalSecond((
    SELECT throwIf(ifNull(toStartOfMinute((
            SELECT max(last_success_time)
            FROM system.view_refreshes
            WHERE (database = '{database}') AND (view = 'log_counts_1m_refresh')
        )), toDateTime(0)) < toStartOfHour(now()), 'log_counts_1m_refresh has not succeeded since this hour started; R3 waits for it')
))))
GROUP BY
    Hour,
    ServiceName,
    SeverityText,
    SeverityNumber,
    ScopeName,
    EventName
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144;

-- Every hour: the last closed hours of metric series.
CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.metric_series_1h_refresh
REFRESH EVERY 1 HOUR OFFSET 5 MINUTE APPEND TO {database}.metric_series_1h_mv EMPTY
AS SELECT
    Hour,
    MetricType,
    MetricName,
    ServiceName,
    SeriesId,
    ResourceSchemaUrl,
    ResourceAttributes,
    ScopeName,
    ScopeVersion,
    ScopeSchemaUrl,
    ScopeAttributes,
    Attributes,
    MetricUnit,
    FirstAggregationTemporality,
    AggregationTemporality,
    IsMonotonic,
    Samples,
    FirstTime,
    FirstValue,
    LastTime,
    LastValue,
    MinValue,
    MaxValue,
    SumValue,
    Increase,
    Resets,
    FirstExplicitBounds,
    ExplicitBounds,
    FirstCount,
    FirstSum,
    FirstBucketCounts,
    LastCount,
    LastSum,
    LastBucketCounts,
    CountIncrease,
    SumIncrease,
    BucketIncrease,
    ComputedAt
FROM {database}.metric_series_1h_source
WHERE (Hour >= greatest(toStartOfHour(now()) - toIntervalHour(718), least(toStartOfHour(now()) - toIntervalHour(3), ifNull(coalesce(toStartOfHour((
    SELECT max(last_success_time)
    FROM system.view_refreshes
    WHERE (database = '{database}') AND (view = 'metric_series_1h_refresh')
)), (
    SELECT nullIf(max(Hour), toDateTime(0)) + toIntervalHour(1)
    FROM {database}.metric_series_1h_mv
)) - toIntervalHour(2), toStartOfHour(now()) - toIntervalHour(3))))) AND (Hour < toStartOfHour(now()));

-- Every hour: dimensions over the cap in the last closed hour.
CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.rollup_overflow_refresh
REFRESH EVERY 1 HOUR OFFSET 10 MINUTE APPEND TO {database}.rollup_overflow_mv EMPTY
AS SELECT
    RollupFamily,
    Dimension,
    DistinctValues,
    DetectedAt
FROM
(
    SELECT
        r.1 AS RollupFamily,
        r.2 AS Dimension,
        r.3 AS DistinctValues,
        r.4 AS DetectedAt
    FROM
    (
        SELECT arrayJoin(arrayConcat((
                SELECT groupArray(tuple(RollupFamily, Dimension, DistinctValues, DetectedAt))
                FROM
                (
                    SELECT
                        'span_metrics' AS RollupFamily,
                        d.1 AS Dimension,
                        uniq(d.2) AS DistinctValues,
                        now() AS DetectedAt
                    FROM {database}.span_metrics_1m_mv AS m
                    ARRAY JOIN [('service.name', toString(m.ServiceName)), ('span.name', toString(m.SpanName)), ('http.route', toString(m.HttpRoute)), ('http.response.status_code', toString(m.HttpStatusCode)), ('http.request.method', toString(m.HttpMethod)), ('resource.deployment.environment', toString(m.DeploymentEnvironment)), ('gen_ai.provider.name', toString(m.GenAiProvider)), ('gen_ai.request.model', toString(m.GenAiModel)), ('gen_ai.operation.name', toString(m.GenAiOperation)), ('gen_ai.tool.name', toString(m.GenAiTool)), ('http.response.status_code', toString(m.HttpStatusCodeAny)), ('resource.deployment.environment', toString(m.DeploymentEnvironmentAny))] AS d
                    WHERE (m.Minute >= (toStartOfHour(now()) - toIntervalHour(1))) AND (m.Minute < toStartOfHour(now())) AND ((d.2) NOT IN ('__overflow__', '')) AND ((d.1) NOT IN (
                        SELECT Dimension
                        FROM {database}.rollup_overflow_mv
                        WHERE RollupFamily = 'span_metrics'
                    ))
                    GROUP BY Dimension
                    HAVING DistinctValues > 2000
                )
            ), (
                SELECT groupArray(tuple(RollupFamily, Dimension, DistinctValues, DetectedAt))
                FROM
                (
                    SELECT
                        'log_counts' AS RollupFamily,
                        d.1 AS Dimension,
                        uniq(d.2) AS DistinctValues,
                        now() AS DetectedAt
                    FROM {database}.log_counts_1m_mv AS m
                    ARRAY JOIN [('service.name', toString(m.ServiceName)), ('severity_text', toString(m.SeverityText)), ('scope.name', toString(m.ScopeName)), ('log.event_name', toString(m.EventName))] AS d
                    WHERE (m.Minute >= (toStartOfHour(now()) - toIntervalHour(1))) AND (m.Minute < toStartOfHour(now())) AND ((d.2) NOT IN ('__overflow__', '')) AND ((d.1) NOT IN (
                        SELECT Dimension
                        FROM {database}.rollup_overflow_mv
                        WHERE RollupFamily = 'log_counts'
                    ))
                    GROUP BY Dimension
                    HAVING DistinctValues > 2000
                )
            ))) AS r
    )
)
SETTINGS max_threads = 4, min_insert_block_size_bytes = 67108864, min_insert_block_size_rows = 262144;

-- ============================================================================================
-- What queries read
-- ============================================================================================
-- Queries read these views, never the tables.

-- Spans, with DurationMs.
CREATE VIEW IF NOT EXISTS {database}.traces
AS SELECT
    Timestamp,
    TraceId,
    SpanId,
    ParentSpanId,
    TraceState,
    SpanName,
    SpanKind,
    ServiceName,
    ResourceAttributes,
    ScopeName,
    ScopeVersion,
    SpanAttributes,
    Duration,
    Duration / 1000000 AS DurationMs,
    StatusCode,
    StatusMessage,
    Events.Timestamp,
    Events.Name,
    Events.Attributes,
    Links.TraceId,
    Links.SpanId,
    Links.TraceState,
    Links.Attributes,
    CaptureCompletion
FROM {database}.otel_traces;

-- Log records.
CREATE VIEW IF NOT EXISTS {database}.logs
AS SELECT
    Timestamp,
    TimestampTime,
    TraceId,
    SpanId,
    TraceFlags,
    SeverityText,
    SeverityNumber,
    ServiceName,
    Body,
    ResourceSchemaUrl,
    ResourceAttributes,
    ScopeSchemaUrl,
    ScopeName,
    ScopeVersion,
    ScopeAttributes,
    LogAttributes,
    IngestedAt,
    EventName,
    CaptureEventId
FROM {database}.otel_logs;

-- Gauge points.
CREATE VIEW IF NOT EXISTS {database}.metrics_gauge
AS SELECT
    ResourceAttributes,
    ResourceSchemaUrl,
    ScopeName,
    ScopeVersion,
    ScopeAttributes,
    ScopeDroppedAttrCount,
    ScopeSchemaUrl,
    ServiceName,
    MetricName,
    MetricDescription,
    MetricUnit,
    Attributes,
    StartTimeUnix,
    TimeUnix,
    Value,
    Flags,
    Exemplars.FilteredAttributes,
    Exemplars.TimeUnix,
    Exemplars.Value,
    Exemplars.SpanId,
    Exemplars.TraceId,
    SeriesHash
FROM {database}.otel_metrics_gauge;

-- Sum points.
CREATE VIEW IF NOT EXISTS {database}.metrics_sum
AS SELECT
    ResourceAttributes,
    ResourceSchemaUrl,
    ScopeName,
    ScopeVersion,
    ScopeAttributes,
    ScopeDroppedAttrCount,
    ScopeSchemaUrl,
    ServiceName,
    MetricName,
    MetricDescription,
    MetricUnit,
    Attributes,
    StartTimeUnix,
    TimeUnix,
    Value,
    Flags,
    Exemplars.FilteredAttributes,
    Exemplars.TimeUnix,
    Exemplars.Value,
    Exemplars.SpanId,
    Exemplars.TraceId,
    AggregationTemporality,
    IsMonotonic,
    SeriesHash
FROM {database}.otel_metrics_sum;

-- Histogram points.
CREATE VIEW IF NOT EXISTS {database}.metrics_histogram
AS SELECT
    ResourceAttributes,
    ResourceSchemaUrl,
    ScopeName,
    ScopeVersion,
    ScopeAttributes,
    ScopeDroppedAttrCount,
    ScopeSchemaUrl,
    ServiceName,
    MetricName,
    MetricDescription,
    MetricUnit,
    Attributes,
    StartTimeUnix,
    TimeUnix,
    Count,
    Sum,
    BucketCounts,
    ExplicitBounds,
    Exemplars.FilteredAttributes,
    Exemplars.TimeUnix,
    Exemplars.Value,
    Exemplars.SpanId,
    Exemplars.TraceId,
    Flags,
    Min,
    Max,
    AggregationTemporality,
    SeriesHash
FROM {database}.otel_metrics_histogram;

-- Exponential histogram points.
CREATE VIEW IF NOT EXISTS {database}.metrics_exponential_histogram
AS SELECT
    ResourceAttributes,
    ResourceSchemaUrl,
    ScopeName,
    ScopeVersion,
    ScopeAttributes,
    ScopeDroppedAttrCount,
    ScopeSchemaUrl,
    ServiceName,
    MetricName,
    MetricDescription,
    MetricUnit,
    Attributes,
    StartTimeUnix,
    TimeUnix,
    Count,
    Sum,
    Scale,
    ZeroCount,
    PositiveOffset,
    PositiveBucketCounts,
    NegativeOffset,
    NegativeBucketCounts,
    Exemplars.FilteredAttributes,
    Exemplars.TimeUnix,
    Exemplars.Value,
    Exemplars.SpanId,
    Exemplars.TraceId,
    Flags,
    Min,
    Max,
    AggregationTemporality,
    SeriesHash
FROM {database}.otel_metrics_exponential_histogram;

-- Summary points.
CREATE VIEW IF NOT EXISTS {database}.metrics_summary
AS SELECT
    ResourceAttributes,
    ResourceSchemaUrl,
    ScopeName,
    ScopeVersion,
    ScopeAttributes,
    ScopeDroppedAttrCount,
    ScopeSchemaUrl,
    ServiceName,
    MetricName,
    MetricDescription,
    MetricUnit,
    Attributes,
    StartTimeUnix,
    TimeUnix,
    Count,
    Sum,
    ValueAtQuantiles.Quantile,
    ValueAtQuantiles.Value,
    Flags
FROM {database}.otel_metrics_summary;

-- Observation events.
CREATE VIEW IF NOT EXISTS {database}.obs_events
AS SELECT
    *,
    '' AS Body
FROM {database}.observation_events;

-- Observation span contributions, with DurationMs and CaptureCompletion.
CREATE VIEW IF NOT EXISTS {database}.obs_spans
AS SELECT
    *,
    Duration / 1000000 AS DurationMs,
    if(Completion = 'complete', 'complete', 'incomplete') AS CaptureCompletion
FROM {database}.observation_spans;

-- The encoding catalog.
CREATE VIEW IF NOT EXISTS {database}.obs_encodings
AS SELECT *
FROM {database}.observation_encodings;

-- The binding catalog.
CREATE VIEW IF NOT EXISTS {database}.obs_bindings
AS SELECT *
FROM {database}.observation_bindings;

-- The resource catalog.
CREATE VIEW IF NOT EXISTS {database}.obs_resources
AS SELECT *
FROM {database}.observation_resources;

-- Span rollup per minute.
CREATE VIEW IF NOT EXISTS {database}.span_metrics_1m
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
    Calls,
    Errors,
    DurationSumNs,
    DurationMinNs,
    DurationMaxNs,
    DurationLeCounts
FROM {database}.span_metrics_1m_mv
FINAL;

-- Span rollup per hour.
CREATE VIEW IF NOT EXISTS {database}.span_metrics_1h
AS SELECT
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
    DeploymentEnvironmentAny,
    Calls,
    Errors,
    DurationSumNs,
    DurationMinNs,
    DurationMaxNs,
    DurationLeCounts
FROM {database}.span_metrics_1h_mv
FINAL;

-- Log rollup per minute.
CREATE VIEW IF NOT EXISTS {database}.log_counts_1m
AS SELECT
    Minute,
    ServiceName,
    SeverityText,
    SeverityNumber,
    ScopeName,
    EventName,
    Logs
FROM {database}.log_counts_1m_mv
FINAL;

-- Log rollup per hour.
CREATE VIEW IF NOT EXISTS {database}.log_counts_1h
AS SELECT
    Hour,
    ServiceName,
    SeverityText,
    SeverityNumber,
    ScopeName,
    EventName,
    Logs
FROM {database}.log_counts_1h_mv
FINAL;

-- Metric series rollup per hour.
CREATE VIEW IF NOT EXISTS {database}.metric_series_1h
AS SELECT
    Hour,
    MetricType,
    MetricName,
    ServiceName,
    SeriesId,
    ResourceSchemaUrl,
    ResourceAttributes,
    ScopeName,
    ScopeVersion,
    ScopeSchemaUrl,
    ScopeAttributes,
    Attributes,
    MetricUnit,
    FirstAggregationTemporality,
    AggregationTemporality,
    IsMonotonic,
    Samples,
    FirstTime,
    FirstValue,
    LastTime,
    LastValue,
    MinValue,
    MaxValue,
    SumValue,
    Increase,
    Resets,
    FirstExplicitBounds,
    ExplicitBounds,
    FirstCount,
    FirstSum,
    FirstBucketCounts,
    LastCount,
    LastSum,
    LastBucketCounts,
    CountIncrease,
    SumIncrease,
    BucketIncrease
FROM {database}.metric_series_1h_mv
FINAL;

-- One row per capped dimension.
CREATE VIEW IF NOT EXISTS {database}.rollup_overflow
AS SELECT
    RollupFamily,
    Dimension,
    max(DistinctValues) AS DistinctValues,
    min(DetectedAt) AS DetectedAt
FROM {database}.rollup_overflow_mv
GROUP BY
    RollupFamily,
    Dimension;

-- Each refresh's state; covered_until is the start of the minute or hour in
-- which it last succeeded: every bucket before it has been computed.
CREATE VIEW IF NOT EXISTS {database}.rollup_refreshes
AS SELECT
    view,
    status,
    last_success_time,
    last_refresh_time,
    next_refresh_time,
    exception,
    retry,
    read_rows,
    written_rows,
    multiIf(endsWith(view, '_1m_refresh'), toStartOfMinute(last_success_time), endsWith(view, '_1h_refresh'), toStartOfHour(last_success_time), NULL) AS covered_until
FROM system.view_refreshes
WHERE database = '{database}';

-- Whether otel_logs.IngestedAt may be read as an arrival cursor: once
-- every stored part holds the column.
CREATE VIEW IF NOT EXISTS {database}.logs_ingested_at_status
AS SELECT
    toUInt8((parts_visible > 0) AND (parts_without_column = 0)) AS ready,
    parts_without_column,
    parts_visible
FROM
(
    SELECT
        countIf(name NOT IN (
            SELECT name
            FROM system.parts_columns
            WHERE (database = '{database}') AND (`table` = 'otel_logs') AND active AND (column = 'IngestedAt')
        )) AS parts_without_column,
        count() AS parts_visible
    FROM system.parts
    WHERE (database = '{database}') AND (`table` = 'otel_logs') AND active
);
