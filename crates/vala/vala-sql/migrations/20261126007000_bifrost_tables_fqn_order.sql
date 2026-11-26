-- Byte-ordered tenant/FQN index for the schema browser's bounded table pages.
-- A page is one range scan: an FQN prefix as a range, keyset after the last
-- FQN shown, in byte order, which holds under any database collation.

CREATE INDEX bifrost_tables_fqn_bytes_idx
    ON vala.bifrost_tables (data_tenant_id, fqn COLLATE "C");
