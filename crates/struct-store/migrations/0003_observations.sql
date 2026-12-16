-- Observations: what each service and environment captures, its drafts, publications and
-- history, the compiled definitions and encodings, and the artifacts SDKs download.

-- One service and environment pair, and its revision pointers.
CREATE TABLE observation_scopes (
    id varchar(36) NOT NULL,
    service varchar(255) NOT NULL,
    environment varchar(255) NOT NULL,
    incarnation varchar(64) NOT NULL,
    head_revision bigint DEFAULT '0' NOT NULL,
    baseline_revision bigint DEFAULT '0' NOT NULL,
    ready_revision bigint,
    ready_artifact_id varchar(64),
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT observation_scopes_pkey PRIMARY KEY (id),
    CONSTRAINT uq_observation_scopes_service_environment UNIQUE (service, environment),
    CONSTRAINT ck_observation_scopes_ready_pointer CHECK ((ready_revision IS NULL) = (ready_artifact_id IS NULL)),
    CONSTRAINT ck_observation_scopes_revisions CHECK (head_revision >= 0 AND baseline_revision >= 0)
);

-- Which SDK runtimes report from each service and environment.
CREATE TABLE observation_client_runtimes (
    service varchar(255) NOT NULL,
    environment varchar(255) NOT NULL,
    runtime varchar(16) NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT observation_client_runtimes_pkey PRIMARY KEY (service, environment, runtime)
);

-- Each change of the Observations switch. The switch's current state is in settings.
CREATE TABLE observation_switch_changes (
    id varchar(36) NOT NULL,
    enabled boolean NOT NULL,
    reason text,
    actor jsonb NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT observation_switch_changes_pkey PRIMARY KEY (id)
);

CREATE INDEX ix_observation_switch_changes_created_at ON observation_switch_changes (created_at);

-- Compiled definitions, immutable and shared across scopes.
CREATE TABLE observation_definitions (
    id varchar(64) NOT NULL,
    content_digest varchar(128) NOT NULL,
    artifact_format varchar(64) NOT NULL,
    language_version varchar(32) NOT NULL,
    normalization_version varchar(64) NOT NULL,
    artifact_json text NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT observation_definitions_pkey PRIMARY KEY (id),
    CONSTRAINT uq_observation_definitions_content UNIQUE (normalization_version, content_digest)
);

-- How an Observation's values are encoded in a batch. The id is the SHA-256 of the
-- definition's text, which the database checks; encoding_key is the id's 64-bit key in
-- ClickHouse, so no two encodings may share one.
CREATE TABLE observation_encodings (
    encoding_id varchar(64) NOT NULL,
    definition_json text NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    encoding_key bigint GENERATED ALWAYS AS (
        ('x' || substr(encoding_id, 15, 2) || substr(encoding_id, 13, 2) || substr(encoding_id, 11, 2)
            || substr(encoding_id, 9, 2) || substr(encoding_id, 7, 2) || substr(encoding_id, 5, 2)
            || substr(encoding_id, 3, 2) || substr(encoding_id, 1, 2))::bit(64)::bigint
    ) STORED NOT NULL,
    CONSTRAINT observation_encodings_pkey PRIMARY KEY (encoding_id),
    CONSTRAINT ck_observation_encodings_content_id
        CHECK (encoding_id = encode(sha256(convert_to(definition_json, 'UTF8')), 'hex'))
);

CREATE UNIQUE INDEX uq_observation_encodings_encoding_key ON observation_encodings (encoding_key);

-- The encoding version: one row, counted up by every publication's build, so a reader that
-- sees it unchanged knows no encoding was stored in between. No row means version 0.
CREATE TABLE observation_encoding_versions (
    version bigint NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT ck_observation_encoding_versions_positive CHECK (version > 0)
);

CREATE UNIQUE INDEX uq_observation_encoding_versions_one_row ON observation_encoding_versions ((true));

-- An Observation's current state. Removing one deletes the row; its history keeps it.
CREATE TABLE observations (
    scope_id varchar(36) NOT NULL,
    logical_id varchar(255) NOT NULL,
    incarnation varchar(64) NOT NULL,
    baseline_revision bigint NOT NULL,
    enabled boolean DEFAULT true NOT NULL,
    stop_serial bigint DEFAULT '0' NOT NULL,
    description text NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT observations_pkey PRIMARY KEY (scope_id, logical_id),
    CONSTRAINT ck_observations_stop_serial CHECK (stop_serial >= 0)
);

CREATE TABLE observation_overlays (
    scope_id varchar(36) NOT NULL,
    overlay_id varchar(255) NOT NULL,
    revision bigint DEFAULT '1' NOT NULL,
    expires_at timestamptz NOT NULL,
    expiry_generation bigint DEFAULT '1' NOT NULL,
    ended_at timestamptz,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    preview_id varchar(255),
    CONSTRAINT observation_overlays_pkey PRIMARY KEY (scope_id, overlay_id),
    CONSTRAINT ck_observation_overlays_generations CHECK (revision >= 1 AND expiry_generation >= 1)
);

