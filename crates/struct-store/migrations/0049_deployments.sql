-- Deployments: one row per time a commit reached an environment, as a deploy script records it.
--
-- id                In lowercase, so an id asked for in any letter case names one row.
-- source            How it was recorded: custom (the API) or github, as the hosted API names them.
-- external_id       The caller's own key for the deployment. One source's keys are unique, so a
--                   repeated call finds the row it made.
-- repository_owner  The two halves of owner/name, spelled as the caller sent them.
-- repository_name
-- owner_key         What reads compare in their place: each letter in lowercase, written by the server
-- name_key          (struct-api's name_key), so that the database's locale doesn't decide.
-- environment       Compared exactly, including case.
-- previous_sha      The commit this one replaced: the caller's, or the last successful
--                   deployment's before it. NULL for a first deployment.
-- deployed_at       When the deployment happened; created_at is when it was recorded.
CREATE TABLE deployments (
    id varchar(36) COLLATE "C" NOT NULL,
    source varchar(32) NOT NULL,
    external_id varchar(255) NOT NULL,
    repository_owner varchar(255) NOT NULL,
    repository_name varchar(255) NOT NULL,
    owner_key text NOT NULL,
    name_key text NOT NULL,
    environment varchar(255) NOT NULL,
    sha varchar(64) NOT NULL,
    previous_sha varchar(64),
    status varchar(32) NOT NULL,
    deployed_at timestamptz NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT ck_deployments_id CHECK (id = lower(id)),
    CONSTRAINT ck_deployments_source CHECK (source IN ('github', 'custom')),
    CONSTRAINT ck_deployments_status CHECK (status IN ('success', 'failure', 'error')),
    CONSTRAINT deployments_pkey PRIMARY KEY (id),
    CONSTRAINT uq_deployments_source_external_id UNIQUE (source, external_id)
);

-- The newest deployments of every repository.
CREATE INDEX ix_deployments_deployed_at ON deployments (deployed_at, id);
-- One repository's deployments to one environment, newest first: a query range's, and the commit a
-- new deployment replaces.
CREATE INDEX ix_deployments_repo_env_deployed_at
    ON deployments (owner_key, name_key, environment, deployed_at, id);
