-- Browser real-user monitoring: tenant applications, cross-batch event
-- receipts, and the private source-artifact index.
--
-- Every table is tenant-owned and FORCE RLS. Event rows themselves live in
-- bifrost.rum.events; these tables hold only coordination state.

-- ---------------------------------------------------------------------------
-- Applications
-- ---------------------------------------------------------------------------
CREATE TABLE wyrd.rum_applications (
    data_tenant_id  UUID        NOT NULL REFERENCES platform.tenants(data_tenant_id),
    name            TEXT        NOT NULL,
    application_id  UUID        NOT NULL,
    -- Service family whose exact versions are this application's releases.
    service_name    TEXT        NOT NULL,
    environments    TEXT[]      NOT NULL CHECK (cardinality(environments) BETWEEN 1 AND 32),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    PRIMARY KEY (data_tenant_id, name),
    UNIQUE (data_tenant_id, application_id)
);

ALTER TABLE wyrd.rum_applications ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.rum_applications FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.rum_applications
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.rum_applications TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- ---------------------------------------------------------------------------
-- Event receipts
--
-- The first batch to present an event id claims it; a retry of that batch
-- re-selects the same claimed events, and a different batch carrying the
-- same event skips it. Receipts older than the dedup window are purged on
-- write, so the table stays bounded by recent traffic.
-- ---------------------------------------------------------------------------
CREATE TABLE wyrd.rum_event_receipts (
    data_tenant_id  UUID        NOT NULL,
    application_id  UUID        NOT NULL,
    event_id        UUID        NOT NULL,
    batch_id        UUID        NOT NULL,
    accepted_at     TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    PRIMARY KEY (data_tenant_id, application_id, event_id),
    FOREIGN KEY (data_tenant_id, application_id)
        REFERENCES wyrd.rum_applications (data_tenant_id, application_id) ON DELETE CASCADE
);

CREATE INDEX rum_event_receipts_accepted_idx
    ON wyrd.rum_event_receipts (data_tenant_id, accepted_at);

ALTER TABLE wyrd.rum_event_receipts ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.rum_event_receipts FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.rum_event_receipts
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.rum_event_receipts TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- ---------------------------------------------------------------------------
-- Source artifacts
--
-- One live map per (application, release, minified path) and per
-- (application, debug id); a replacement upload supersedes the previous
-- row. Deleting an artifact removes its private object and keeps a
-- tombstone (deleted_at, no storage path) so a stack that matched it reads
-- as unavailable rather than unmatched.
-- ---------------------------------------------------------------------------
CREATE TABLE wyrd.rum_source_artifacts (
    data_tenant_id  UUID        NOT NULL,
    application_id  UUID        NOT NULL,
    artifact_id     UUID        NOT NULL,
    release         TEXT        NOT NULL,
    minified_path   TEXT,
    debug_id        UUID,
    storage_path    TEXT,
    size_bytes      BIGINT      NOT NULL CHECK (size_bytes >= 0),
    sha256          TEXT        NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    uploaded_at     TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    deleted_at      TIMESTAMPTZ,
    PRIMARY KEY (data_tenant_id, artifact_id),
    FOREIGN KEY (data_tenant_id, application_id)
        REFERENCES wyrd.rum_applications (data_tenant_id, application_id) ON DELETE CASCADE,
    CHECK (minified_path IS NOT NULL OR debug_id IS NOT NULL),
    CHECK ((deleted_at IS NULL) = (storage_path IS NOT NULL))
);

CREATE UNIQUE INDEX rum_source_artifacts_path_idx
    ON wyrd.rum_source_artifacts (data_tenant_id, application_id, release, minified_path)
    WHERE minified_path IS NOT NULL AND deleted_at IS NULL;
CREATE UNIQUE INDEX rum_source_artifacts_debug_idx
    ON wyrd.rum_source_artifacts (data_tenant_id, application_id, debug_id)
    WHERE debug_id IS NOT NULL AND deleted_at IS NULL;

ALTER TABLE wyrd.rum_source_artifacts ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.rum_source_artifacts FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.rum_source_artifacts
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.rum_source_artifacts TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
