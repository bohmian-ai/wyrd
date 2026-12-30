-- Producer-owned verification state.
--
-- Submissions, schedules, groups and pull request reviews each keep what they
-- decide with. The queue keeps only what coordinates a job, whoever produced
-- it. Fresh installations only: stop every earlier writer first.
--
-- Preflight: a job or dispatch of an earlier release holds decisions this
-- layout keeps elsewhere: a submission's key, a group's selection and verdict,
-- a review's membership. Nothing moves them, so the migration aborts, leaving
-- the database unchanged, rather than drop them and let a retry admit the same
-- work again. The locks keep a writer that is still running from adding one
-- between the check and the change.
LOCK TABLE wyrd.verification_queue, wyrd.operator_dispatches IN ACCESS EXCLUSIVE MODE;

DO $$
DECLARE
    offending RECORD;
BEGIN
    SELECT data_tenant_id, found_in
      INTO offending
      FROM (SELECT data_tenant_id, 'verification_queue' AS found_in
              FROM wyrd.verification_queue
             UNION ALL
            SELECT data_tenant_id, 'operator_dispatches'
              FROM wyrd.operator_dispatches) populated
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION 'verification retirement preflight failed for tenant %: wyrd.% holds work of an earlier release, whose keys, group selections and review memberships this release cannot carry over. Repair: Stop every earlier server and install this release on an empty store; a populated store has no upgrade.', offending.data_tenant_id, offending.found_in;
    END IF;
END;
$$;

-- ---------------------------------------------------------------------------
-- Self-contained Operator dispatches
-- ---------------------------------------------------------------------------
-- A dispatch keeps everything an attempt needs from the execution that failed:
-- the owner and accepted authority it is authorized with, and the origin and
-- principals its result is attributed to. The execution's queue row can then
-- be removed while its dispatches are still due.
ALTER TABLE wyrd.operator_dispatches
    DROP CONSTRAINT operator_dispatches_data_tenant_id_run_id_fkey,
    ADD COLUMN owner_card_uid   UUID  NOT NULL,
    ADD COLUMN origin           TEXT  NOT NULL,
    ADD COLUMN sub_principal_id UUID  NOT NULL,
    ADD COLUMN act_principal_id UUID  NOT NULL,
    ADD COLUMN authority        JSONB NOT NULL;

-- ---------------------------------------------------------------------------
-- Binding-owned schedule and latest execution
-- ---------------------------------------------------------------------------
-- A binding's due time decides each occurrence once, so a job no longer keeps
-- its occurrence unique. The binding also names the execution it admitted
-- last, when, and the exact Card that execution judges, which authorizes
-- naming it. No foreign key: the job's queue row can be removed first.
DROP INDEX wyrd.verifier_runs_scheduled_occurrence;

ALTER TABLE wyrd.verification_bindings
    ADD COLUMN last_execution_id       UUID,
    ADD COLUMN last_execution_at       TIMESTAMPTZ,
    ADD COLUMN last_execution_card_uid UUID,
    ADD CONSTRAINT verification_bindings_last_execution CHECK (
        num_nulls(last_execution_id, last_execution_at, last_execution_card_uid) IN (0, 3)
    );

-- ---------------------------------------------------------------------------
-- Manual submission keys
-- ---------------------------------------------------------------------------
-- The execution an `Idempotency-Key` names, for its subject and actor. A key
-- is held while its job is unsettled and for five minutes of PostgreSQL time
-- after it settles; whoever reads the key checks that, so a job removed late
-- holds it no longer. No job is removed sooner, so the cascade never frees a
-- held key. After it the key's next request takes the row over for a new
-- execution, and removing the earlier job then leaves the row alone.
CREATE TABLE wyrd.verification_submission_keys (
    data_tenant_id   UUID  NOT NULL REFERENCES platform.tenants(data_tenant_id),
    sub_principal_id UUID  NOT NULL,
    act_principal_id UUID  NOT NULL,
    idempotency_key  TEXT  NOT NULL,
    request_sha256   BYTEA NOT NULL CHECK (octet_length(request_sha256) = 32),
    execution_id     UUID  NOT NULL,
    PRIMARY KEY (data_tenant_id, sub_principal_id, act_principal_id, idempotency_key),
    FOREIGN KEY (data_tenant_id, execution_id)
        REFERENCES wyrd.verification_queue(data_tenant_id, execution_id)
        ON DELETE CASCADE
);

CREATE INDEX verification_submission_keys_execution
    ON wyrd.verification_submission_keys (data_tenant_id, execution_id);

ALTER TABLE wyrd.verification_submission_keys ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.verification_submission_keys FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.verification_submission_keys
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.verification_submission_keys TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

DROP INDEX wyrd.verifier_runs_manual_idempotency;

ALTER TABLE wyrd.verification_queue
    DROP CONSTRAINT verifier_runs_manual_idempotency_shape,
    DROP COLUMN idempotency_key,
    DROP COLUMN request_sha256;

