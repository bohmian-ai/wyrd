-- Versioned binding declarations: ten Card kinds, inline activations,
-- workspace notification destinations, and separate destination and
-- connection grants.
--
-- This release cannot decode a Trigger, Operator, Audit, Policy or Source
-- Card, a binding that activates or reacts through one, or a grant naming
-- `operators` or `triggers`. It converts none of them: the check below lists
-- every live object that still depends on a retired contract and aborts, so
-- the migration rolls back whole and the running release keeps its state.
-- The constraints that follow keep retired state from appearing later.

-- Whether a stored permission or role operation array names a retired
-- resource, alone or inside a composite.
CREATE FUNCTION wyrd.names_retired_resource(grants JSONB) RETURNS BOOLEAN
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN jsonb_path_exists(
        grants, '$[*].resource.** ? (@ == "operators" || @ == "triggers")');

-- Whether one stored permission scope names a retired Card kind.
CREATE FUNCTION wyrd.scopes_retired_kind(scope JSONB) RETURNS BOOLEAN
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN jsonb_path_exists(
        scope,
        '$.card.*.kind ? (@ == "Trigger" || @ == "Operator" || @ == "Audit" || @ == "Policy" || @ == "Source")');

-- Whether one Card spec references a retired Card kind, activates a binding
-- through anything but an inline schedule, group end or pull request, or
-- reacts through anything but an inline HTTP request or a destination.
CREATE FUNCTION wyrd.spec_uses_retired_contract(spec JSONB) RETURNS BOOLEAN
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN jsonb_path_exists(
            spec,
            '$.** ? (exists(@.name) && exists(@.version)).kind ? (@ == "Trigger" || @ == "Operator" || @ == "Audit" || @ == "Policy" || @ == "Source")')
        OR jsonb_path_exists(
            spec,
            '$.**.verified_by[*].runs_on ? (!(@.kind == "schedule" || @.kind == "group_end" || @.kind == "pull_request"))')
        OR jsonb_path_exists(
            spec,
            '$.**.verified_by[*].on_failure[*] ? (!(@.kind == "http" || @.kind == "destination"))')
        OR jsonb_path_exists(
            spec,
            '$.**.verified_by[*].on_verdict_change[*] ? (!(@.kind == "http" || @.kind == "destination"))');

DO $$
DECLARE
    found_total  BIGINT;
    found_sample TEXT;
