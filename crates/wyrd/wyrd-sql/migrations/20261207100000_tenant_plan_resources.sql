-- Plan default allowances, kept apart from the operator's explicit overrides
-- and the tenant's own rules.
--
-- An operator value replaces the plan default for the same limit and stays
-- until it is removed, whatever plan the tenant moves to; removing it brings
-- the current plan default back. The tenant's rules apply beside both.

ALTER TABLE wyrd.tenant_policies
    -- TenantResourcePolicyV1 the tenant's plan grants; tenants cannot change it.
    ADD COLUMN plan_resources jsonb NOT NULL DEFAULT '{}';

-- A generated column's expression is fixed, so both are defined again.
ALTER TABLE wyrd.tenant_policies
    DROP COLUMN member_limit,
    DROP COLUMN has_budget;

ALTER TABLE wyrd.tenant_policies
    -- The smaller of the tenant's limit and the operator's, or the plan's
    -- where the operator sets none; NULL is unlimited.
    ADD COLUMN member_limit integer GENERATED ALWAYS AS (
        LEAST((resources->>'member_limit')::integer,
              COALESCE((operator_resources->>'member_limit')::integer,
                       (plan_resources->>'member_limit')::integer))) STORED,
    -- Whether any source configures a budget, tracking or rejecting.
    ADD COLUMN has_budget boolean GENERATED ALWAYS AS (
        jsonb_strip_nulls(resources) ?| ARRAY['bifrost_ingress', 'object_storage']
        OR jsonb_strip_nulls(operator_resources) ?| ARRAY['bifrost_ingress', 'object_storage']
        OR jsonb_strip_nulls(plan_resources) ?| ARRAY['bifrost_ingress', 'object_storage'])
        STORED;

-- Operator rules and plan defaults change only in an operator session.
CREATE OR REPLACE FUNCTION wyrd.tenant_policies_protect_operator() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF (NEW.operator_resources IS DISTINCT FROM OLD.operator_resources
        OR NEW.plan_resources IS DISTINCT FROM OLD.plan_resources)
       AND NOT wyrd.operator_session() THEN
        RAISE EXCEPTION 'operator resource rules and plan defaults require an operator session'
            USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN NEW;
END
$$;
