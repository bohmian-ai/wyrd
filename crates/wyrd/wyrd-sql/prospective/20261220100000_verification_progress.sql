-- The Verifier execution queue selects each execution's durable progress.
--
-- `wyrd.verifier_executions` becomes `wyrd.verification_queue` in place, so
-- its grants, forced row-level security, indexes, constraints and
-- cancellation trigger are kept. It is installed on an empty queue only:
-- `admission_at` has no default, so a populated one is refused rather than
-- given invented history.
--
-- `accepted_revision` and `accepted_digest` name the exact Bifrost history
-- revision a worker may resume. They hold no payload. `admission_at` is the
-- instant the execution was admitted at, fixed before its input was staged,
-- and only chooses the UTC-day bucket of its Bifrost rows; the deadline stays
-- `created_at` plus the execution timeout. `lifecycle_version` counts the
-- lifecycle changes discovery publishes, `updated_at` is when the current one
-- took effect, and `publication_pending` marks a version not yet published.
ALTER TABLE wyrd.verifier_executions RENAME TO verification_queue;

ALTER TABLE wyrd.verification_queue
    ADD COLUMN accepted_revision BIGINT,
    ADD COLUMN accepted_digest BYTEA,
    ADD COLUMN admission_at TIMESTAMPTZ NOT NULL,
    ADD COLUMN lifecycle_version BIGINT NOT NULL DEFAULT 1,
    ADD COLUMN publication_pending BOOLEAN NOT NULL DEFAULT true,
    ADD CONSTRAINT verification_queue_lifecycle_version CHECK (lifecycle_version > 0),
    ADD CONSTRAINT verification_queue_accepted_shape CHECK (
        (accepted_revision IS NULL) = (accepted_digest IS NULL)
        AND (accepted_revision IS NULL
             OR (accepted_revision >= 0 AND octet_length(accepted_digest) = 32))
    ),
    -- Work a claim can reach, holds or finished has a selected input. A
    -- reservation waiting at `infinity` for its input has none, and neither
    -- has work that ended before activation.
    ADD CONSTRAINT verification_queue_activated CHECK (
        CASE
            WHEN status IN ('pending', 'retrying') AND next_attempt_at = 'infinity'
                THEN accepted_revision IS NULL
            WHEN status IN ('pending', 'retrying', 'running', 'completed')
                 OR lease_token IS NOT NULL
                THEN accepted_revision IS NOT NULL
            ELSE true
        END
    );

-- One tenant's unpublished lifecycle versions, in a stable page order.
CREATE INDEX verification_queue_publication_pending
    ON wyrd.verification_queue (data_tenant_id, execution_id)
    WHERE publication_pending;

-- The one owner of the lifecycle columns. Admission, meaning the row exists
-- with its input selected, and every later change of status advance
-- `lifecycle_version`, mark it for publication and stamp `updated_at`, all in
-- the transaction that makes the change. Progress, renewal, wakes and
-- replayed completions change none of the three, so whoever publishes a
-- version, and however often, reads the same row. No statement can choose a
-- version or move the admission instant. A statement may only clear
-- `publication_pending`, naming the version Scribe acknowledged.
CREATE FUNCTION wyrd.advance_verification_lifecycle() RETURNS trigger
LANGUAGE plpgsql
SECURITY INVOKER
SET search_path = ''
AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        NEW.lifecycle_version := 1;
        -- A reservation is not admitted until its input is selected.
        NEW.publication_pending := NEW.accepted_revision IS NOT NULL
                                   OR NEW.status NOT IN ('pending', 'retrying');
        RETURN NEW;
    END IF;
    IF NEW.admission_at IS DISTINCT FROM OLD.admission_at THEN
        RAISE EXCEPTION 'admission_at of execution % cannot change', OLD.execution_id
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'verification_queue_admission_immutable';
    END IF;
    IF NEW.lifecycle_version IS DISTINCT FROM OLD.lifecycle_version THEN
        RAISE EXCEPTION 'lifecycle_version of execution % cannot be assigned', OLD.execution_id
            USING ERRCODE = 'check_violation',
                  CONSTRAINT = 'verification_queue_lifecycle_monotonic';
    END IF;
    IF NEW.status IS DISTINCT FROM OLD.status
       OR (OLD.accepted_revision IS NULL AND NEW.accepted_revision IS NOT NULL) THEN
        NEW.lifecycle_version := OLD.lifecycle_version + 1;
        NEW.publication_pending := true;
    ELSE
        NEW.updated_at := OLD.updated_at;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER verification_queue_advance_lifecycle
    BEFORE INSERT OR UPDATE ON wyrd.verification_queue
    FOR EACH ROW
    EXECUTE FUNCTION wyrd.advance_verification_lifecycle();

