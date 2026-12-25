-- One tenant's state from the release before versioned bindings, all of it
-- supported by the upgrade. `:tenant` stands for the quoted tenant UUID.
-- The first binding's HTTP body, a manual one, carries the author's own data
-- shaped like a retired reference. The authority of each execution is the text
-- that release's server stores.
INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                        status, sub_principal_id, act_principal_id)
SELECT card::uuid, :tenant, kind, name, version, spec::jsonb, 'h', status, card::uuid, card::uuid
  FROM (VALUES
    ('00000000-0000-7000-8000-000000000001', 'Verifier', 'drift', '1.0.0', '{}', 'active'),
    ('00000000-0000-7000-8000-000000000002', 'Agent', 'support', '1.0.0',
     '{"prompt":{"kind":"Prompt","name":"support","version":"1.0.0"},"execution_route":{"kind":"native"},"verified_by":[{"verifier":{"kind":"Verifier","name":"drift","version":"1.0.0"},"runs_on":{"kind":"schedule","cron":"0 2 * * *"},"on_failure":[{"kind":"http","method":"post","url":"https://hooks.example","body":{"event":{"kind":"Audit","name":"event","version":"1.0.0"},"verified_by":[{"runs_on":{"kind":"Trigger"},"on_failure":[{"kind":"notify"}]}]}}]}]}', 'active'),
    ('00000000-0000-7000-8000-000000000003', 'Agent', 'support', '2.0.0',
     '{"prompt":{"kind":"Prompt","name":"support","version":"1.0.0"},"execution_route":{"kind":"native"},"verified_by":[{"verifier":{"kind":"Verifier","name":"drift","version":"1.0.0"},"runs_on":{"kind":"schedule","cron":"0 3 * * *"}}]}', 'active'),
    ('00000000-0000-7000-8000-000000000004', 'Operator', 'pager', '1.0.0', '{}', 'deleted')
  ) AS v(card, kind, name, version, spec, status);
INSERT INTO wyrd.verification_bindings (binding_id, data_tenant_id, owner_card_uid,
    owner_card_kind, subject_occurrence_key, card_uid, verifier_card_uid, trigger_digest,
    operators, activation, schedule_cron, next_run_at)
VALUES ('00000000-0000-7000-8000-000000000011', :tenant,
        '00000000-0000-7000-8000-000000000002', 'Agent', '$owner',
        '00000000-0000-7000-8000-000000000002', '00000000-0000-7000-8000-000000000001',
        'sha256:a', '[{"digest":"sha256:hook"}]', 'schedule', '0 2 * * *', '2030-01-01Z'),
       ('00000000-0000-7000-8000-000000000012', :tenant,
        '00000000-0000-7000-8000-000000000003', 'Agent', '$owner',
        '00000000-0000-7000-8000-000000000003', '00000000-0000-7000-8000-000000000001',
        'sha256:b', '[]', 'schedule', '0 3 * * *', '2030-01-01Z');
INSERT INTO wyrd.verifier_executions (execution_id, data_tenant_id, verifier_card_uid,
    verifier_version, card_uid, origin, owner_card_uid, binding_id, trigger_digest, operators,
    window_start, window_end, sub_principal_id, act_principal_id, authority, status,
    max_attempts, next_attempt_at, settled_at, result_id, created_at, updated_at)
SELECT id::uuid, :tenant, '00000000-0000-7000-8000-000000000001', '1.0.0',
       '00000000-0000-7000-8000-000000000002', 'schedule',
       '00000000-0000-7000-8000-000000000002', '00000000-0000-7000-8000-000000000011',
       'sha256:a', '[{"digest":"sha256:hook"}]', '2026-01-01Z', ends::timestamptz,
       '00000000-0000-7000-8000-000000000051', '00000000-0000-7000-8000-000000000051',
       ('{"principal":{"id":"00000000-0000-7000-8000-000000000051","kind":"user","tenant_id":"' || :tenant
        || '","effective_permissions":{"grants":[{"resource":"verifier","action":"run","scope":{"card":{"family":{"kind":"Verifier","name":"drift"}}}},{"resource":"cards","action":"read","scope":"all"}]},"card_access":{"mode":"any_registered"}},"delegation_chain":[]}')::jsonb,
       status, 5, due::timestamptz, settled::timestamptz,
       result::uuid, now(), now()
  FROM (VALUES
    ('00000000-0000-7000-8000-000000000021', 'pending', '2026-01-02Z', '2030-01-01Z', NULL, NULL),
    ('00000000-0000-7000-8000-000000000022', 'completed', '2026-01-03Z', NULL, '2026-01-03Z',
     '00000000-0000-7000-8000-000000000023')
  ) AS v(id, status, ends, due, settled, result);
INSERT INTO wyrd.operator_dispatches (dispatch_id, data_tenant_id, execution_id, operator_uid,
    status, attempts, failure_context, created_at, updated_at)
VALUES ('00000000-0000-7000-8000-000000000031', :tenant,
        '00000000-0000-7000-8000-000000000022', '00000000-0000-7000-8000-000000000004',
        'delivered', 1, '{}', now(), now());
INSERT INTO wyrd.auth_roles (id, data_tenant_id, name, permissions, builtin) VALUES
    ('00000000-0000-7000-8000-000000000041', :tenant, 'auditor',
     '[{"resource":"cards","action":"read"},{"resource":"executions","action":"read"}]', FALSE),
    ('00000000-0000-7000-8000-000000000042', :tenant, 'viewer',
     '[{"resource":"cards","action":"read"},{"resource":"operators","action":"read"},{"resource":"triggers","action":"read"}]',
     TRUE);
INSERT INTO wyrd.auth_groups (id, data_tenant_id, name)
VALUES ('00000000-0000-7000-8000-000000000043', :tenant, 'auditors');
INSERT INTO wyrd.auth_role_bindings (data_tenant_id, id, role_id, group_id, scope, source)
VALUES (:tenant, '00000000-0000-7000-8000-000000000044',
        '00000000-0000-7000-8000-000000000041', '00000000-0000-7000-8000-000000000043',
        '{"card":{"family":{"kind":"Agent","name":"support"}}}', 'direct');
INSERT INTO wyrd.auth_users (id, data_tenant_id, email, auth_type, status)
VALUES ('00000000-0000-7000-8000-000000000051', :tenant, 'auditor@tenant.example', 'oidc', 'active');
INSERT INTO wyrd.auth_group_memberships (data_tenant_id, group_id, user_id)
VALUES (:tenant, '00000000-0000-7000-8000-000000000043', '00000000-0000-7000-8000-000000000051');
INSERT INTO wyrd.auth_api_keys (id, data_tenant_id, principal_id, user_id, prefix, key_hash,
    sub_principal_id, act_principal_id, name, permission_ceiling, expires_at)
SELECT '00000000-0000-7000-8000-000000000052', :tenant, owner, owner, prefix,
       encode(sha256(convert_to(prefix || '_auditor', 'UTF8')), 'hex'), owner, owner, 'history',
       '["cards:read","executions:read"]',
       statement_timestamp() + interval '1 day'
  FROM (VALUES ('00000000-0000-7000-8000-000000000051'::uuid,
                'wyrd_sk_' || replace(:tenant, '-', '') || '_history')) AS k(owner, prefix);
INSERT INTO wyrd.auth_service_accounts (id, data_tenant_id, principal_kind, name, status,
    sub_principal_id, act_principal_id)
VALUES ('00000000-0000-7000-8000-000000000053', :tenant, 'system', 'verification-results-writer',
        'active', '00000000-0000-7000-8000-000000000053', '00000000-0000-7000-8000-000000000053');
