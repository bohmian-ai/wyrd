-- First-owner invitations.
--
-- An operator reserves a workspace key and invites its first administrator.
-- The workspace is fully initialized but stays `provisioning`; the invitation
-- is an ordinary `wyrd.auth_user_invitations` row naming the creation attempt
-- the workspace is reserved for. Consuming that invitation creates the
-- administrator and activates the workspace in one transaction.

-- The attempt now creating the workspace, renewed by every claim of its key.
-- Initializing, reserving, promoting and failing the workspace all name it, so
-- an attempt that stalled past the reclaim window changes nothing once another
-- took over. NULL for a workspace claimed before attempts were recorded.
ALTER TABLE platform.tenants
    ADD COLUMN creation_attempt_id UUID;

-- The creation attempt a pending or accepted reservation belongs to. NULL for
-- a workspace created headlessly or by public signup, and until a
-- reservation's initialization finishes.
ALTER TABLE platform.tenants
    ADD COLUMN owner_attempt_id UUID UNIQUE;

-- The creation attempt an invitation enrolls the first administrator for.
-- Its issuer is then a platform principal, not one of the tenant's own.
ALTER TABLE wyrd.auth_user_invitations
    ADD COLUMN owner_attempt_id UUID;

-- One invitation per attempt: a replacement rewrites its code in place. The
-- platform directory reads a page's pending invitations through it.
CREATE UNIQUE INDEX auth_user_invitations_owner_attempt
    ON wyrd.auth_user_invitations (data_tenant_id, owner_attempt_id)
    WHERE owner_attempt_id IS NOT NULL;

-- Whether `p_attempt` still owns the creation of the current tenant, holding
-- the workspace for it until the calling tenant transaction ends.
--
-- A tenant session never reads the directory, so this narrow operator-session
-- function answers for the one question. The shared row lock makes a claim that
-- would take the workspace over wait for the writes this transaction makes.
CREATE FUNCTION platform.hold_creation_attempt(p_attempt uuid)
RETURNS boolean
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = pg_catalog, platform
AS $$
DECLARE
    prior text := coalesce(current_setting('app.operator', true), '');
    held boolean;
BEGIN
    PERFORM set_config('app.operator', 'on', true);
    PERFORM 1 FROM platform.tenants t
      WHERE t.data_tenant_id = wyrd.current_tenant()
        AND t.creation_attempt_id = p_attempt
        AND t.status = 'provisioning'
        FOR SHARE;
    held := FOUND;
    PERFORM set_config('app.operator', prior, true);
    RETURN held;
END;
$$;

-- Activate the current tenant's reservation for `p_attempt`, once, inside the
-- transaction that consumed its first-owner invitation.
--
-- A tenant session never writes the directory, so this narrow operator-session
-- function answers for the one transition: only the tenant the transaction is
-- bound to, only while it is still reserved for that attempt, only when the
-- attempt's invitation is consumed and unrevoked, and only while the platform
-- principal that issued it is active and still holds `tenants:write`.
CREATE FUNCTION platform.activate_reserved_tenant(p_attempt uuid)
RETURNS boolean
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = pg_catalog, platform
AS $$
DECLARE
    prior text := coalesce(current_setting('app.operator', true), '');
    tenant uuid := wyrd.current_tenant();
    activated boolean;
BEGIN
    PERFORM set_config('app.operator', 'on', true);
    UPDATE platform.tenants t
       SET status = 'active', updated_at = statement_timestamp()
     WHERE t.data_tenant_id = tenant
       AND t.owner_attempt_id = p_attempt
       AND t.status = 'provisioning'
       AND t.deleted_at IS NULL
       AND EXISTS (
           SELECT 1
             FROM wyrd.auth_user_invitations i
             JOIN platform.principals p ON p.id = i.issuer_principal_id
             JOIN platform.principal_grants g ON g.principal_id = p.id
            WHERE i.data_tenant_id = tenant
              AND i.owner_attempt_id = p_attempt
              AND i.consumed_at IS NOT NULL
              AND i.revoked_at IS NULL
              AND p.status = 'active'
              AND g.permissions
                  @> '[{"resource": "tenants", "action": "write", "scope": "all"}]'::jsonb
       );
    activated := FOUND;
    PERFORM set_config('app.operator', prior, true);
    RETURN activated;
END;
$$;
