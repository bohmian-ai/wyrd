-- A bound check is an ordinary requirement at runtime. Scheduled admission
-- must also wait for any fitted baseline belonging to its check ID.
CREATE OR REPLACE FUNCTION wyrd.verifier_readiness(p_verifier_uid UUID) RETURNS TEXT
LANGUAGE sql STABLE AS $$
    SELECT CASE
        WHEN v.card_uid IS NULL
          OR v.kind <> 'Verifier'
          OR v.status NOT IN ('active', 'deprecated')
          OR v.spec ? 'implementation'
            THEN 'verifier_unavailable'
        WHEN EXISTS (
            SELECT 1 FROM (
                SELECT r FROM jsonb_array_elements(COALESCE(v.spec -> 'requirements', '[]'::jsonb)) AS r
                UNION ALL
                SELECT r FROM jsonb_array_elements(COALESCE(v.spec #> '{requirement_bindings,checks}', '[]'::jsonb)) AS r
                UNION ALL
                SELECT r FROM jsonb_array_elements(COALESCE(v.spec -> 'steps', '[]'::jsonb)) AS s,
                    jsonb_array_elements(COALESCE(s -> 'requirements', '[]'::jsonb)) AS r
                UNION ALL
                SELECT r FROM jsonb_array_elements(COALESCE(v.spec -> 'steps', '[]'::jsonb)) AS s,
                    jsonb_array_elements(COALESCE(s #> '{requirement_bindings,checks}', '[]'::jsonb)) AS r
            ) AS requirement(r)
            WHERE requirement.r #>> '{check,kind}' = 'drift'
              AND requirement.r #>> '{check,method}' IN ('Psi', 'Spc')
              AND NOT EXISTS (
                  SELECT 1 FROM wyrd.drift_baselines b
                   WHERE b.verifier_uid = v.card_uid
                     AND b.requirement_id = requirement.r ->> 'id'
                     AND b.state = 'ready'))
            THEN 'baseline_not_ready'
        ELSE 'ready'
    END
    FROM (SELECT 1) AS probe
    LEFT JOIN wyrd.cards v ON v.card_uid = p_verifier_uid
$$;
