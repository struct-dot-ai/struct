-- Keep exact position lookups selective when recovery needs an old or absent seed.
ALTER TABLE {database}.observation_events
    ADD INDEX IF NOT EXISTS idx_batch_seed BatchSeed TYPE bloom_filter(0.001) GRANULARITY 1;

-- Index already retained parts in the background. New parts have the index immediately.
ALTER TABLE {database}.observation_events
    MATERIALIZE INDEX IF EXISTS idx_batch_seed SETTINGS mutations_sync = 0;
