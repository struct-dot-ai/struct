-- Service level objectives: a target share of good requests to one service over a rolling window.
-- Each SLO owns two ordinary monitors, its fast and its slow burn alert. Their ids are kept here, and
-- each monitor carries the SLO's id as a label (struct_slo_id), so a lost id can be found again.
-- Their severity, notification groups and no-data choice live on those monitors, never here.

CREATE TABLE slos (
    id varchar(36) NOT NULL,
    name varchar(100) NOT NULL,
    service varchar(255) NOT NULL,
    filter text,
    indicator varchar(16) NOT NULL,
    latency_threshold_ms integer,
    target_percent numeric(6, 3) NOT NULL,
    window_days integer NOT NULL,
    enabled boolean NOT NULL,
    fast_monitor_id varchar(36),
    slow_monitor_id varchar(36),
    created_by varchar(255),
    updated_by varchar(255),
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT slos_pkey PRIMARY KEY (id),
    CONSTRAINT uq_slo_name UNIQUE (name)
);
