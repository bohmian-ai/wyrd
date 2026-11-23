-- Experiment tracking Run registration.
--
-- One row per Run holds its lifecycle and the single writer's validation
-- state: the exact Experiment, the optional parent, status and server times,
-- the last accepted operation and its sequence, and the current metadata a
-- revision is written from. Tracking history (revisions, parameters, metric
-- observations and Card associations) lives only in the four
-- `bifrost.experiments` tables; nothing here is a copy of it. `state` is the
-- server's own serialized Run state, stored whole. `metric_rows` and
-- `association_rows` count the rows the accepted operations recorded, so a
-- read can tell when the history it sees is complete. Every timestamp comes
-- from `statement_timestamp()`.

CREATE TABLE wyrd.experiment_runs (
    data_tenant_id      UUID        NOT NULL REFERENCES platform.tenants(data_tenant_id),
    run_id              UUID        NOT NULL,
    start_key           UUID        NOT NULL,
    experiment_card_uid TEXT        NOT NULL,
    parent_run_id       UUID,
    status              TEXT        NOT NULL
        CHECK (status IN ('running', 'finished', 'failed', 'killed')),
    started_at          TIMESTAMPTZ NOT NULL,
    ended_at            TIMESTAMPTZ,
    run_sequence        BIGINT      NOT NULL DEFAULT 0 CHECK (run_sequence >= 0),
    closed_sequence     BIGINT,
    last_request_key    UUID        NOT NULL,
    last_request_hash   TEXT        NOT NULL,
    state               JSONB       NOT NULL CHECK (jsonb_typeof(state) = 'object'),
    metric_rows         BIGINT      NOT NULL DEFAULT 0 CHECK (metric_rows >= 0),
    association_rows    BIGINT      NOT NULL DEFAULT 0 CHECK (association_rows >= 0),
    PRIMARY KEY (data_tenant_id, run_id),
    UNIQUE (data_tenant_id, start_key),
    FOREIGN KEY (data_tenant_id, parent_run_id)
        REFERENCES wyrd.experiment_runs (data_tenant_id, run_id),
    CHECK ((status = 'running') = (ended_at IS NULL)),
    CHECK ((status = 'running') = (closed_sequence IS NULL))
);

CREATE INDEX experiment_runs_by_experiment
    ON wyrd.experiment_runs (data_tenant_id, experiment_card_uid, started_at DESC);

ALTER TABLE wyrd.experiment_runs ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.experiment_runs FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.experiment_runs
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.experiment_runs TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
