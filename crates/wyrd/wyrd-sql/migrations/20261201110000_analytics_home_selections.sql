-- Personal Home selection: the one ordinary saved dashboard a principal shows
-- on Home in a tenant. No row means Home shows its built-in starters. The
-- dashboard's definition, layout and revisions stay in the saved analytics
-- tables; this row only points at it. Hard deletion of the dashboard clears
-- the pointer; archiving does not. `principal_id` follows analytics ownership
-- practice and references no account table.
CREATE TABLE wyrd.analytics_home_selections (
    data_tenant_id UUID NOT NULL REFERENCES platform.tenants(data_tenant_id),
    principal_id   UUID NOT NULL,
    dashboard_id   UUID NOT NULL,
    PRIMARY KEY (data_tenant_id, principal_id),
    FOREIGN KEY (data_tenant_id, dashboard_id)
        REFERENCES wyrd.analytics_assets(data_tenant_id, id)
        ON DELETE CASCADE
);

ALTER TABLE wyrd.analytics_home_selections ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.analytics_home_selections FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.analytics_home_selections
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.analytics_home_selections TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
