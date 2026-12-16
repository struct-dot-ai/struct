-- Monitors: the rules, the state of their checks, their alerts and the delivery of those alerts.
--
-- Names are unqualified. The runner sets search_path to the configured schema for the whole
-- transaction, so every table, index, function and trigger here is created in that schema.

-- A monitor's evaluation revision changes whenever what its checks compute changes, so a
-- check that read the old definition can tell its result is stale.
CREATE FUNCTION stamp_monitor_evaluation_revision() RETURNS trigger
LANGUAGE plpgsql AS $body$
BEGIN
    NEW.evaluation_revision := pg_catalog.gen_random_uuid();
    RETURN NEW;
END;
$body$;

CREATE TABLE monitors (
    id varchar(36) NOT NULL,
    name varchar(255) NOT NULL,
    description text,
    severity varchar(20) DEFAULT 'warning' NOT NULL,
    source_type varchar(20) NOT NULL,
    source_config jsonb NOT NULL,
    evaluation_window_seconds integer NOT NULL,
    cadence_seconds integer NOT NULL,
    threshold jsonb NOT NULL,
    for_seconds integer DEFAULT 0 NOT NULL,
    enabled boolean DEFAULT true NOT NULL,
    silenced_until timestamptz,
    current_state varchar(20) DEFAULT 'inactive' NOT NULL,
    next_eval_at timestamptz NOT NULL,
    last_evaluated_at timestamptz,
    labels jsonb DEFAULT '{}' NOT NULL,
    group_by_keys jsonb DEFAULT '[]' NOT NULL,
    delivery_configs jsonb DEFAULT '[]' NOT NULL,
    no_data_behavior text DEFAULT 'ignore' NOT NULL,
    no_data_threshold_seconds integer DEFAULT 600 NOT NULL,
    deleted_at timestamptz,
    created_by varchar(255),
    updated_by varchar(255),
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    recovery_for_seconds integer DEFAULT 0 NOT NULL,
    group_expiry_seconds integer DEFAULT 86400 NOT NULL,
    notification_group_ids jsonb DEFAULT '[]' NOT NULL,
    retry_eval_at timestamptz,
    failed_checks_in_a_row integer DEFAULT 0 NOT NULL,
    last_check_error text,
    unhealthy_since timestamptz,
    counted_check_ids jsonb,
    lease_owner text,
    lease_token uuid,
    lease_until timestamptz,
    attempts integer DEFAULT 0 NOT NULL,
    claimed_at timestamptz,
    evaluation_revision uuid,
    CONSTRAINT monitors_pkey PRIMARY KEY (id),
    CONSTRAINT monitors_group_by_keys_max_dimensions
        CHECK (jsonb_typeof(group_by_keys) = 'array' AND jsonb_array_length(group_by_keys) <= 4)
);

CREATE INDEX ix_monitors_find_due ON monitors (next_eval_at) WHERE enabled = true AND deleted_at IS NULL;
CREATE INDEX ix_monitors_enabled ON monitors (enabled) WHERE deleted_at IS NULL;
CREATE INDEX ix_monitors_labels ON monitors USING gin (labels);
CREATE UNIQUE INDEX ix_monitors_name_unique ON monitors (name) WHERE deleted_at IS NULL;

CREATE TRIGGER stamp_monitor_evaluation_revision
BEFORE UPDATE OF source_type, source_config, threshold, evaluation_window_seconds,
                 cadence_seconds, group_by_keys, enabled, deleted_at ON monitors
FOR EACH ROW WHEN (
    (OLD.source_type, OLD.source_config, OLD.threshold, OLD.evaluation_window_seconds,
     OLD.cadence_seconds, OLD.enabled, OLD.deleted_at) IS DISTINCT FROM
    (NEW.source_type, NEW.source_config, NEW.threshold, NEW.evaluation_window_seconds,
     NEW.cadence_seconds, NEW.enabled, NEW.deleted_at)
    OR NOT (OLD.group_by_keys @> NEW.group_by_keys AND NEW.group_by_keys @> OLD.group_by_keys)
)
EXECUTE FUNCTION stamp_monitor_evaluation_revision();

