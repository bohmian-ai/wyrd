-- Workspace deletion: an administrator's request, its 30-day recovery, and the
-- staged removal that follows.
--
-- `platform.workspace_deletions` owns this lifecycle alone. Nonpayment keeps
-- its own state and clock and only shares the removal: a row whose origin is
-- 'operator_approval' has no recovery window.

-- 'deleting' fences a workspace from the request until its data is gone. Only
-- its human administrators can still sign in, to recover it.
ALTER TABLE platform.tenants DROP CONSTRAINT tenants_status_check;
ALTER TABLE platform.tenants ADD CONSTRAINT tenants_status_check
    CHECK (status IN ('provisioning','active','suspended','failed','deleting','deleted'));

CREATE TABLE platform.workspace_deletions (
    data_tenant_id     uuid        PRIMARY KEY
        REFERENCES platform.tenants(data_tenant_id) ON DELETE CASCADE,
    -- Advanced by every decision. Decisions are also kept outside the
    -- database, so a restored database can tell which ones it lost.
    revision           bigint      NOT NULL CHECK (revision > 0),
    -- Latest revision known to be kept outside the database.
    journaled_revision bigint      NOT NULL DEFAULT 0,
    origin             text        NOT NULL
        CHECK (origin IN ('workspace_request','operator_approval')),
    state              text        NOT NULL
        CHECK (state IN ('pending','restored','removing','removed')),
    requested_by       uuid        NOT NULL,
    requested_at       timestamptz NOT NULL,
    recover_until      timestamptz,
    restored_by        uuid,
    restored_at        timestamptz,
    -- Administrators already told of this request.
    notified           uuid[]      NOT NULL DEFAULT '{}',
    notified_at        timestamptz,
    -- What last kept removal from starting: 'hold', 'payment', 'subscription'.
    blocked_by         text[]      NOT NULL DEFAULT '{}',
    removing_at        timestamptz,
    -- Set by the first pass that found nothing left in any live store.
    removed_at         timestamptz,
    -- When the last backup holding the data expires; NULL while unknown.
    copies_expire_at   timestamptz,
    -- When the background pass next looks at the row; also its lease.
    next_attempt_at    timestamptz NOT NULL DEFAULT statement_timestamp(),
    CHECK (journaled_revision <= revision),
    CHECK ((origin = 'workspace_request') = (recover_until IS NOT NULL)),
    CHECK ((state = 'restored') = (restored_at IS NOT NULL)),
    CHECK ((state IN ('removing','removed')) = (removing_at IS NOT NULL)),
    CHECK ((state = 'removed') = (removed_at IS NOT NULL))
);

-- The background pass reads only rows with work left.
CREATE INDEX workspace_deletions_open
    ON platform.workspace_deletions (next_attempt_at)
    WHERE state IN ('pending','removing') OR journaled_revision < revision;

-- A hold stops removal from starting. It never stops an administrator from
-- requesting or undoing a deletion.
CREATE TABLE platform.workspace_holds (
    data_tenant_id uuid        NOT NULL
        REFERENCES platform.tenants(data_tenant_id) ON DELETE CASCADE,
    hold_id        uuid        NOT NULL,
    reason         text        NOT NULL CHECK (char_length(reason) BETWEEN 1 AND 500),
    placed_by      uuid        NOT NULL,
    placed_at      timestamptz NOT NULL,
    released_by    uuid,
    released_at    timestamptz,
    PRIMARY KEY (data_tenant_id, hold_id),
    CHECK ((released_by IS NULL) = (released_at IS NULL))
);

-- Holds in force, oldest first.
CREATE INDEX workspace_holds_active
    ON platform.workspace_holds (data_tenant_id, placed_at, hold_id)
    WHERE released_at IS NULL;

ALTER TABLE platform.workspace_deletions ENABLE ROW LEVEL SECURITY;
ALTER TABLE platform.workspace_deletions FORCE ROW LEVEL SECURITY;
CREATE POLICY operator_access ON platform.workspace_deletions TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

ALTER TABLE platform.workspace_holds ENABLE ROW LEVEL SECURITY;
ALTER TABLE platform.workspace_holds FORCE ROW LEVEL SECURITY;
CREATE POLICY operator_access ON platform.workspace_holds TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- A workspace being deleted still resolves by its key, so its administrators
-- can sign in and recover it. Everything else a sign-in or credential could
-- reach is refused by `platform.tenant_admits_credentials`, which stays true
-- for 'active' alone.
CREATE OR REPLACE FUNCTION platform.resolve_tenant_by_slug(p_slug TEXT)
RETURNS uuid
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = pg_catalog, platform
AS $$
DECLARE
    prior text := coalesce(current_setting('app.operator', true), '');
    tenant uuid;
BEGIN
    PERFORM set_config('app.operator', 'on', true);
    SELECT data_tenant_id INTO tenant FROM platform.tenants
    WHERE slug = p_slug
      AND status IN ('active','deleting')
      AND deleted_at IS NULL;
    PERFORM set_config('app.operator', prior, true);
    RETURN tenant;
END;
$$;

-- Whether a workspace is being deleted, asked by the sign-in path of a tenant
-- session that `platform.tenant_admits_credentials` just refused.
CREATE FUNCTION platform.tenant_is_deleting(p_tenant uuid)
RETURNS boolean
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = pg_catalog, platform
AS $$
DECLARE
    prior text := coalesce(current_setting('app.operator', true), '');
    deleting boolean;
BEGIN
    PERFORM set_config('app.operator', 'on', true);
    SELECT EXISTS (
        SELECT 1 FROM platform.tenants
        WHERE data_tenant_id = p_tenant
          AND status = 'deleting'
          AND deleted_at IS NULL
    ) INTO deleting;
    PERFORM set_config('app.operator', prior, true);
    RETURN deleting;
END;
$$;
