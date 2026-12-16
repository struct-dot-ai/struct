-- Settings of the installation as a whole, one row each, by name.
--
-- observations_switch  {"enabled", "at", "actor", "reason"}: whether SDKs get Observations.
--                      Absent means on. Its history is observation_switch_changes, written in
--                      the same transaction.
CREATE TABLE settings (
    name varchar(64) NOT NULL,
    value jsonb NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT settings_pkey PRIMARY KEY (name)
);
