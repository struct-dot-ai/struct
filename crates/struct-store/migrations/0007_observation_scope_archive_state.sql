ALTER TABLE observation_scopes
    ADD COLUMN archived_at timestamptz,
    ADD COLUMN archive_version bigint NOT NULL DEFAULT 0;