BEGIN
    WITH retired(tenant, item) AS (
        SELECT data_tenant_id, format('Card %s/%s@%s is a retired kind', kind, name, version)
          FROM wyrd.cards
         WHERE kind IN ('Trigger', 'Operator', 'Audit', 'Policy', 'Source')
           AND status IN ('active', 'deprecated', 'pending')
        UNION ALL
        SELECT data_tenant_id,
               format('Card %s/%s@%s uses a retired kind, activation or reaction', kind, name, version)
          FROM wyrd.cards
         WHERE kind NOT IN ('Trigger', 'Operator', 'Audit', 'Policy', 'Source')
           AND status IN ('active', 'deprecated', 'pending')
           AND wyrd.spec_uses_retired_contract(spec)
        UNION ALL
        SELECT b.data_tenant_id, format('binding %s has a retired activation or reaction', b.binding_id)
          FROM wyrd.verification_bindings b
          JOIN wyrd.cards c
            ON c.data_tenant_id = b.data_tenant_id AND c.card_uid = b.owner_card_uid
         WHERE c.status IN ('active', 'deprecated', 'pending')
           AND (b.trigger_uid IS NOT NULL
                OR b.activation = 'observations_ready'
                OR jsonb_path_exists(b.operators, '$[*].uid'))
        UNION ALL
        SELECT data_tenant_id, format('role %s grants operators or triggers', name)
          FROM wyrd.auth_roles
         WHERE NOT builtin AND wyrd.names_retired_resource(permissions)
        UNION ALL
        SELECT data_tenant_id, format('role binding %s is scoped to a retired Card kind', id)
          FROM wyrd.auth_role_bindings
         WHERE wyrd.scopes_retired_kind(scope)
        UNION ALL
        SELECT data_tenant_id, format('invitation %s is scoped to a retired Card kind', id)
          FROM wyrd.auth_user_invitations
         WHERE wyrd.scopes_retired_kind(jsonb_path_query_array(assignments, '$[*].scope'))
        UNION ALL
        SELECT data_tenant_id, format('API key %s is limited to a retired grant', id)
          FROM wyrd.auth_api_keys
         WHERE revoked_at IS NULL
           AND (expires_at IS NULL OR expires_at > statement_timestamp())
           AND (wyrd.names_retired_resource(permission_ceiling)
                OR wyrd.scopes_retired_kind(
                       jsonb_path_query_array(permission_ceiling, '$[*].scope')))
        UNION ALL
        SELECT data_tenant_id, format('unfinished execution %s holds a retired grant', execution_id)
          FROM wyrd.verifier_executions
         WHERE status IN ('pending', 'retrying', 'running')
           AND jsonb_path_exists(
                   authority, '$.**.resource.** ? (@ == "operators" || @ == "triggers")')
        UNION ALL
        SELECT data_tenant_id, format('unfinished execution %s reacts through an Operator Card', execution_id)
          FROM wyrd.verifier_executions
         WHERE status IN ('pending', 'retrying', 'running')
           AND jsonb_path_exists(operators, '$[*].uid')
        UNION ALL
        SELECT data_tenant_id, format('unfinished dispatch %s targets an Operator Card', dispatch_id)
          FROM wyrd.operator_dispatches
         WHERE status IN ('pending', 'retrying', 'running') AND operator_uid IS NOT NULL
    ), numbered AS (
        SELECT format('tenant %s: %s', tenant, item) AS line,
               row_number() OVER (ORDER BY tenant, item) AS n,
               count(*) OVER () AS total
          FROM retired
    )
    SELECT max(total), string_agg(line, '; ' ORDER BY n)
      INTO found_total, found_sample
      FROM numbered
     WHERE n <= 20;
    IF found_total > 0 THEN
        RAISE EXCEPTION
            'this release cannot serve % object(s) that depend on retired contracts: %',
            found_total, found_sample
            USING HINT = 'On the running release, redeclare bindings with inline runs_on and http reactions, delete retired Cards, replace operators and triggers grants, and let unfinished executions settle; then migrate again.';
    END IF;
END
$$;

ALTER TABLE wyrd.cards
    ADD CONSTRAINT cards_supported_kind CHECK (
        kind NOT IN ('Trigger', 'Operator', 'Audit', 'Policy', 'Source')
        OR status NOT IN ('active', 'deprecated', 'pending')
    );
ALTER TABLE wyrd.verification_bindings
    ADD CONSTRAINT verification_bindings_inline_activation
        CHECK (trigger_uid IS NULL) NOT VALID;
ALTER TABLE wyrd.auth_role_bindings
    ADD CONSTRAINT auth_role_bindings_supported_scope
        CHECK (NOT wyrd.scopes_retired_kind(scope));

-- ---------------------------------------------------------------------------
-- Built-in roles
-- ---------------------------------------------------------------------------
-- Built-in roles are server-defined, so their new contents ship with the
-- release that defines them. Tenant-defined roles are never rewritten.
WITH changed AS (
    UPDATE wyrd.auth_roles r
       SET permissions = (
               SELECT COALESCE(jsonb_agg(kept.operation ORDER BY kept.n), '[]'::jsonb)
                 FROM jsonb_array_elements(r.permissions) WITH ORDINALITY AS kept(operation, n)
                WHERE kept.operation ->> 'resource' NOT IN ('operators', 'triggers')
           )
           || '[{"resource": "destinations", "action": "read"},
                {"resource": "connections", "action": "read"}]'::jsonb
           || CASE WHEN name IN ('workload', 'editor')
                   THEN '[{"resource": "destinations", "action": "invoke"}]'::jsonb
                   ELSE '[]'::jsonb END
           || CASE WHEN name = 'editor'
                   THEN '[{"resource": "connections", "action": "use"}]'::jsonb
                   ELSE '[]'::jsonb END
     WHERE builtin AND name IN ('viewer', 'workload', 'editor')
    RETURNING r.data_tenant_id
)
UPDATE wyrd.auth_authorization_revisions v
   SET revision = v.revision + 1, updated_at = statement_timestamp()
 WHERE v.data_tenant_id IN (SELECT data_tenant_id FROM changed);

