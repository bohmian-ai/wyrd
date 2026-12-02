-- Tenant resource policy, its serving snapshot, and resource pricing.
--
-- wyrd.tenant_policies holds one current row per tenant: the effective
-- revision, the tenant-editable resource section, and the operator's
-- separately protected resource rules. Either source changing mints a new
-- revision. Retention lives in the Vala table expiration store and Gateway
-- governance in wyrd.gateway_policies; their writers advance this revision.
--
-- wyrd.tenant_policy_snapshots is the approved one-row-per-tenant scheduling
-- and serving row: the background worker claims due rows and publishes the
-- fixed-slot measurement snapshot under a lease fenced by revision.
--
-- wyrd.usage_pricing_revisions keeps every pricing revision, each pinned to
-- the UTC calendar month it takes effect in, so historical estimates keep
-- their original revision.

-- A UUIDv7: a millisecond Unix timestamp over a random v4 body, with the
-- version nibble raised from 4 to 7.
CREATE FUNCTION wyrd.uuid_v7() RETURNS uuid
LANGUAGE sql VOLATILE AS $$
    SELECT encode(
        set_bit(set_bit(
            overlay(uuid_send(gen_random_uuid())
                placing substring(
                    int8send(floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint)
                    FROM 3)
                FROM 1 FOR 6),
            52, 1), 53, 1),
        'hex')::uuid
$$;

CREATE TABLE wyrd.tenant_policies (
    data_tenant_id     uuid        PRIMARY KEY
        REFERENCES platform.tenants(data_tenant_id) ON DELETE CASCADE,
    revision           uuid        NOT NULL,
    effective_from     timestamptz NOT NULL DEFAULT statement_timestamp(),
    -- TenantResourcePolicyV1 the tenant administers, without retention.
    resources          jsonb       NOT NULL DEFAULT '{}',
    -- TenantResourcePolicyV1 the operator administers; tenants cannot change it.
    operator_resources jsonb       NOT NULL DEFAULT '{}',
    -- The smaller of both sources' member limits; NULL is unlimited.
    member_limit       integer GENERATED ALWAYS AS (
        LEAST((resources->>'member_limit')::integer,
              (operator_resources->>'member_limit')::integer)) STORED,
    -- Whether either source configures a budget, tracking or rejecting.
    has_budget         boolean GENERATED ALWAYS AS (
        jsonb_strip_nulls(resources) ?| ARRAY['bifrost_ingress', 'object_storage']
        OR jsonb_strip_nulls(operator_resources) ?| ARRAY['bifrost_ingress', 'object_storage'])
        STORED
);

ALTER TABLE wyrd.tenant_policies ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.tenant_policies FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.tenant_policies
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.tenant_policies TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- Operator rules change only in an operator session.
CREATE FUNCTION wyrd.tenant_policies_protect_operator() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.operator_resources IS DISTINCT FROM OLD.operator_resources
       AND NOT wyrd.operator_session() THEN
        RAISE EXCEPTION 'operator resource rules require an operator session'
            USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER tenant_policies_protect_operator
    BEFORE UPDATE ON wyrd.tenant_policies
    FOR EACH ROW EXECUTE FUNCTION wyrd.tenant_policies_protect_operator();

CREATE TABLE wyrd.tenant_policy_snapshots (
    data_tenant_id uuid PRIMARY KEY
        REFERENCES platform.tenants(data_tenant_id) ON DELETE CASCADE,
    policy_revision uuid NOT NULL,
    has_budget boolean NOT NULL DEFAULT false,
    next_refresh_at timestamptz NOT NULL DEFAULT statement_timestamp(),
    lease_token uuid,
    lease_expires_at timestamptz,
    refresh_started_at timestamptz,
    refreshed_at timestamptz,
    snapshot jsonb
);

CREATE INDEX tenant_policy_snapshots_due
    ON wyrd.tenant_policy_snapshots (next_refresh_at, data_tenant_id)
    WHERE has_budget;

ALTER TABLE wyrd.tenant_policy_snapshots ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.tenant_policy_snapshots FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.tenant_policy_snapshots
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.tenant_policy_snapshots TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- A committed change to what a replica caches (revision, budget presence or
-- published snapshot) hints the tenant on wyrd_tenant_policy. Claims and
-- lease bookkeeping do not. Identical hints in one transaction coalesce.
CREATE FUNCTION wyrd.tenant_policy_snapshots_notify() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('wyrd_tenant_policy',
        COALESCE(NEW.data_tenant_id, OLD.data_tenant_id)::text);
    RETURN NULL;
END
$$;

CREATE TRIGGER tenant_policy_snapshots_notify_change
    AFTER UPDATE ON wyrd.tenant_policy_snapshots
    FOR EACH ROW
    WHEN (OLD.policy_revision IS DISTINCT FROM NEW.policy_revision
          OR OLD.has_budget IS DISTINCT FROM NEW.has_budget
          OR OLD.snapshot IS DISTINCT FROM NEW.snapshot)
    EXECUTE FUNCTION wyrd.tenant_policy_snapshots_notify();

CREATE TRIGGER tenant_policy_snapshots_notify_delete
    AFTER DELETE ON wyrd.tenant_policy_snapshots
    FOR EACH ROW EXECUTE FUNCTION wyrd.tenant_policy_snapshots_notify();

