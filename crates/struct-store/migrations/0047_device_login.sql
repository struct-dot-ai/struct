-- Device login for the CLI (RFC 8628): a session's kind, and the device codes the CLI polls with.
-- Only the SHA-256 of a device code and of a user code is stored, never the codes.
--
-- browser  a session whose token is in the struct_session cookie (every session before this).
-- cli      a session whose token (ut-) the CLI sends as a bearer key, from an approved device code.
ALTER TABLE account_sessions
    ADD COLUMN kind varchar(16) DEFAULT 'browser' NOT NULL,
    ADD CONSTRAINT ck_account_sessions_kind CHECK (kind IN ('browser', 'cli'));

-- pending   waiting for a signed-in person to approve or deny it.
-- approved  approved by account_id; the CLI's next poll redeems it.
-- denied    denied by account_id.
-- redeemed  approved, and its session was made.
-- Removing a person deletes the codes they decided.
CREATE TABLE account_device_codes (
    id varchar(40) NOT NULL,
    device_code_hash varchar(64) NOT NULL,
    user_code_hash varchar(64) NOT NULL,
    client_id varchar(100) NOT NULL,
    device_name varchar(100),
    status varchar(16) NOT NULL,
    account_id varchar(40),
    -- The least time between two polls, in seconds; it grows after slow_down.
    interval_seconds integer NOT NULL,
    last_polled_at timestamptz,
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    decided_at timestamptz,
    CONSTRAINT account_device_codes_pkey PRIMARY KEY (id),
    CONSTRAINT uq_account_device_codes_device_code_hash UNIQUE (device_code_hash),
    CONSTRAINT fk_account_device_codes_account FOREIGN KEY (account_id) REFERENCES accounts (id) ON DELETE CASCADE,
    CONSTRAINT ck_account_device_codes_status CHECK (status IN ('pending', 'approved', 'denied', 'redeemed')),
    CONSTRAINT ck_account_device_codes_decided CHECK ((status = 'pending') = (account_id IS NULL)),
    CONSTRAINT ck_account_device_codes_hashes CHECK (device_code_hash ~ '^[0-9a-f]{64}$' AND user_code_hash ~ '^[0-9a-f]{64}$')
);
CREATE INDEX ix_account_device_codes_user_code ON account_device_codes (user_code_hash) WHERE status = 'pending';
CREATE INDEX ix_account_device_codes_expires ON account_device_codes (expires_at);
