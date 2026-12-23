-- Only public identities, binding commitments and approved projections enter
-- this database. Private definitions and upstream responses never enter it.
CREATE TABLE wyrd.protected_verifier_publications (
    data_tenant_id UUID NOT NULL REFERENCES platform.tenants(data_tenant_id),
    verifier_uid UUID NOT NULL,
    verifier_name TEXT NOT NULL,
    verifier_version TEXT NOT NULL,
    binding_digest TEXT NOT NULL,
    enabled BOOLEAN NOT NULL,
    changed_by UUID NOT NULL,
    changed_at TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    PRIMARY KEY (data_tenant_id, verifier_uid),
    UNIQUE (data_tenant_id, verifier_name, verifier_version)
);

CREATE TABLE wyrd.protected_execution_results (
    data_tenant_id UUID NOT NULL REFERENCES platform.tenants(data_tenant_id),
    execution_id UUID NOT NULL,
    private_execution_id UUID NOT NULL,
    verifier_uid UUID NOT NULL,
    subject_uid UUID NOT NULL,
    projection JSONB NOT NULL CHECK (jsonb_typeof(projection) = 'object'),
    created_at TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    PRIMARY KEY (data_tenant_id, execution_id),
    FOREIGN KEY (data_tenant_id, verifier_uid)
        REFERENCES wyrd.protected_verifier_publications(data_tenant_id, verifier_uid),
    FOREIGN KEY (data_tenant_id, subject_uid) REFERENCES wyrd.cards(data_tenant_id, card_uid)
);

ALTER TABLE wyrd.protected_verifier_publications ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.protected_verifier_publications FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.protected_verifier_publications
    USING (data_tenant_id = wyrd.current_tenant()) WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.protected_verifier_publications TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
ALTER TABLE wyrd.protected_execution_results ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.protected_execution_results FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.protected_execution_results
    USING (data_tenant_id = wyrd.current_tenant()) WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.protected_execution_results TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
