-- Accounts: people who sign in to this installation with an email and a password, their
-- sessions, their invitation and password reset links, and the audit log of sign-ins and account
-- changes. Only an Argon2id hash of a password and only the SHA-256 of a session's, a CSRF or a
-- link's token is stored, never the secret itself.
--
-- admin   may do what the administrator key may.
-- member  may do what an API key with the six automation scopes may.
--
-- Removing a person deletes their row, their sessions and their reset links.
CREATE TABLE accounts (
    id varchar(40) NOT NULL,
    -- Trimmed and lowercase, so one address is one account.
    email varchar(254) NOT NULL,
    name varchar(255),
    role varchar(16) NOT NULL,
    -- The PHC string of an Argon2id hash.
    password_hash text NOT NULL,
    -- Wrong passwords since the last right one or the last lock.
    failed_attempts integer DEFAULT 0 NOT NULL,
    locked_until timestamptz,
    -- Who made it: token:<key id> for the first admin, invitation for one who joined.
    created_by varchar(255) NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT accounts_pkey PRIMARY KEY (id),
    CONSTRAINT uq_accounts_email UNIQUE (email),
    CONSTRAINT ck_accounts_role CHECK (role IN ('admin', 'member')),
    CONSTRAINT ck_accounts_email CHECK (email = lower(btrim(email)) AND position('@' in email) > 1)
);

CREATE TABLE account_sessions (
    id varchar(40) NOT NULL,
    account_id varchar(40) NOT NULL,
    -- Lowercase hex SHA-256 of the session's token, which only the person's cookie holds.
    token_hash varchar(64) NOT NULL,
    csrf_hash varchar(64) NOT NULL,
    created_at timestamptz NOT NULL,
    last_seen_at timestamptz NOT NULL,
    -- The absolute end. A session also ends once unused for the server's idle limit.
    expires_at timestamptz NOT NULL,
    CONSTRAINT account_sessions_pkey PRIMARY KEY (id),
    CONSTRAINT uq_account_sessions_token_hash UNIQUE (token_hash),
    CONSTRAINT fk_account_sessions_account FOREIGN KEY (account_id) REFERENCES accounts (id) ON DELETE CASCADE,
    CONSTRAINT ck_account_sessions_hashes CHECK (token_hash ~ '^[0-9a-f]{64}$' AND csrf_hash ~ '^[0-9a-f]{64}$')
);
CREATE INDEX ix_account_sessions_account ON account_sessions (account_id);

-- invite  joins a new person with role; reset sets a new password for account_id. A link works
-- once (used_at), until expires_at, unless revoked.
CREATE TABLE account_links (
    id varchar(40) NOT NULL,
    kind varchar(16) NOT NULL,
    email varchar(254) NOT NULL,
    role varchar(16) NOT NULL,
    account_id varchar(40),
    token_hash varchar(64) NOT NULL,
    created_by varchar(255) NOT NULL,
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    used_at timestamptz,
    revoked_at timestamptz,
    CONSTRAINT account_links_pkey PRIMARY KEY (id),
    CONSTRAINT uq_account_links_token_hash UNIQUE (token_hash),
    CONSTRAINT fk_account_links_account FOREIGN KEY (account_id) REFERENCES accounts (id) ON DELETE CASCADE,
    CONSTRAINT ck_account_links_kind CHECK ((kind = 'invite' AND account_id IS NULL) OR (kind = 'reset' AND account_id IS NOT NULL)),
    CONSTRAINT ck_account_links_role CHECK (role IN ('admin', 'member')),
    CONSTRAINT ck_account_links_token_hash CHECK (token_hash ~ '^[0-9a-f]{64}$')
);
CREATE INDEX ix_account_links_pending ON account_links (kind, created_at DESC) WHERE used_at IS NULL AND revoked_at IS NULL;

-- Sign-ins, sign-outs and account changes. Never a password or a token.
CREATE TABLE account_audit (
    id bigint GENERATED ALWAYS AS IDENTITY,
    at timestamptz NOT NULL,
    actor varchar(255) NOT NULL,
    action varchar(64) NOT NULL,
    target varchar(255),
    outcome varchar(64) NOT NULL,
    CONSTRAINT account_audit_pkey PRIMARY KEY (id)
);
CREATE INDEX ix_account_audit_at ON account_audit (at);
