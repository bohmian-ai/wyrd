-- Platform administrators read fleet metrics and self-collected server traces
-- under `platform_telemetry:read`. Platform authority is one fixed set, so an
-- administrator granted that set before the permission existed gains it here.
-- A principal holding anything less than the earlier full set is not an
-- administrator and is left unchanged. The migrator connects as operator.
UPDATE platform.principal_grants
   SET permissions = permissions
       || '[{"resource": "platform_telemetry", "action": "read", "scope": "all"}]'::jsonb,
       updated_at = now()
 WHERE permissions @> '[
         {"resource": "tenants", "action": "write", "scope": "all"},
         {"resource": "tenants", "action": "read", "scope": "all"},
         {"resource": "tenants", "action": "suspend", "scope": "all"},
         {"resource": "tenants", "action": "recover", "scope": "all"},
         {"resource": "platform_identity", "action": "read", "scope": "all"},
         {"resource": "platform_identity", "action": "write", "scope": "all"},
         {"resource": "platform_credentials", "action": "read", "scope": "all"},
         {"resource": "platform_credentials", "action": "write", "scope": "all"}
       ]'::jsonb
   AND NOT permissions @> '[{"resource": "platform_telemetry", "action": "read", "scope": "all"}]'::jsonb;