-- Both functions keep their signature, privileges, row order and effects;
-- only the relation they name changes.
CREATE OR REPLACE FUNCTION wyrd.complete_verifier_executions(
    p_executions uuid[],
    p_tokens uuid[],
    p_results uuid[],
    p_extracted boolean[]
) RETURNS TABLE (
    execution_id uuid,
    binding_id uuid,
    operators jsonb
)
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $$
#variable_conflict use_column
DECLARE
    item record;
BEGIN
    FOR item IN
        SELECT u.execution_id, u.lease_token, u.result_id, u.extracted
          FROM unnest(p_executions, p_tokens, p_results, p_extracted)
               AS u(execution_id, lease_token, result_id, extracted)
         ORDER BY u.execution_id
    LOOP
        RETURN QUERY
        UPDATE wyrd.verification_queue e
           SET status = 'completed', result_id = item.result_id, error = NULL,
               group_verdict = NULL, pr_source_extracted = item.extracted,
               lease_expires_at = NULL, next_attempt_at = NULL,
               settled_at = COALESCE(e.settled_at, pg_catalog.statement_timestamp()),
               updated_at = pg_catalog.statement_timestamp()
         WHERE e.execution_id = item.execution_id
           AND e.lease_token = item.lease_token
           AND e.origin <> 'group'
           AND (e.status = 'running'
                OR (e.status = 'completed' AND e.result_id = item.result_id))
        RETURNING e.execution_id, e.binding_id, e.operators;
    END LOOP;
END;
$$;

CREATE OR REPLACE FUNCTION wyrd.renew_verifier_leases(
    p_tokens uuid[],
    p_lease_ms bigint,
    p_renew_under_ms bigint
) RETURNS SETOF uuid
LANGUAGE plpgsql
VOLATILE
SECURITY INVOKER
SET search_path = ''
AS $$
DECLARE
    held record;
    kept uuid;
BEGIN
    FOR held IN
        SELECT e.execution_id, e.lease_token
          FROM wyrd.verification_queue e
         WHERE e.status = 'running' AND e.lease_token = ANY(p_tokens)
           AND e.lease_expires_at > pg_catalog.statement_timestamp()
         ORDER BY e.execution_id
    LOOP
        UPDATE wyrd.verification_queue e
           SET lease_expires_at = CASE
                   WHEN e.lease_expires_at <= pg_catalog.statement_timestamp()
                                              + p_renew_under_ms * INTERVAL '1 millisecond'
                   THEN pg_catalog.statement_timestamp() + p_lease_ms * INTERVAL '1 millisecond'
                   ELSE e.lease_expires_at
               END,
               updated_at = pg_catalog.statement_timestamp()
         WHERE e.execution_id = held.execution_id
           AND e.lease_token = held.lease_token
           AND e.status = 'running'
           AND e.lease_expires_at > pg_catalog.statement_timestamp()
        RETURNING e.lease_token INTO kept;
        IF FOUND THEN
            RETURN NEXT kept;
        END IF;
    END LOOP;
END;
$$;