CREATE TABLE observation_overlay_reservations (
    scope_id varchar(36) NOT NULL,
    logical_id varchar(255) NOT NULL,
    overlay_id varchar(255) NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT observation_overlay_reservations_pkey PRIMARY KEY (scope_id, logical_id)
);

CREATE INDEX ix_observation_overlay_reservations_overlay ON observation_overlay_reservations (scope_id, overlay_id);

CREATE TABLE observation_memberships (
    token varchar(64) NOT NULL,
    scope_id varchar(36) NOT NULL,
    logical_id varchar(255) NOT NULL,
    definition_id varchar(64) NOT NULL,
    owner_kind varchar(16) NOT NULL,
    overlay_id varchar(255),
    "position" integer NOT NULL,
    retirement_generation bigint DEFAULT '0' NOT NULL,
    description text,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT observation_memberships_pkey PRIMARY KEY (token),
    CONSTRAINT ck_observation_memberships_owner CHECK (
        (owner_kind = 'baseline' AND overlay_id IS NULL) OR (owner_kind = 'overlay' AND overlay_id IS NOT NULL)
    ),
    CONSTRAINT ck_observation_memberships_position CHECK ("position" >= 0)
);

CREATE INDEX ix_observation_memberships_definition ON observation_memberships (definition_id);
CREATE INDEX ix_observation_memberships_observation ON observation_memberships (scope_id, logical_id);
CREATE INDEX ix_observation_memberships_overlay ON observation_memberships (scope_id, overlay_id)
    WHERE overlay_id IS NOT NULL;
CREATE UNIQUE INDEX uq_observation_memberships_baseline_position
    ON observation_memberships (scope_id, logical_id, "position") WHERE overlay_id IS NULL;
CREATE UNIQUE INDEX uq_observation_memberships_overlay_position
    ON observation_memberships (scope_id, logical_id, overlay_id, "position") WHERE overlay_id IS NOT NULL;

CREATE TABLE observation_drafts (
    id varchar(36) NOT NULL,
    scope_id varchar(36) NOT NULL,
    target_kind varchar(16) NOT NULL,
    target_overlay_id varchar(255),
    expected_target_revision bigint NOT NULL,
    dependencies jsonb DEFAULT '[]' NOT NULL,
    completion jsonb,
    operations jsonb NOT NULL,
    validation jsonb NOT NULL,
    created_by varchar(255),
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    creator jsonb,
    CONSTRAINT observation_drafts_pkey PRIMARY KEY (id),
    CONSTRAINT ck_observation_drafts_expected_revision CHECK (expected_target_revision >= 0),
    CONSTRAINT ck_observation_drafts_target CHECK (
        (target_kind = 'baseline' AND target_overlay_id IS NULL)
        OR (target_kind = 'overlay' AND target_overlay_id IS NOT NULL)
    )
);

CREATE INDEX ix_observation_drafts_scope_created ON observation_drafts (scope_id, created_at);

CREATE TABLE observation_publications (
    id varchar(36) NOT NULL,
    scope_id varchar(36) NOT NULL,
    draft_id varchar(36) NOT NULL,
    revision bigint NOT NULL,
    target_revision bigint NOT NULL,
    expires_at timestamptz,
    published_by varchar(255),
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    publisher jsonb,
    CONSTRAINT observation_publications_pkey PRIMARY KEY (id),
    CONSTRAINT uq_observation_publications_draft UNIQUE (draft_id),
    CONSTRAINT uq_observation_publications_scope_revision UNIQUE (scope_id, revision)
);

CREATE TABLE observation_history_records (
    scope_id varchar(36) NOT NULL,
    entry_kind varchar(16) NOT NULL,
    revision bigint NOT NULL,
    sequence integer NOT NULL,
    record jsonb NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT observation_history_records_pkey PRIMARY KEY (scope_id, entry_kind, revision, sequence),
    CONSTRAINT ck_observation_history_entry_kind CHECK (entry_kind IN ('checkpoint', 'change'))
);

-- Publications whose artifacts are still to be built.
CREATE TABLE observation_outbox (
    id varchar(36) NOT NULL,
    scope_id varchar(36) NOT NULL,
    publication_id varchar(36) NOT NULL,
    revision bigint NOT NULL,
    attempts integer DEFAULT 0 NOT NULL,
    lease_expires_at timestamptz,
    completed_at timestamptz,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT observation_outbox_pkey PRIMARY KEY (id),
    CONSTRAINT uq_observation_outbox_publication UNIQUE (publication_id)
);

