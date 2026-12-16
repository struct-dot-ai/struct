-- Prometheus scrape endpoints: each one is fetched once a minute and what it returns is stored as
-- metrics, with the scrape's own up series.
--
-- name             Becomes service.name on every series of the endpoint, so it is unique.
-- url              The URL as fetched. It never holds a secret: a URL given by a person carries no
--                  query string, and it is shown to every reader of the endpoint list.
-- preset           The preset the endpoint was made from, such as generic or supabase.
-- auth_type        none, basic or bearer.
-- credentials      The sign-in, sealed: an opaque envelope, never the secret itself, and absent
--                  for none. It is never returned.
-- created_by       Who added the endpoint, as the API records it.
-- last_scrape_at   When the last recorded scrape was made. A scrape's result is recorded only
-- last_success_at  when no later one is, so an older result never replaces a newer one.
-- last_error       Why the last scrape failed, in words that never hold a URL or a secret.
-- last_samples     How many samples the last good scrape read.
CREATE TABLE metric_scrape_endpoints (
    id varchar(36) NOT NULL,
    name varchar(100) NOT NULL,
    url text NOT NULL,
    preset varchar(40) NOT NULL,
    auth_type varchar(16) NOT NULL,
    credentials text,
    enabled boolean NOT NULL,
    created_by varchar(255),
    last_scrape_at timestamptz,
    last_success_at timestamptz,
    last_error text,
    last_samples integer,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT metric_scrape_endpoints_pkey PRIMARY KEY (id),
    CONSTRAINT uq_metric_scrape_endpoint_name UNIQUE (name)
);
