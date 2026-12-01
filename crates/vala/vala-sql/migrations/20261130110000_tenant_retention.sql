-- Tenant retention: explicit per-table retain rules and the tenant default.
--
-- A vala.table_expiration_policies row is the tenant's exact rule for one
-- table. A row with a NULL horizon explicitly retains every partition and,
-- unlike an absent row, does not inherit the tenant default.
--
-- vala.tenant_expiration_defaults holds at most one default horizon per
-- tenant. It applies to every tenant-owned table without a rule, ahead of the
-- table's declared default and never below its minimum. No row stores no
-- default.

ALTER TABLE vala.table_expiration_policies
    ALTER COLUMN horizon_amount DROP NOT NULL,
    ALTER COLUMN horizon_unit DROP NOT NULL,
    ADD CONSTRAINT table_expiration_policies_horizon_pair
        CHECK ((horizon_amount IS NULL) = (horizon_unit IS NULL));

CREATE TABLE vala.tenant_expiration_defaults (
    data_tenant_id uuid    PRIMARY KEY,
    horizon_amount integer NOT NULL CHECK (horizon_amount > 0),
    horizon_unit   text    NOT NULL CHECK (horizon_unit IN ('days', 'months')),
    updated_at     timestamptz NOT NULL DEFAULT statement_timestamp()
);

ALTER TABLE vala.tenant_expiration_defaults ENABLE ROW LEVEL SECURITY;
ALTER TABLE vala.tenant_expiration_defaults FORCE  ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON vala.tenant_expiration_defaults
    USING      (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON vala.tenant_expiration_defaults TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- The operator's retention ceilings for one tenant: an exact rule per table
-- (a NULL horizon imposes no ceiling on that table, overriding the operator
-- default) and one default ceiling. Each table's effective horizon is the
-- shorter of the tenant's and the operator's, still never below the table's
-- minimum. A rule may name a table the tenant has not registered yet.
-- Tenants read these rows; only an operator session writes them.

CREATE TABLE vala.operator_expiration_rules (
    data_tenant_id uuid    NOT NULL,
    fqn            text    NOT NULL,
    horizon_amount integer CHECK (horizon_amount > 0),
    horizon_unit   text    CHECK (horizon_unit IN ('days', 'months')),
    CHECK ((horizon_amount IS NULL) = (horizon_unit IS NULL)),
    PRIMARY KEY (data_tenant_id, fqn)
);

CREATE TABLE vala.operator_expiration_defaults (
    data_tenant_id uuid    PRIMARY KEY,
    horizon_amount integer NOT NULL CHECK (horizon_amount > 0),
    horizon_unit   text    NOT NULL CHECK (horizon_unit IN ('days', 'months'))
);

ALTER TABLE vala.operator_expiration_rules ENABLE ROW LEVEL SECURITY;
ALTER TABLE vala.operator_expiration_rules FORCE  ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON vala.operator_expiration_rules
    USING      (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON vala.operator_expiration_rules TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

ALTER TABLE vala.operator_expiration_defaults ENABLE ROW LEVEL SECURITY;
ALTER TABLE vala.operator_expiration_defaults FORCE  ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON vala.operator_expiration_defaults
    USING      (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON vala.operator_expiration_defaults TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

CREATE FUNCTION vala.operator_expiration_protect() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NOT wyrd.operator_session() THEN
        RAISE EXCEPTION 'operator retention requires an operator session'
            USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN NULL;
END
$$;

CREATE TRIGGER operator_expiration_rules_protect
    BEFORE INSERT OR UPDATE OR DELETE ON vala.operator_expiration_rules
    FOR EACH STATEMENT EXECUTE FUNCTION vala.operator_expiration_protect();
CREATE TRIGGER operator_expiration_defaults_protect
    BEFORE INSERT OR UPDATE OR DELETE ON vala.operator_expiration_defaults
    FOR EACH STATEMENT EXECUTE FUNCTION vala.operator_expiration_protect();
