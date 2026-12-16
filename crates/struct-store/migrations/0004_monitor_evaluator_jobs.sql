-- The evaluator's periodic jobs, one row each, with a lease so only one process runs a job at a
-- time and the next run is due at next_run_at.

CREATE TABLE monitor_evaluator_jobs (
    name varchar(64) NOT NULL,
    next_run_at timestamptz NOT NULL,
    lease_owner text,
    lease_token uuid,
    lease_until timestamptz,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT monitor_evaluator_jobs_pkey PRIMARY KEY (name)
);

-- Closing stale pending firings and deleting old firings, notifications and finished deliveries,
-- due at once. A job is claimed by updating its row, so the row must exist.
INSERT INTO monitor_evaluator_jobs (name, next_run_at, created_at, updated_at)
VALUES ('cleanup_stale_firings', now(), now(), now());