-- ---------------------------------------------------------------------------
-- Group selections
-- ---------------------------------------------------------------------------
-- The execution each distinct selection of a binding's group was admitted as.
-- The selection its group settled last also keeps that verdict and result, the
-- baseline the group's next verdict is compared with; no other selection does.
-- No foreign key to the queue: both outlive the execution's job.
CREATE TABLE wyrd.verification_group_selections (
    data_tenant_id     UUID  NOT NULL REFERENCES platform.tenants(data_tenant_id),
    binding_id         UUID  NOT NULL,
    group_id           TEXT  NOT NULL CHECK (octet_length(group_id) BETWEEN 1 AND 256),
    selection_sha256   BYTEA NOT NULL CHECK (octet_length(selection_sha256) = 32),
    execution_id       UUID  NOT NULL,
    baseline_verdict   TEXT  CHECK (baseline_verdict IN ('passed', 'failed', 'inconclusive')),
    baseline_result_id UUID,
    PRIMARY KEY (data_tenant_id, binding_id, group_id, selection_sha256),
    CHECK (num_nulls(baseline_verdict, baseline_result_id) IN (0, 2)),
    FOREIGN KEY (data_tenant_id, binding_id)
        REFERENCES wyrd.verification_bindings(data_tenant_id, binding_id)
        ON DELETE CASCADE
);

CREATE UNIQUE INDEX verification_group_selections_execution
    ON wyrd.verification_group_selections (data_tenant_id, execution_id);

CREATE UNIQUE INDEX verification_group_selections_baseline
    ON wyrd.verification_group_selections (data_tenant_id, binding_id, group_id)
    WHERE baseline_verdict IS NOT NULL;

ALTER TABLE wyrd.verification_group_selections ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.verification_group_selections FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.verification_group_selections
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.verification_group_selections TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

DROP INDEX wyrd.verifier_executions_group_snapshot;

ALTER TABLE wyrd.verification_queue
    DROP CONSTRAINT verifier_executions_group_shape,
    DROP CONSTRAINT verifier_executions_refused_shape,
    DROP COLUMN group_snapshot_sha256,
    DROP COLUMN group_verdict,
    ADD CONSTRAINT verifier_executions_refused_shape CHECK (
        authority IS NOT NULL
        OR (status = 'errored' AND attempts = 0
            AND result_id IS NULL
            AND lease_token IS NULL AND settled_at IS NOT NULL
            AND window_start IS NULL AND window_end IS NULL
            AND input_record_id IS NULL AND input_event_time IS NULL)
    );

-- ---------------------------------------------------------------------------
-- Pull request review members
-- ---------------------------------------------------------------------------
-- One binding's execution in one admitted generation of a pull request.
-- `review` freezes what the generation was admitted with and the exact
-- Verifier and Repository Card references; the identities it is found by are
-- read out of it, so they cannot disagree with it. `refusal` is the error of a
-- binding refused at admission, which never had a runnable job.
-- `deactivated_at` marks a generation that was superseded, closed, drafted or
-- lost repository access. `source_extracted` marks a completed review a later
-- one can compare its source with. No foreign key: a member outlives the
-- execution's job and its binding.
CREATE TABLE wyrd.verification_pr_members (
    data_tenant_id    UUID        NOT NULL REFERENCES platform.tenants(data_tenant_id),
    host              TEXT        NOT NULL GENERATED ALWAYS AS (review->>'host') STORED,
    repository_id     TEXT        NOT NULL GENERATED ALWAYS AS (review->>'repository_id') STORED,
    pr_number         BIGINT      NOT NULL GENERATED ALWAYS AS ((review->>'number')::bigint) STORED,
    generation        UUID        NOT NULL GENERATED ALWAYS AS ((review->>'generation')::uuid) STORED,
    request_key       TEXT        GENERATED ALWAYS AS (review->>'request_key') STORED,
    verifier_card_uid UUID        NOT NULL
        GENERATED ALWAYS AS ((review->'verifier'->>'uid')::uuid) STORED,
    verifier_name     TEXT        NOT NULL GENERATED ALWAYS AS (review->'verifier'->>'name') STORED,
    observed_at       TIMESTAMPTZ NOT NULL,
    deactivated_at    TIMESTAMPTZ,
    binding_id        UUID        NOT NULL,
    execution_id      UUID        NOT NULL,
    card_uid          UUID        NOT NULL,
    sub_principal_id  UUID        NOT NULL,
    act_principal_id  UUID        NOT NULL,
    review            JSONB       NOT NULL,
    refusal           JSONB,
    source_extracted  BOOLEAN     NOT NULL DEFAULT false,
    PRIMARY KEY (data_tenant_id, execution_id),
    UNIQUE (data_tenant_id, generation, binding_id),
    CHECK (refusal IS NULL OR NOT source_extracted)
);

-- One pull request's generations, each in member order.
CREATE INDEX verification_pr_members_generation
    ON wyrd.verification_pr_members (
        data_tenant_id, host, repository_id, pr_number, observed_at, binding_id);

