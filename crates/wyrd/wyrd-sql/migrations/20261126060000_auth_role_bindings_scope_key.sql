-- An asset's access list reads its bindings by exact scope, one page in
-- binding-id order, through an index.
--
-- Row-level security keeps a qual whose functions are not leakproof above
-- the tenant policy, and `jsonb` equality is not leakproof, so a `scope`
-- predicate can never become an index condition. `scope_key` is the
-- canonical `jsonb` text of `scope`; matching it with `text` equality, which
-- is leakproof, lets the planner read only the asked-for scopes however many
-- other bindings the tenant holds; `id` orders a page without a sort.
ALTER TABLE wyrd.auth_role_bindings
    ADD COLUMN scope_key TEXT GENERATED ALWAYS AS (scope::text) STORED;

CREATE INDEX auth_role_bindings_by_scope
    ON wyrd.auth_role_bindings (data_tenant_id, scope_key, id);