-- One row per state a monitor (or one group of it) entered. An open firing has no ended_at.
CREATE TABLE monitor_firings (
    id varchar(36) NOT NULL,
    monitor_id varchar(36) NOT NULL,
    state varchar(30) NOT NULL,
    started_at timestamptz NOT NULL,
    ended_at timestamptz,
    query_value double precision,
    evaluation_details jsonb DEFAULT '{}' NOT NULL,
    group_dimensions jsonb DEFAULT '{}' NOT NULL,
    fingerprint varchar(64) NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT monitor_firings_pkey PRIMARY KEY (id),
    CONSTRAINT monitor_firings_monitor_id_fkey FOREIGN KEY (monitor_id) REFERENCES monitors (id)
);

CREATE INDEX ix_monitor_firings_active ON monitor_firings (monitor_id) WHERE ended_at IS NULL;
CREATE INDEX ix_monitor_firings_recent ON monitor_firings (monitor_id, started_at);
CREATE INDEX ix_monitor_firings_state ON monitor_firings (state, started_at) WHERE ended_at IS NULL;

-- The delivery queue: each alert, all-clear or repeat a firing owes, written in the same
-- transaction as the firing's change and sent by whoever claims it.
CREATE TABLE monitor_delivery (
    id varchar(36) NOT NULL,
    monitor_id varchar(36) NOT NULL,
    firing_id varchar(36) NOT NULL,
    action varchar(20) NOT NULL,
    status varchar(16) DEFAULT 'pending' NOT NULL,
    attempts integer DEFAULT 0 NOT NULL,
    next_attempt_at timestamptz DEFAULT now() NOT NULL,
    last_error_kind text,
    lease_owner text,
    lease_token uuid,
    lease_until timestamptz,
    finished_at timestamptz,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT monitor_delivery_pkey PRIMARY KEY (id),
    CONSTRAINT ck_monitor_delivery_action
        CHECK (action IN ('DISPATCH_FIRING', 'DISPATCH_RESOLVED', 'DISPATCH_REPEAT')),
    CONSTRAINT ck_monitor_delivery_status
        CHECK (status IN ('pending', 'delivered', 'exhausted', 'dropped')),
    CONSTRAINT monitor_delivery_monitor_id_fkey FOREIGN KEY (monitor_id) REFERENCES monitors (id)
);

CREATE INDEX ix_monitor_delivery_pending ON monitor_delivery (firing_id, created_at, id) WHERE status = 'pending';
CREATE UNIQUE INDEX uq_monitor_delivery_firing_action ON monitor_delivery (firing_id, action)
    WHERE action IN ('DISPATCH_FIRING', 'DISPATCH_RESOLVED');

-- The ledger of messages sent: one row per receiver reached.
CREATE TABLE monitor_notifications (
    id varchar(36) NOT NULL,
    monitor_id varchar(36) NOT NULL,
    firing_id varchar(36),
    fingerprint varchar(64) NOT NULL,
    receiver_type varchar(20) NOT NULL,
    receiver_key varchar(500) NOT NULL,
    sent_at timestamptz NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT monitor_notifications_pkey PRIMARY KEY (id),
    CONSTRAINT monitor_notifications_monitor_id_fkey FOREIGN KEY (monitor_id) REFERENCES monitors (id)
);

CREATE INDEX ix_monitor_notifications_dedup
    ON monitor_notifications (monitor_id, fingerprint, receiver_type, receiver_key, sent_at);
CREATE INDEX ix_monitor_notifications_sent_at ON monitor_notifications (sent_at);
CREATE UNIQUE INDEX uq_monitor_notifications_firing_receiver
    ON monitor_notifications (monitor_id, firing_id, receiver_type, receiver_key) WHERE firing_id IS NOT NULL;