ALTER TABLE wyrd.auth_roles
    ADD CONSTRAINT auth_roles_supported_operations
        CHECK (NOT wyrd.names_retired_resource(permissions));

-- ---------------------------------------------------------------------------
-- Notification destinations
-- ---------------------------------------------------------------------------
-- One named workspace destination: its connection by name, non-secret routing
-- and default message, stored as the notification channel delivery sends.
-- `revision` advances on every change and is the provenance a dispatch keeps.
-- The credential stays on the connection, never here.
CREATE TABLE wyrd.destinations (
    data_tenant_id    UUID        NOT NULL REFERENCES platform.tenants(data_tenant_id),
    destination_id    UUID        NOT NULL,
    name              TEXT        NOT NULL,
    provider          TEXT        NOT NULL CHECK (provider IN ('slack', 'pager_duty')),
    connection_name   TEXT        NOT NULL,
    channel           JSONB       NOT NULL,
    status            TEXT        NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'disabled')),
    revision          BIGINT      NOT NULL DEFAULT 1 CHECK (revision > 0),
    sub_principal_id  UUID        NOT NULL,
    act_principal_id  UUID        NOT NULL,
    updated_by        UUID        NOT NULL,
    created_at        TIMESTAMPTZ NOT NULL,
    updated_at        TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (data_tenant_id, destination_id),
    UNIQUE (data_tenant_id, name),
    FOREIGN KEY (data_tenant_id, provider, connection_name)
        REFERENCES wyrd.operator_connections(data_tenant_id, provider, name),
    CHECK (channel ->> 'kind' = provider AND channel ->> 'connection' = connection_name)
);

ALTER TABLE wyrd.destinations ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.destinations FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.destinations
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.destinations TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- The destinations one projected binding reacts through, by the digest of the
-- authored reaction, with its message override. The restricting foreign key
-- is what refuses removal of a referenced destination.
CREATE TABLE wyrd.verification_binding_destinations (
    data_tenant_id   UUID NOT NULL REFERENCES platform.tenants(data_tenant_id),
    binding_id       UUID NOT NULL,
    reaction_digest  TEXT NOT NULL,
    destination_id   UUID NOT NULL,
    message          TEXT,
    PRIMARY KEY (data_tenant_id, binding_id, reaction_digest),
    FOREIGN KEY (data_tenant_id, binding_id)
        REFERENCES wyrd.verification_bindings(data_tenant_id, binding_id) ON DELETE CASCADE,
    FOREIGN KEY (data_tenant_id, destination_id)
        REFERENCES wyrd.destinations(data_tenant_id, destination_id) ON DELETE RESTRICT
);

CREATE INDEX verification_binding_destinations_by_destination
    ON wyrd.verification_binding_destinations (data_tenant_id, destination_id);

ALTER TABLE wyrd.verification_binding_destinations ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.verification_binding_destinations FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.verification_binding_destinations
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.verification_binding_destinations TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

-- ---------------------------------------------------------------------------
-- Frozen destination dispatches
-- ---------------------------------------------------------------------------
-- A destination dispatch freezes its effective non-secret channel, with any
-- binding message applied, and where that came from. No foreign key: history
-- stays readable after the destination is removed. An HTTP dispatch leaves
-- these empty; its request is immutable in the owning Card version.
ALTER TABLE wyrd.operator_dispatches
    ADD COLUMN channel              JSONB,
    ADD COLUMN destination_id       UUID,
    ADD COLUMN destination_name     TEXT,
    ADD COLUMN destination_revision BIGINT,
    ADD COLUMN message_source       TEXT
        CHECK (message_source IN ('destination', 'binding')),
    ADD CONSTRAINT operator_dispatches_destination_shape CHECK (
        num_nonnulls(channel, destination_id, destination_name,
                     destination_revision, message_source) IN (0, 5)
    ),
    ADD CONSTRAINT operator_dispatches_inline_reaction
        CHECK (operator_uid IS NULL OR status IN ('delivered', 'failed'));