CREATE INDEX ix_observation_outbox_unfinished ON observation_outbox (created_at) WHERE completed_at IS NULL;

-- What SDKs download: a scope's full configuration at a revision, or the changes from a base.
-- The payload is stored here, or at blob_key in object storage.
CREATE TABLE observation_artifacts (
    id varchar(64) NOT NULL,
    scope_id varchar(36) NOT NULL,
    scope_incarnation varchar(64) NOT NULL,
    format varchar(32) NOT NULL,
    kind varchar(16) NOT NULL,
    revision bigint NOT NULL,
    base_artifact_id varchar(64),
    compressed_bytes bigint NOT NULL,
    decoded_bytes bigint NOT NULL,
    payload_sha256 varchar(64) NOT NULL,
    payload bytea,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    blob_key varchar(256),
    CONSTRAINT observation_artifacts_pkey PRIMARY KEY (id),
    CONSTRAINT uq_observation_artifacts_scope_id UNIQUE (scope_id, id),
    CONSTRAINT uq_observation_artifacts_scope_revision_id UNIQUE (scope_id, revision, id),
    CONSTRAINT ck_observation_artifacts_base CHECK (
        (kind = 'full' AND base_artifact_id IS NULL) OR (kind = 'changes' AND base_artifact_id IS NOT NULL)
    ),
    CONSTRAINT ck_observation_artifacts_kind CHECK (kind IN ('full', 'changes')),
    CONSTRAINT ck_observation_artifacts_length CHECK (octet_length(payload) = compressed_bytes),
    CONSTRAINT ck_observation_artifacts_location CHECK (payload IS NOT NULL OR blob_key IS NOT NULL)
);

CREATE UNIQUE INDEX uq_observation_artifacts_changes_revision
    ON observation_artifacts (scope_id, revision, base_artifact_id) WHERE kind = 'changes';
CREATE UNIQUE INDEX uq_observation_artifacts_full_revision
    ON observation_artifacts (scope_id, revision) WHERE kind = 'full';

-- Foreign keys last: a scope points at its ready artifact, and every artifact at its scope.
ALTER TABLE observation_artifacts
    ADD CONSTRAINT fk_observation_artifacts_base
        FOREIGN KEY (scope_id, base_artifact_id) REFERENCES observation_artifacts (scope_id, id),
    ADD CONSTRAINT observation_artifacts_scope_id_fkey
        FOREIGN KEY (scope_id) REFERENCES observation_scopes (id);
ALTER TABLE observation_drafts
    ADD CONSTRAINT observation_drafts_scope_id_fkey FOREIGN KEY (scope_id) REFERENCES observation_scopes (id);
ALTER TABLE observation_history_records
    ADD CONSTRAINT observation_history_records_scope_id_fkey FOREIGN KEY (scope_id) REFERENCES observation_scopes (id);
ALTER TABLE observation_memberships
    ADD CONSTRAINT fk_observation_memberships_observation
        FOREIGN KEY (scope_id, logical_id) REFERENCES observations (scope_id, logical_id) ON DELETE CASCADE,
    ADD CONSTRAINT fk_observation_memberships_overlay
        FOREIGN KEY (scope_id, overlay_id) REFERENCES observation_overlays (scope_id, overlay_id),
    ADD CONSTRAINT observation_memberships_definition_id_fkey
        FOREIGN KEY (definition_id) REFERENCES observation_definitions (id);
ALTER TABLE observation_outbox
    ADD CONSTRAINT observation_outbox_publication_id_fkey
        FOREIGN KEY (publication_id) REFERENCES observation_publications (id),
    ADD CONSTRAINT observation_outbox_scope_id_fkey FOREIGN KEY (scope_id) REFERENCES observation_scopes (id);
ALTER TABLE observation_overlay_reservations
    ADD CONSTRAINT fk_observation_overlay_reservations_overlay
        FOREIGN KEY (scope_id, overlay_id) REFERENCES observation_overlays (scope_id, overlay_id);
ALTER TABLE observation_overlays
    ADD CONSTRAINT observation_overlays_scope_id_fkey FOREIGN KEY (scope_id) REFERENCES observation_scopes (id);
ALTER TABLE observation_publications
    ADD CONSTRAINT observation_publications_draft_id_fkey FOREIGN KEY (draft_id) REFERENCES observation_drafts (id),
    ADD CONSTRAINT observation_publications_scope_id_fkey FOREIGN KEY (scope_id) REFERENCES observation_scopes (id);
ALTER TABLE observation_scopes
    ADD CONSTRAINT fk_observation_scopes_ready_artifact
        FOREIGN KEY (id, ready_revision, ready_artifact_id) REFERENCES observation_artifacts (scope_id, revision, id);
ALTER TABLE observations
    ADD CONSTRAINT observations_scope_id_fkey FOREIGN KEY (scope_id) REFERENCES observation_scopes (id);
