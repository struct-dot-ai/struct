-- Fields after an encoding's eighth: their values in typed tail arrays, one element per tail field
-- of the type in field order, and each one's state in TailStates (the codes StatePack holds for
-- the first eight). The first eight fields keep their slots and StatePack. A row written before
-- reads empty arrays: its encoding has at most eight fields, so it has no tail.
ALTER TABLE {database}.observation_events
    ADD COLUMN IF NOT EXISTS `TailStates` Array(UInt8) CODEC(ZSTD(1)) AFTER `Str8`,
    ADD COLUMN IF NOT EXISTS `TailInts` Array(Int64) CODEC(ZSTD(1)) AFTER `TailStates`,
    ADD COLUMN IF NOT EXISTS `TailFloats` Array(Float64) CODEC(ZSTD(1)) AFTER `TailInts`,
    ADD COLUMN IF NOT EXISTS `TailBools` Array(Bool) CODEC(ZSTD(1)) AFTER `TailFloats`,
    ADD COLUMN IF NOT EXISTS `TailStrs` Array(String) CODEC(ZSTD(1)) AFTER `TailBools`;

ALTER TABLE {database}.observation_spans
    ADD COLUMN IF NOT EXISTS `TailStates` Array(UInt8) CODEC(ZSTD(1)) AFTER `Str8`,
    ADD COLUMN IF NOT EXISTS `TailInts` Array(Int64) CODEC(ZSTD(1)) AFTER `TailStates`,
    ADD COLUMN IF NOT EXISTS `TailFloats` Array(Float64) CODEC(ZSTD(1)) AFTER `TailInts`,
    ADD COLUMN IF NOT EXISTS `TailBools` Array(Bool) CODEC(ZSTD(1)) AFTER `TailFloats`,
    ADD COLUMN IF NOT EXISTS `TailStrs` Array(String) CODEC(ZSTD(1)) AFTER `TailBools`;

-- The readers' views name the new columns.
CREATE OR REPLACE VIEW {database}.obs_events
AS SELECT
    *,
    '' AS Body
FROM {database}.observation_events;

CREATE OR REPLACE VIEW {database}.obs_spans
AS SELECT
    *,
    Duration / 1000000 AS DurationMs,
    if(Completion = 'complete', 'complete', 'incomplete') AS CaptureCompletion
FROM {database}.observation_spans;

