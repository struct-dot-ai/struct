-- Keys: how people and programs sign in to this installation. Only a key's SHA-256 is stored,
-- never the key itself, which is shown once when it is made.
--
-- admin   the administrator key made at first start. It may do everything, including make
--         and revoke other keys. There is at most one.
-- api     does what its scopes name.
-- ingest  sends telemetry. A signed one (signing_key_id) also reads Observation configuration:
--         every service and environment, or with observation_reads_restricted only the pairs in
--         observation_read_grants (none once the last is removed).
--
-- Revoking a key deletes its row.
CREATE TABLE keys (
    id varchar(36) NOT NULL,
    kind varchar(16) NOT NULL,
    name varchar(255) NOT NULL,
    description text,
    -- What key lists show so people can tell keys apart: the key's first characters.
    prefix varchar(16) NOT NULL,
    -- Lowercase hex SHA-256 of the key's text. A key is found by this alone.
    key_hash varchar(64) NOT NULL,
    scopes varchar(64)[] DEFAULT '{}' NOT NULL,
    observation_reads_restricted boolean DEFAULT false NOT NULL,
    -- For a signed ingest key, the key id of the secret in ingest_key_signing_secrets that signed
    -- it; NULL for every other key.
    signing_key_id varchar(8),
    -- NULL never expires.
    expires_at timestamptz,
    -- Who made it, as the API records it: token:<id> of the key that called, or first-start for
    -- the administrator key made at first start.
    created_by varchar(255),
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT keys_pkey PRIMARY KEY (id),
    CONSTRAINT uq_keys_key_hash UNIQUE (key_hash),
    CONSTRAINT ck_keys_kind CHECK (kind IN ('admin', 'api', 'ingest')),
    CONSTRAINT ck_keys_key_hash CHECK (key_hash ~ '^[0-9a-f]{64}$'),
    CONSTRAINT ck_keys_scopes CHECK (kind = 'api' OR cardinality(scopes) = 0),
    CONSTRAINT ck_keys_observation_reads CHECK (kind = 'ingest' OR NOT observation_reads_restricted),
    CONSTRAINT ck_keys_signing_key_id CHECK (kind = 'ingest' OR signing_key_id IS NULL),
    CONSTRAINT ck_keys_admin_never_expires CHECK (kind <> 'admin' OR expires_at IS NULL)
);

-- At most one administrator key. Replacing it deletes the old row and inserts the new one in one
-- transaction.
CREATE UNIQUE INDEX uq_keys_one_admin ON keys ((true)) WHERE kind = 'admin';

-- Which service and environment pairs a key may read Observation configuration for: an api key
-- with the observations:read scope, or an ingest key with observation_reads_restricted. A grant
-- goes with its key.
CREATE TABLE observation_read_grants (
    id varchar(36) NOT NULL,
    key_id varchar(36) NOT NULL,
    service_name varchar(255) NOT NULL,
    environment varchar(255) NOT NULL,
    created_by varchar(255) NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT observation_read_grants_pkey PRIMARY KEY (id),
    -- Also the index behind the check on each request, which filters on all three columns.
    CONSTRAINT uq_observation_read_grants_pair UNIQUE (key_id, service_name, environment),
    CONSTRAINT fk_observation_read_grants_key_id FOREIGN KEY (key_id) REFERENCES keys (id) ON DELETE CASCADE
);

-- The secrets ingest keys are signed with, by key id. The first is made at first start. A signed
-- key's tag lets ingest refuse a key this installation never made without reading keys; a key is
-- still accepted only if its hash is in keys. The secret is 32 bytes as base64url text.
CREATE TABLE ingest_key_signing_secrets (
    key_id varchar(8) NOT NULL,
    secret varchar(43) NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT ingest_key_signing_secrets_pkey PRIMARY KEY (key_id),
    CONSTRAINT ck_ingest_key_signing_secrets_key_id CHECK (key_id ~ '^[a-z0-9]{1,8}$'),
    CONSTRAINT ck_ingest_key_signing_secrets_secret CHECK (secret ~ '^[A-Za-z0-9_-]{43}$')
);