-- The generation an explicit request's key admitted, in member order.
CREATE INDEX verification_pr_members_requested
    ON wyrd.verification_pr_members (
        data_tenant_id, host, repository_id, pr_number, request_key, binding_id)
    WHERE request_key IS NOT NULL;

-- The current generations, oldest observation first.
CREATE INDEX verification_pr_members_current
    ON wyrd.verification_pr_members (data_tenant_id, observed_at, execution_id)
    WHERE deactivated_at IS NULL;

-- One pull request's extracted reviews, by Verifier and observation.
CREATE INDEX verification_pr_members_extracted
    ON wyrd.verification_pr_members (
        data_tenant_id, host, repository_id, pr_number, verifier_name, verifier_card_uid,
        observed_at)
    WHERE source_extracted;

ALTER TABLE wyrd.verification_pr_members ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.verification_pr_members FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.verification_pr_members
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.verification_pr_members TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());

DROP INDEX wyrd.verifier_executions_pull_request;

ALTER TABLE wyrd.verification_queue
    DROP CONSTRAINT verifier_executions_pull_request_shape,
    DROP CONSTRAINT verifier_executions_pr_source_extracted,
    DROP COLUMN pull_request,
    DROP COLUMN pr_observed_at,
    DROP COLUMN pr_deactivated_at,
    DROP COLUMN pr_source_extracted;

-- ---------------------------------------------------------------------------
-- Producer-neutral jobs
-- ---------------------------------------------------------------------------
-- `origin` records who produced a job and decides nothing about it. What
-- remains is the shape every job shares: its cause is whole or absent, and it
-- judges one observation window, one record, or an input the caller supplied.
DROP INDEX wyrd.verifier_runs_observation_ordinal;
DROP INDEX wyrd.verifier_runs_observation_record;

ALTER TABLE wyrd.verification_queue
    DROP CONSTRAINT verifier_executions_origin_check,
    DROP CONSTRAINT verifier_executions_live_origin,
    DROP CONSTRAINT verifier_executions_run_shape,
    DROP CONSTRAINT verifier_executions_input_shape,
    DROP CONSTRAINT verifier_runs_check2,
    DROP CONSTRAINT verifier_runs_check3,
    DROP CONSTRAINT verifier_runs_check5,
    DROP CONSTRAINT verifier_runs_observation_ordinal_shape,
    ADD CONSTRAINT verification_queue_cause_shape CHECK (
        num_nulls(cause_trace_id, cause_span_id, cause_sampled) = 3
        OR (num_nulls(cause_trace_id, cause_span_id, cause_sampled) = 0
            AND octet_length(cause_trace_id) = 16 AND octet_length(cause_span_id) = 8)
    ),
    ADD CONSTRAINT verification_queue_input_shape CHECK (
        num_nulls(window_start, window_end) IN (0, 2)
        AND num_nulls(input_record_id, input_event_time) IN (0, 2)
        AND (window_start IS NULL OR input_record_id IS NULL)
        AND (window_start IS NULL OR window_start < window_end)
    );

-- ---------------------------------------------------------------------------
-- Fenced completion
-- ---------------------------------------------------------------------------
-- Completes each execution its token still leases and tells the caller, by the
-- 1-based position of the item, whether this call won (`replayed` false) or
-- the same completion had already been applied (`replayed` true, nothing
-- written). A lost lease or another result returns no row and holds back no
-- other item. What a win causes belongs to the producer, in the same
-- transaction. Rows lock one at a time by primary key in `execution_id`
-- order, as `wyrd.renew_verifier_leases` locks them.
DROP FUNCTION wyrd.complete_verifier_executions(uuid[], uuid[], uuid[], boolean[]);

CREATE FUNCTION wyrd.complete_verifier_executions(
    p_executions uuid[],
    p_tokens uuid[],
    p_results uuid[]
) RETURNS TABLE (
    ordinal bigint,
    replayed boolean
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
        SELECT u.execution_id, u.lease_token, u.result_id, u.ordinal
          FROM unnest(p_executions, p_tokens, p_results) WITH ORDINALITY
               AS u(execution_id, lease_token, result_id, ordinal)
         ORDER BY u.execution_id, u.ordinal
    LOOP
        UPDATE wyrd.verification_queue e
           SET status = 'completed', result_id = item.result_id, error = NULL,
               lease_expires_at = NULL, next_attempt_at = NULL,
               settled_at = pg_catalog.statement_timestamp(),
               updated_at = pg_catalog.statement_timestamp()
         WHERE e.execution_id = item.execution_id
           AND e.lease_token = item.lease_token
           AND e.status = 'running';
        IF FOUND THEN
            RETURN QUERY SELECT item.ordinal, false;
        ELSE
            RETURN QUERY
            SELECT item.ordinal, true
              FROM wyrd.verification_queue e
             WHERE e.execution_id = item.execution_id
               AND e.lease_token = item.lease_token
               AND e.status = 'completed'
               AND e.result_id = item.result_id;
        END IF;
    END LOOP;
END;
$$;
