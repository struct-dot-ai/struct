-- Signed API keys reuse the ingest signing secrets and the existing per-key signing id.
-- Old API keys remain unsigned and grant-only; old ingest keys retain their own restriction flag.
ALTER TABLE keys
    ADD COLUMN observation_reads_all boolean NOT NULL DEFAULT false,
    ADD COLUMN issued_as_ingest boolean NOT NULL DEFAULT false,
    DROP CONSTRAINT ck_keys_signing_key_id,
    ADD CONSTRAINT ck_keys_signed_kind CHECK (kind IN ('api', 'ingest') OR signing_key_id IS NULL),
    ADD CONSTRAINT ck_keys_observation_reads_all CHECK (
        NOT observation_reads_all OR
        (kind = 'api' AND signing_key_id IS NOT NULL AND scopes @> ARRAY['observations:read']::varchar[])
    ),
    ADD CONSTRAINT ck_keys_ingest_issuance CHECK (
        NOT issued_as_ingest OR (kind = 'api' AND signing_key_id IS NOT NULL)
    );
