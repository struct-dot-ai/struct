-- Notification groups: named sets of destinations that monitors send to by id
-- (monitors.notification_group_ids), next to each monitor's own delivery_configs.

CREATE TABLE notification_groups (
    id varchar(36) NOT NULL,
    name varchar(255) NOT NULL,
    description text,
    destinations jsonb DEFAULT '[]' NOT NULL,
    deleted_at timestamptz,
    created_by varchar(255),
    updated_by varchar(255),
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT notification_groups_pkey PRIMARY KEY (id)
);

CREATE UNIQUE INDEX ix_notification_groups_name_unique ON notification_groups (name) WHERE deleted_at IS NULL;