-- Every tenant is created with its default policy and its one scheduling row
-- in the creating transaction. Tenant inserts run in operator sessions, which
-- operator_access admits.
CREATE FUNCTION wyrd.tenant_policies_create() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    minted uuid := wyrd.uuid_v7();
BEGIN
    INSERT INTO wyrd.tenant_policies (data_tenant_id, revision)
    VALUES (NEW.data_tenant_id, minted);
    INSERT INTO wyrd.tenant_policy_snapshots (data_tenant_id, policy_revision)
    VALUES (NEW.data_tenant_id, minted);
    RETURN NULL;
END
$$;

CREATE TRIGGER tenant_policies_create
    AFTER INSERT ON platform.tenants
    FOR EACH ROW EXECUTE FUNCTION wyrd.tenant_policies_create();

WITH minted AS (
    INSERT INTO wyrd.tenant_policies (data_tenant_id, revision)
    SELECT data_tenant_id, wyrd.uuid_v7() FROM platform.tenants
    RETURNING data_tenant_id, revision
)
INSERT INTO wyrd.tenant_policy_snapshots (data_tenant_id, policy_revision)
SELECT data_tenant_id, revision FROM minted;

-- A new member is refused once the tenant holds its member limit of
-- non-deleted Users. The policy row lock serializes concurrent creations, and
-- the count runs after it in its own statement, so it sees every committed
-- member.
CREATE FUNCTION wyrd.auth_users_member_limit() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    member_cap integer;
BEGIN
    IF NEW.status = 'deleted' THEN
        RETURN NEW;
    END IF;
    SELECT p.member_limit INTO member_cap
      FROM wyrd.tenant_policies p
     WHERE p.data_tenant_id = NEW.data_tenant_id
       FOR UPDATE;
    IF member_cap IS NOT NULL AND (
        SELECT count(*) FROM wyrd.auth_users u
         WHERE u.data_tenant_id = NEW.data_tenant_id AND u.status <> 'deleted'
    ) >= member_cap THEN
        RAISE EXCEPTION 'the tenant holds its member limit of %', member_cap
            USING ERRCODE = 'check_violation', CONSTRAINT = 'auth_users_member_limit';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER auth_users_member_limit
    BEFORE INSERT ON wyrd.auth_users
    FOR EACH ROW EXECUTE FUNCTION wyrd.auth_users_member_limit();

CREATE TABLE wyrd.usage_pricing_revisions (
    data_tenant_id uuid        NOT NULL
        REFERENCES platform.tenants(data_tenant_id) ON DELETE CASCADE,
    revision       uuid        PRIMARY KEY,
    -- Start of the UTC calendar month the revision applies from.
    effective_from timestamptz NOT NULL,
    -- UsagePricingDocument.
    document       jsonb       NOT NULL,
    UNIQUE (data_tenant_id, effective_from)
);

ALTER TABLE wyrd.usage_pricing_revisions ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.usage_pricing_revisions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.usage_pricing_revisions
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.usage_pricing_revisions TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- Tenants read their pricing; only an operator session writes it. A tenant
-- deletion's foreign-key cascade runs one trigger level down and passes.
CREATE FUNCTION wyrd.usage_pricing_revisions_protect() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NOT wyrd.operator_session() AND pg_trigger_depth() < 2 THEN
        RAISE EXCEPTION 'usage pricing requires an operator session'
            USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN NULL;
END
$$;

CREATE TRIGGER usage_pricing_revisions_protect
    BEFORE INSERT OR UPDATE OR DELETE ON wyrd.usage_pricing_revisions
    FOR EACH STATEMENT EXECUTE FUNCTION wyrd.usage_pricing_revisions_protect();

-- Per-server real-time Bifrost ingress byte totals for the current UTC day
-- and UTC month. Each wyrd-server pod upserts its own server_id row from its
-- in-memory Scribe counter every 5-10s and deletes expired periods, matching
-- wyrd.gateway_usage_spend.
CREATE TABLE wyrd.tenant_ingress_budget_usage (
    data_tenant_id uuid        NOT NULL
        REFERENCES platform.tenants(data_tenant_id) ON DELETE CASCADE,
    period_kind    text        NOT NULL
        CHECK (period_kind IN ('calendar_day_utc', 'calendar_month_utc')),
    period_start   timestamptz NOT NULL,
    server_id      uuid        NOT NULL,
    bytes          bigint      NOT NULL CHECK (bytes >= 0),
    updated_at     timestamptz NOT NULL DEFAULT statement_timestamp(),
    PRIMARY KEY (data_tenant_id, period_kind, period_start, server_id)
);

ALTER TABLE wyrd.tenant_ingress_budget_usage ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.tenant_ingress_budget_usage FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.tenant_ingress_budget_usage
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.tenant_ingress_budget_usage TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- Reconciled current physical storage summary per tenant. The hourly storage
-- reconciler is its sole writer; GET /v1/usage and object_storage budgets read
-- it in O(1) without scanning bifrost.storage.objects.
CREATE TABLE wyrd.tenant_storage_summary (
    data_tenant_id     uuid        PRIMARY KEY
        REFERENCES platform.tenants(data_tenant_id) ON DELETE CASCADE,
    standalone_bytes   bigint      NOT NULL CHECK (standalone_bytes >= 0),
    bifrost_bytes      bigint      NOT NULL CHECK (bifrost_bytes >= 0),
    stored_bytes       bigint      NOT NULL CHECK (stored_bytes >= 0),
    measured_at        timestamptz NOT NULL,
    reconciled_through timestamptz NOT NULL
);

ALTER TABLE wyrd.tenant_storage_summary ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.tenant_storage_summary FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.tenant_storage_summary
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.tenant_storage_summary TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
