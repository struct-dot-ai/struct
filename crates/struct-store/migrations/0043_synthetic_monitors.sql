-- Synthetic monitors: a request Struct makes on a schedule to check an endpoint answers as it
-- should, when each is next due, and how its last run went.
--
-- headers               The request's headers as one sealed envelope, never their values; null
--                       when there are none.
-- assertions            What the answer must satisfy: the status codes, the most time it may take
--                       and the text its body must hold.
-- locations             Where the request is made from.
-- alert_monitor_id      The monitor that alerts on this synthetic monitor's failed runs, if any.
-- next_run_at           When the next run is due; null until the first. A runner that takes a run
--                       moves it to the end of that run's time in the statement that takes it.
-- consecutive_failures  Failed runs in a row, counted in the statement that records a run.

CREATE TABLE synthetic_monitors (
    id varchar(36) NOT NULL,
    name varchar(100) NOT NULL,
    url text NOT NULL,
    method varchar(8) NOT NULL,
    headers text,
    interval_seconds integer NOT NULL,
    timeout_seconds integer NOT NULL,
    assertions jsonb NOT NULL,
    locations jsonb NOT NULL,
    enabled boolean NOT NULL,
    alert_monitor_id varchar(36),
    created_by varchar(255),
    next_run_at timestamptz,
    consecutive_failures integer DEFAULT 0 NOT NULL,
    last_run_at timestamptz,
    last_success_at timestamptz,
    last_status_code integer,
    last_duration_ms integer,
    last_error text,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT synthetic_monitors_pkey PRIMARY KEY (id),
    CONSTRAINT uq_synthetic_monitor_name UNIQUE (name)
);