-- The span rollups' source reads a span name or attribute held in a tail field too. Each
-- contribution's fields are read once, in `observed`: the position of the span name's field and
-- of each dimension's (0 for none), the text of its slot as the query route writes it, whether its
-- state makes it usable, and from these each dimension's value and whether the contribution sets
-- it. A span of one contribution reads them as they are; a span of several takes the last
-- contribution that sets each one.
CREATE OR REPLACE VIEW {database}.span_metrics_1m_source
SQL SECURITY INVOKER
AS WITH observed AS
(
    SELECT
        s.Timestamp AS Timestamp,
        s.ServiceName AS ServiceName,
        s.TraceId AS TraceId,
        s.SpanId AS SpanId,
        s.Contribution AS Contribution,
        s.Contributions AS Contributions,
        s.StatusCode AS StatusCode,
        s.Duration AS Duration,
        s.Completion AS Completion,
        e.SpanKind AS SpanKind,
        e.SpanNameLiteral AS SpanNameLiteral,
        r.ResourceAttributes AS ResourceAttributes,
        ['http.route', 'http.response.status_code', 'http.request.method', 'gen_ai.provider.name', 'gen_ai.request.model', 'gen_ai.operation.name', 'gen_ai.tool.name', 'http.status_code'] AS DimensionNames,
        length(e.FieldNames) = length(e.FieldSlots) AS Aligned,
        if(Aligned, toInt64(e.SpanNameField), -1) AS NameField,
        arrayConcat([NameField + 1], arrayMap(n -> toInt64(if(Aligned, indexOf(e.FieldNames, n), 0)), DimensionNames)) AS Positions,
        arrayMap(i -> e.FieldSlots[i], Positions) AS Slots,
        arrayMap(
            slot -> multiIf(
                    slot = 'Int1', toString(s.Int1),
                    slot = 'Int2', toString(s.Int2),
                    slot = 'Int3', toString(s.Int3),
                    slot = 'Int4', toString(s.Int4),
                    slot = 'Int5', toString(s.Int5),
                    slot = 'Int6', toString(s.Int6),
                    slot = 'Int7', toString(s.Int7),
                    slot = 'Int8', toString(s.Int8),
                    slot = 'Float1', multiIf(isNaN(s.Float1), 'NaN', isInfinite(s.Float1), if(s.Float1 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float1), 'e([0-9])', 'e+\\1')),
                    slot = 'Float2', multiIf(isNaN(s.Float2), 'NaN', isInfinite(s.Float2), if(s.Float2 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float2), 'e([0-9])', 'e+\\1')),
                    slot = 'Float3', multiIf(isNaN(s.Float3), 'NaN', isInfinite(s.Float3), if(s.Float3 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float3), 'e([0-9])', 'e+\\1')),
                    slot = 'Float4', multiIf(isNaN(s.Float4), 'NaN', isInfinite(s.Float4), if(s.Float4 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float4), 'e([0-9])', 'e+\\1')),
                    slot = 'Float5', multiIf(isNaN(s.Float5), 'NaN', isInfinite(s.Float5), if(s.Float5 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float5), 'e([0-9])', 'e+\\1')),
                    slot = 'Float6', multiIf(isNaN(s.Float6), 'NaN', isInfinite(s.Float6), if(s.Float6 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float6), 'e([0-9])', 'e+\\1')),
                    slot = 'Float7', multiIf(isNaN(s.Float7), 'NaN', isInfinite(s.Float7), if(s.Float7 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float7), 'e([0-9])', 'e+\\1')),
                    slot = 'Float8', multiIf(isNaN(s.Float8), 'NaN', isInfinite(s.Float8), if(s.Float8 > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.Float8), 'e([0-9])', 'e+\\1')),
                    slot = 'Str1', s.Str1,
                    slot = 'Str2', s.Str2,
                    slot = 'Str3', s.Str3,
                    slot = 'Str4', s.Str4,
                    slot = 'Str5', s.Str5,
                    slot = 'Str6', s.Str6,
                    slot = 'Str7', s.Str7,
                    slot = 'Str8', s.Str8,
                    startsWith(slot, 'Bools.'), if(bitTest(s.Bools, toUInt8OrZero(substring(slot, 7))), 'true', 'false'),
                    startsWith(slot, 'TailInts.'), toString(s.TailInts[toUInt64OrZero(substring(slot, 10))]),
                    startsWith(slot, 'TailFloats.'), multiIf(isNaN(s.TailFloats[toUInt64OrZero(substring(slot, 12))]), 'NaN', isInfinite(s.TailFloats[toUInt64OrZero(substring(slot, 12))]), if(s.TailFloats[toUInt64OrZero(substring(slot, 12))] > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString(s.TailFloats[toUInt64OrZero(substring(slot, 12))]), 'e([0-9])', 'e+\\1')),
                    startsWith(slot, 'TailBools.'), if(s.TailBools[toUInt64OrZero(substring(slot, 11))], 'true', 'false'),
                    startsWith(slot, 'TailStrs.'), s.TailStrs[toUInt64OrZero(substring(slot, 10))],
                    ''),
            Slots) AS Texts,
        arrayMap(i -> (i > 0) AND (i <= 121) AND (if(i - 1 < 8, bitAnd(bitShiftRight(s.StatePack, 4 * greatest(i - 1, 0)), 15), toUInt32(s.TailStates[greatest(i - 8, 1)])) IN (0, 8)), Positions) AS Usable,
        if(NameField >= 0, Usable[1] AND (startsWith(Slots[1], 'Str') OR startsWith(Slots[1], 'TailStrs.')) AND (Texts[1] != ''), SpanNameLiteral != '') AS NameSet,
        if(NameField >= 0, Texts[1], SpanNameLiteral) AS NameText,
        arrayMap((n, i, ok, text) -> if(i > 0, if(ok, text, ''), if(has(e.FieldNames, n), '', e.StaticAttributes[n])), DimensionNames, arrayPopFront(Positions), arrayPopFront(Usable), arrayPopFront(Texts)) AS DimensionValues,
        arrayMap((n, i, ok) -> if(i > 0, ok, (NOT has(e.FieldNames, n)) AND mapContains(e.StaticAttributes, n)), DimensionNames, arrayPopFront(Positions), arrayPopFront(Usable)) AS DimensionSets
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
    WHERE s.Completion = 'complete'
)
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
        Timestamp,
        ServiceName,
        if(NameSet, NameText, SpanNameLiteral) AS SpanName,
        SpanKind,
        toString(StatusCode) AS StatusCode,
        Duration,
        if(Completion = 'complete', 'complete', 'incomplete') AS CaptureCompletion,
        CAST(map('http.route', DimensionValues[1], 'http.response.status_code', DimensionValues[2], 'http.request.method', DimensionValues[3], 'gen_ai.provider.name', DimensionValues[4], 'gen_ai.request.model', DimensionValues[5], 'gen_ai.operation.name', DimensionValues[6], 'gen_ai.tool.name', DimensionValues[7], 'http.status_code', DimensionValues[8]), 'Map(LowCardinality(String), String)') AS SpanAttributes,
        ResourceAttributes
    FROM observed
    WHERE Contributions = 1
    UNION ALL
    SELECT * EXCEPT Copies
    FROM
    (
        SELECT
            Timestamp,
            countIf(Contribution = 0) AS Copies,
            any(ServiceName) AS ServiceName,
            ifNull(nullIf(argMaxIf(NameText, Contribution, NameSet), ''), argMin(SpanNameLiteral, Contribution)) AS SpanName,
            argMin(SpanKind, Contribution) AS SpanKind,
            any(toString(StatusCode)) AS StatusCode,
            any(Duration) AS Duration,
            any(if(Completion = 'complete', 'complete', 'incomplete')) AS CaptureCompletion,
            CAST(map(
                'http.route', argMaxIf(DimensionValues[1], Contribution, DimensionSets[1]),
                'http.response.status_code', argMaxIf(DimensionValues[2], Contribution, DimensionSets[2]),
                'http.request.method', argMaxIf(DimensionValues[3], Contribution, DimensionSets[3]),
                'gen_ai.provider.name', argMaxIf(DimensionValues[4], Contribution, DimensionSets[4]),
                'gen_ai.request.model', argMaxIf(DimensionValues[5], Contribution, DimensionSets[5]),
                'gen_ai.operation.name', argMaxIf(DimensionValues[6], Contribution, DimensionSets[6]),
                'gen_ai.tool.name', argMaxIf(DimensionValues[7], Contribution, DimensionSets[7]),
                'http.status_code', argMaxIf(DimensionValues[8], Contribution, DimensionSets[8])
            ), 'Map(LowCardinality(String), String)') AS SpanAttributes,
            argMin(ResourceAttributes, Contribution) AS ResourceAttributes
        FROM observed
        WHERE Contributions > 1
        GROUP BY
            Timestamp,
            TraceId,
            SpanId
        HAVING uniqExact(Contribution) = any(Contributions)
    )
    ARRAY JOIN range(Copies) AS Copy
);