CREATE TABLE monitor_silences (
    id varchar(36) NOT NULL,
    monitor_id varchar(36) NOT NULL,
    silenced_until timestamptz NOT NULL,
    reason text,
    created_by varchar(255),
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT monitor_silences_pkey PRIMARY KEY (id),
    CONSTRAINT monitor_silences_monitor_id_fkey FOREIGN KEY (monitor_id) REFERENCES monitors (id)
);

CREATE INDEX ix_monitor_silences_active ON monitor_silences (monitor_id, silenced_until);

-- Each monitor's latest check: what it found, per group, and what limited it.
CREATE TABLE monitor_evaluation_outcomes (
    monitor_id varchar(36) NOT NULL,
    evaluation_revision uuid,
    check_at timestamptz NOT NULL,
    evaluated_at timestamptz,
    completed_at timestamptz NOT NULL,
    status varchar(12) NOT NULL,
    limitations jsonb NOT NULL,
    last_success_at timestamptz,
    groups jsonb NOT NULL,
    absent_groups jsonb NOT NULL,
    absent_overflow_at timestamptz,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    service_projection jsonb,
    CONSTRAINT monitor_evaluation_outcomes_pkey PRIMARY KEY (monitor_id),
    CONSTRAINT monitor_outcome_status_valid CHECK (status IN ('evaluated', 'no_data', 'error')),
    CONSTRAINT monitor_outcome_absent_limit CHECK (jsonb_array_length(absent_groups) <= 1000),
    CONSTRAINT monitor_outcome_group_limit CHECK (jsonb_array_length(groups) <= 1000),
    CONSTRAINT monitor_evaluation_outcomes_monitor_id_fkey
        FOREIGN KEY (monitor_id) REFERENCES monitors (id) ON DELETE CASCADE
);

-- How far an each-new-row monitor has read.
CREATE TABLE monitor_row_cursors (
    monitor_id varchar(36) NOT NULL,
    ingested_at_us bigint NOT NULL,
    row_hash text,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT monitor_row_cursors_pkey PRIMARY KEY (monitor_id),
    CONSTRAINT monitor_row_cursors_monitor_id_fkey
        FOREIGN KEY (monitor_id) REFERENCES monitors (id) ON DELETE CASCADE
);

-- An anomaly monitor's expected range, per group and hour of the week.
CREATE TABLE monitor_anomaly_bands (
    monitor_id varchar(36) NOT NULL,
    group_key text NOT NULL,
    slot smallint NOT NULL,
    monitor_version varchar(64) NOT NULL,
    center double precision NOT NULL,
    spread double precision NOT NULL,
    model varchar(16) NOT NULL,
    samples integer NOT NULL,
    trained_at timestamptz NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT monitor_anomaly_bands_pkey PRIMARY KEY (monitor_id, group_key, slot),
    CONSTRAINT ck_monitor_anomaly_bands_model CHECK (model IN ('seasonal', 'recent')),
    CONSTRAINT ck_monitor_anomaly_bands_slot CHECK (slot >= 0 AND slot <= 167),
    CONSTRAINT monitor_anomaly_bands_monitor_id_fkey
        FOREIGN KEY (monitor_id) REFERENCES monitors (id) ON DELETE CASCADE
);

-- When an anomaly monitor's bands were last trained, and for which version of it.
CREATE TABLE monitor_anomaly_band_trainings (
    monitor_id varchar(36) NOT NULL,
    monitor_version varchar(64) NOT NULL,
    trained_at timestamptz NOT NULL,
    bands integer NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT monitor_anomaly_band_trainings_pkey PRIMARY KEY (monitor_id),
    CONSTRAINT monitor_anomaly_band_trainings_monitor_id_fkey
        FOREIGN KEY (monitor_id) REFERENCES monitors (id) ON DELETE CASCADE
);
