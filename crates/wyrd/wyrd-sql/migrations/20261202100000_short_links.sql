-- Short links for explicit Share actions in the console.
-- Stores bounded internal investigation navigation state with fixed expiry
-- derived by PostgreSQL (`statement_timestamp()` + duration). No credentials,
-- result snapshots, or private definitions are stored. Forced RLS isolates
-- tenant reads and writes; operator maintenance reaps expired rows in bounded
-- batches using the expiry index.
CREATE TABLE wyrd.short_links (
    data_tenant_id          UUID        NOT NULL REFERENCES platform.tenants(data_tenant_id),
    link_id                 TEXT        NOT NULL CHECK (char_length(link_id) BETWEEN 8 AND 64),
    route_kind              TEXT        NOT NULL CHECK (route_kind IN ('verify', 'observe', 'trace', 'execution', 'home', 'query', 'dashboard')),
    target_state            JSONB       NOT NULL CHECK (octet_length(target_state::text) <= 32768),
    created_by_principal_id UUID        NOT NULL,
    created_at              TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    expires_at              TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (data_tenant_id, link_id),
    CHECK (expires_at > created_at)
);

CREATE INDEX idx_short_links_tenant_expiry
    ON wyrd.short_links (data_tenant_id, expires_at);

ALTER TABLE wyrd.short_links ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.short_links FORCE ROW LEVEL SECURITY;

CREATE POLICY tenant_isolation ON wyrd.short_links
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());

CREATE POLICY operator_access ON wyrd.short_links TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
