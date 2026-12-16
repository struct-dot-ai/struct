-- Saved dashboards: each dashboard's identity, owner, visibility and latest version, and every saved
-- version's exact struct.dashboard/v1 text (a version is never changed once written), and the
-- installation's home dashboard.
--
-- dashboards           One row per dashboard, deleted ones included (deleted_at, deleted_by). slug is
--                      the document's id, fixed at creation and unique, deleted dashboards included.
--                      title, folder and panel_count are copied from the latest version, so lists never
--                      parse documents. creation_identity and creation_key are a create's
--                      idempotency key; creation_hash is what it created.
-- dashboard_versions   One row per saved version: the writer's exact text (JSONB would re-sort keys and
--                      respell numbers), its content hash, its author, and the idempotency key of the
--                      save that wrote it.
-- dashboard_home       At most one row: the dashboard chosen as the home, by id. No foreign key: the
--                      choice is kept while that dashboard is deleted or private, and counts again
--                      once it is restored or shared.

CREATE TABLE dashboards (
    id varchar(36) NOT NULL,
    slug varchar(64) NOT NULL,
    title varchar(200) NOT NULL,
    folder varchar(120),
    panel_count integer NOT NULL,
    visibility varchar(16) NOT NULL,
    owner_user_id varchar(255),
    owner_agent_id varchar(36),
    creator jsonb NOT NULL,
    creation_identity varchar(261) NOT NULL,
    creation_key varchar(128) NOT NULL,
    creation_hash varchar(64) NOT NULL,
    latest_version integer NOT NULL,
    deleted_at timestamptz,
    deleted_by jsonb,
    search_vector tsvector GENERATED ALWAYS AS (setweight(to_tsvector('simple'::regconfig, title), 'A') || setweight(to_tsvector('simple'::regconfig, COALESCE(folder, '')), 'B')) STORED,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT ck_dashboards_private_owner CHECK (visibility <> 'private' OR owner_user_id IS NOT NULL),
    CONSTRAINT ck_dashboards_visibility CHECK (visibility IN ('team', 'private')),
    CONSTRAINT ck_dashboards_deleted CHECK ((deleted_at IS NULL) = (deleted_by IS NULL)),
    CONSTRAINT ck_dashboards_version CHECK (latest_version >= 1),
    CONSTRAINT ck_dashboards_owner CHECK (owner_user_id IS NULL OR owner_agent_id IS NULL),
    CONSTRAINT ck_dashboards_panel_count CHECK (panel_count >= 1),
    CONSTRAINT dashboards_pkey PRIMARY KEY (id),
    CONSTRAINT uq_dashboards_creation_key UNIQUE (creation_identity, creation_key),
    CONSTRAINT uq_dashboards_slug UNIQUE (slug)
);

CREATE INDEX ix_dashboards_search_vector ON dashboards USING gin (search_vector);
CREATE INDEX ix_dashboards_updated ON dashboards (updated_at, id);

CREATE TABLE dashboard_versions (
    dashboard_id varchar(36) NOT NULL,
    version integer NOT NULL,
    format varchar(32) NOT NULL,
    document_text text NOT NULL,
    content_hash varchar(64) NOT NULL,
    author jsonb NOT NULL,
    based_on_version integer,
    restored_from_version integer,
    write_identity varchar(261) NOT NULL,
    write_key varchar(128) NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT ck_dashboard_versions_format CHECK (format = 'struct.dashboard/v1'),
    CONSTRAINT ck_dashboard_versions_based_on CHECK (based_on_version IS NULL OR (based_on_version >= 1 AND based_on_version < version)),
    CONSTRAINT ck_dashboard_versions_restored_from CHECK (restored_from_version IS NULL OR (restored_from_version >= 1 AND restored_from_version < version)),
    CONSTRAINT ck_dashboard_versions_version CHECK (version >= 1),
    CONSTRAINT fk_dashboard_versions_dashboard FOREIGN KEY (dashboard_id) REFERENCES dashboards (id) ON DELETE CASCADE,
    CONSTRAINT dashboard_versions_pkey PRIMARY KEY (dashboard_id, version),
    CONSTRAINT uq_dashboard_versions_write_key UNIQUE (dashboard_id, write_identity, write_key)
);

CREATE TABLE dashboard_home (
    singleton boolean DEFAULT true NOT NULL,
    dashboard_id varchar(36),
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT ck_dashboard_home_singleton CHECK (singleton),
    CONSTRAINT dashboard_home_pkey PRIMARY KEY (singleton)
);
