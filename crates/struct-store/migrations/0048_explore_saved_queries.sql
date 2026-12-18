-- Explore's saved queries: one row per query someone saved in Explore.
--
-- owner_user_id  The person who saved it; only they change it.
-- signal         The Explore tab it is listed on: logs, traces or metrics.
-- visibility     private: its owner's alone; team: everyone sees and opens it.
-- document_text  The query document without its range, as the compact JSON text its writer sent,
--                in their key order (JSONB would re-sort the keys). A saved query runs over the
--                range in view when it is opened.

CREATE TABLE explore_saved_queries (
    id varchar(36) NOT NULL,
    owner_user_id varchar(255) NOT NULL,
    signal varchar(16) NOT NULL,
    name varchar(120) NOT NULL,
    visibility varchar(16) NOT NULL,
    document_text text NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT ck_explore_saved_queries_signal CHECK (signal IN ('logs', 'traces', 'metrics')),
    CONSTRAINT ck_explore_saved_queries_visibility CHECK (visibility IN ('private', 'team')),
    CONSTRAINT explore_saved_queries_pkey PRIMARY KEY (id)
);

-- The one read: a tab's queries by name.
CREATE INDEX ix_explore_saved_queries_signal_name ON explore_saved_queries (signal, name, id);
