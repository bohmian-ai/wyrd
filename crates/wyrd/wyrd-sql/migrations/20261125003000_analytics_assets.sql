-- Saved analytics: tenant-owned queries, charts and dashboards with immutable
-- numbered revisions. Definitions hold SQL, typed parameter declarations,
-- visualization settings and layout; never results or credentials.
--
-- The tenant owns an asset's lifetime. `created_by` is provenance and never
-- changes; `maintainer` is the account currently maintaining a library asset
-- and is reassignable by tenant asset management. Neither references the
-- account tables, so deactivating or deleting an account neither deletes nor
-- publishes its assets. Explicit sharing is ordinary role bindings at the
-- asset's `{"analytics": "<id>"}` scope.
CREATE TABLE wyrd.analytics_assets (
    data_tenant_id      UUID        NOT NULL REFERENCES platform.tenants(data_tenant_id),
    id                  UUID        NOT NULL,
    kind                TEXT        NOT NULL CHECK (kind IN ('query', 'chart', 'dashboard')),
    current_revision    INTEGER     NOT NULL CHECK (current_revision >= 1),
    -- Service family an associated asset follows for definition authority.
    service_family      TEXT,
    provenance          JSONB,
    created_by          UUID        NOT NULL,
    maintainer          UUID        NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    archived_at         TIMESTAMPTZ,
    PRIMARY KEY (data_tenant_id, id)
);

CREATE INDEX analytics_assets_by_service_family
    ON wyrd.analytics_assets (data_tenant_id, service_family)
    WHERE service_family IS NOT NULL;

ALTER TABLE wyrd.analytics_assets ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.analytics_assets FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.analytics_assets
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.analytics_assets TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- One immutable revision. A save inserts revision current + 1 only when the
-- editor's base is still current; the primary key refuses a racing duplicate.
CREATE TABLE wyrd.analytics_asset_revisions (
    data_tenant_id      UUID        NOT NULL REFERENCES platform.tenants(data_tenant_id),
    asset_id            UUID        NOT NULL,
    revision            INTEGER     NOT NULL CHECK (revision >= 1),
    title               TEXT        NOT NULL,
    description         TEXT,
    definition          JSONB       NOT NULL,
    created_by          UUID        NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    PRIMARY KEY (data_tenant_id, asset_id, revision),
    FOREIGN KEY (data_tenant_id, asset_id)
        REFERENCES wyrd.analytics_assets(data_tenant_id, id) ON DELETE CASCADE
);

ALTER TABLE wyrd.analytics_asset_revisions ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.analytics_asset_revisions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.analytics_asset_revisions
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.analytics_asset_revisions TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- Exact pinned references from one revision to another asset's revision.
-- A referenced revision cannot be removed while any revision pins it.
CREATE TABLE wyrd.analytics_asset_references (
    data_tenant_id      UUID        NOT NULL REFERENCES platform.tenants(data_tenant_id),
    asset_id            UUID        NOT NULL,
    revision            INTEGER     NOT NULL,
    target_id           UUID        NOT NULL,
    target_revision     INTEGER     NOT NULL,
    PRIMARY KEY (data_tenant_id, asset_id, revision, target_id, target_revision),
    FOREIGN KEY (data_tenant_id, asset_id, revision)
        REFERENCES wyrd.analytics_asset_revisions(data_tenant_id, asset_id, revision)
        ON DELETE CASCADE,
    FOREIGN KEY (data_tenant_id, target_id, target_revision)
        REFERENCES wyrd.analytics_asset_revisions(data_tenant_id, asset_id, revision)
);

CREATE INDEX analytics_asset_references_by_target
    ON wyrd.analytics_asset_references (data_tenant_id, target_id);

ALTER TABLE wyrd.analytics_asset_references ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.analytics_asset_references FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.analytics_asset_references
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.analytics_asset_references TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
