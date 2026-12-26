-- Monthly subscription cycles: what each one was sold at, what was used in it,
-- and how it was billed.
--
-- The first paid cycle starts when payment is confirmed and anchors every
-- renewal; an upgrade adds a segment to the running cycle. Workspaces read
-- their cycles and only an operator session writes them. No provider
-- credentials, payment details, raw provider events or usage records are
-- stored: `usage` holds one byte total per segment, measured from Bifrost.
CREATE TABLE wyrd.subscription_cycles (
    data_tenant_id uuid        NOT NULL
        REFERENCES platform.tenants(data_tenant_id) ON DELETE CASCADE,
    -- The cycle, half open.
    starts_at      timestamptz NOT NULL,
    ends_at        timestamptz NOT NULL,
    -- UTC day and time every renewal keeps, clamped to short months.
    anchor_at      timestamptz NOT NULL,
    -- CycleSegment array: the terms from each grant boundary on.
    segments       jsonb       NOT NULL,
    -- CycleUsage; NULL until measured for these segments.
    usage          jsonb,
    -- ScheduledChange that replaces the plan at ends_at.
    scheduled      jsonb,
    -- CycleInvoice closing this cycle; its lines never change once issued.
    invoice        jsonb,
    -- CycleCredit array and CycleUndercharge: corrections found since.
    credits        jsonb       NOT NULL DEFAULT '[]',
    undercharge    jsonb,
    -- When the background pass next looks at the cycle; NULL once it is closed.
    due_at         timestamptz,
    PRIMARY KEY (data_tenant_id, starts_at),
    CHECK (starts_at < ends_at),
    CHECK (jsonb_array_length(segments) > 0)
);

-- The background pass walks workspaces that still have an open cycle.
CREATE INDEX subscription_cycles_open
    ON wyrd.subscription_cycles (data_tenant_id, due_at) WHERE due_at IS NOT NULL;

ALTER TABLE wyrd.subscription_cycles ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.subscription_cycles FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.subscription_cycles
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.subscription_cycles TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- A workspace reads its cycles; only an operator session writes them. A tenant
-- deletion's foreign-key cascade runs one trigger level down and passes.
CREATE FUNCTION wyrd.subscription_cycles_protect() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF pg_trigger_depth() = 1 AND NOT wyrd.operator_session() THEN
        RAISE EXCEPTION 'subscription cycles require an operator session'
            USING ERRCODE = 'insufficient_privilege';
    END IF;
    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER subscription_cycles_protect
    BEFORE INSERT OR UPDATE OR DELETE ON wyrd.subscription_cycles
    FOR EACH ROW EXECUTE FUNCTION wyrd.subscription_cycles_protect();

-- SubscriptionQuote: what the change costs and grants, and when it was priced.
-- NULL only on changes reserved before upgrades existed, which start a plan.
ALTER TABLE wyrd.subscription_operations ADD COLUMN quote jsonb;

CREATE OR REPLACE FUNCTION wyrd.subscription_operations_protect() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        IF NEW.state <> 'pending' THEN
            RAISE EXCEPTION 'a subscription operation is reserved before it settles'
                USING ERRCODE = 'insufficient_privilege';
        END IF;
        RETURN NEW;
    END IF;
    IF NOT wyrd.operator_session() THEN
        RAISE EXCEPTION 'settling a subscription operation requires an operator session'
            USING ERRCODE = 'insufficient_privilege';
    END IF;
    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    IF OLD.state <> 'pending'
       OR (NEW.data_tenant_id, NEW.operation_id, NEW.request_id, NEW.created_by_principal_id,
           NEW.expected_revision, NEW.catalog_revision, NEW.plan, NEW.quote, NEW.created_at)
          IS DISTINCT FROM
          (OLD.data_tenant_id, OLD.operation_id, OLD.request_id, OLD.created_by_principal_id,
           OLD.expected_revision, OLD.catalog_revision, OLD.plan, OLD.quote, OLD.created_at) THEN
        RAISE EXCEPTION 'a subscription operation settles once, on the terms it reserved'
            USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN NEW;
END
$$;

-- Terms already paid for become their workspace's first cycle.
INSERT INTO wyrd.subscription_cycles
       (data_tenant_id, starts_at, ends_at, anchor_at, segments, due_at)
SELECT DISTINCT ON (data_tenant_id)
       data_tenant_id, starts_at, ends_at, starts_at,
       jsonb_build_array(jsonb_build_object(
           'operation_id', operation_id,
           'effective_at', starts_at,
           'plan', plan,
           'base_amount', plan #> '{pricing,base_fee}',
           'added_bytes', plan #> '{pricing,bifrost_ingress,included_bytes}',
           'tax', NULL)),
       statement_timestamp()
  FROM wyrd.subscription_operations
 WHERE state = 'confirmed'
 ORDER BY data_tenant_id, starts_at DESC;
