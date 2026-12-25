-- Subscription changes a workspace asked a billing authority to charge for.
--
-- A row is reserved, with the quoted terms pinned, before the authority is
-- called, and settled once from the authority's canonical answer. A confirmed
-- row is the paid term: its price, allowance, cycle anchor (starts_at) and end.
-- No provider credentials, payment details or raw provider events are stored.
CREATE TABLE wyrd.subscription_operations (
    data_tenant_id       uuid        NOT NULL
        REFERENCES platform.tenants(data_tenant_id) ON DELETE CASCADE,
    operation_id         uuid        NOT NULL,
    -- Identity of the client request that reserved the operation.
    request_id           uuid        NOT NULL,
    created_by_principal_id uuid     NOT NULL,
    -- Policy revision and catalog revision the terms were quoted at.
    expected_revision    uuid        NOT NULL,
    catalog_revision     text        NOT NULL,
    -- The quoted SubscriptionPlan.
    plan                 jsonb       NOT NULL,
    state                text        NOT NULL DEFAULT 'pending'
        CHECK (state IN ('pending', 'confirmed', 'declined')),
    created_at           timestamptz NOT NULL DEFAULT statement_timestamp(),
    -- The authority's name for the operation and the version that settled it.
    provider_reference   text,
    confirmation_version bigint,
    settled_at           timestamptz,
    -- The confirmed term, half open.
    starts_at            timestamptz,
    ends_at              timestamptz,
    PRIMARY KEY (data_tenant_id, operation_id),
    UNIQUE (data_tenant_id, request_id),
    CHECK ((state = 'pending') = (settled_at IS NULL)),
    CHECK ((state = 'pending') = (provider_reference IS NULL)),
    CHECK ((state = 'pending') = (confirmation_version IS NULL)),
    CHECK ((state = 'confirmed') = (starts_at IS NOT NULL AND ends_at IS NOT NULL)),
    CHECK (starts_at < ends_at)
);

-- One change waits at a time.
CREATE UNIQUE INDEX subscription_operations_pending
    ON wyrd.subscription_operations (data_tenant_id) WHERE state = 'pending';
-- The workspace's latest paid term.
CREATE INDEX subscription_operations_terms
    ON wyrd.subscription_operations (data_tenant_id, starts_at DESC) WHERE state = 'confirmed';

ALTER TABLE wyrd.subscription_operations ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.subscription_operations FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.subscription_operations
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.subscription_operations TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- A workspace can reserve a change but never settle one, and no session can
-- rewrite the quoted terms or settle an operation twice.
CREATE FUNCTION wyrd.subscription_operations_protect() RETURNS trigger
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
           NEW.expected_revision, NEW.catalog_revision, NEW.plan, NEW.created_at)
          IS DISTINCT FROM
          (OLD.data_tenant_id, OLD.operation_id, OLD.request_id, OLD.created_by_principal_id,
           OLD.expected_revision, OLD.catalog_revision, OLD.plan, OLD.created_at) THEN
        RAISE EXCEPTION 'a subscription operation settles once, on the terms it reserved'
            USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER subscription_operations_protect
    BEFORE INSERT OR UPDATE OR DELETE ON wyrd.subscription_operations
    FOR EACH ROW EXECUTE FUNCTION wyrd.subscription_operations_protect();
