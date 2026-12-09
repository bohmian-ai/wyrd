-- vala.table_expiration_policies: one tenant's stored horizon for one table.
--
-- A tenant administrator writes a row through the server; Forge reads every
-- row through the operator session and removes whole expired time-partition
-- files from the table's live snapshot in the background. A table with no row
-- keeps its declared default, which for most tables is to retain everything.
-- The row exists only for a registered table and disappears with it.

CREATE TABLE vala.table_expiration_policies (
    data_tenant_id uuid    NOT NULL,
    fqn            text    NOT NULL,
    horizon_amount integer NOT NULL CHECK (horizon_amount > 0),
    horizon_unit   text    NOT NULL CHECK (horizon_unit IN ('days', 'months')),
    updated_at     timestamptz NOT NULL DEFAULT statement_timestamp(),
    PRIMARY KEY (data_tenant_id, fqn),
    FOREIGN KEY (data_tenant_id, fqn)
        REFERENCES vala.bifrost_tables (data_tenant_id, fqn) ON DELETE CASCADE
);

ALTER TABLE vala.table_expiration_policies ENABLE ROW LEVEL SECURITY;
ALTER TABLE vala.table_expiration_policies FORCE  ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON vala.table_expiration_policies
    USING      (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON vala.table_expiration_policies TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
