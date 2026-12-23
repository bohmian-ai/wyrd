-- Experiment tracking Run registration.
--
-- One row per Run holds its write-path lifecycle coordination state: the exact
-- Experiment, optional parent, status and server times, last accepted
-- operation and sequence, and current Run metadata used to emit Run history
-- revisions. Tracking history (revisions, parameters, metrics, hardware,
-- artifacts and run_cards) lives only in `bifrost.experiments.*`; nothing here
-- is read by tracking queries or UI views. Every timestamp comes from
-- `statement_timestamp()`.

CREATE TABLE wyrd.experiment_runs (
    data_tenant_id        UUID        NOT NULL REFERENCES platform.tenants(data_tenant_id),
    run_id                UUID        NOT NULL,
    start_key             UUID        NOT NULL,
    experiment_card_uid   TEXT        NOT NULL,
    parent_run_id         UUID,
    status                TEXT        NOT NULL
        CHECK (status IN ('running', 'finished', 'failed', 'killed')),
    started_at            TIMESTAMPTZ NOT NULL,
    ended_at              TIMESTAMPTZ,
    run_sequence          BIGINT      NOT NULL DEFAULT 0 CHECK (run_sequence >= 0),
    closed_sequence       BIGINT,
    last_request_key      UUID        NOT NULL,
    last_request_hash     TEXT        NOT NULL,
    run_name              TEXT,
    description           TEXT,
    labels                JSONB       NOT NULL DEFAULT '{}'::jsonb
        CHECK (jsonb_typeof(labels) = 'object'),
    source_repository_uid TEXT,
    source_commit         TEXT,
    source_uri            TEXT,
    source_dirty          BOOLEAN,
    hardware_enabled      BOOLEAN     NOT NULL DEFAULT false,
    hardware_limitations  JSONB       NOT NULL DEFAULT '[]'::jsonb
        CHECK (jsonb_typeof(hardware_limitations) = 'array'),
    start_hash            TEXT        NOT NULL DEFAULT '',
    PRIMARY KEY (data_tenant_id, run_id),
    UNIQUE (data_tenant_id, start_key),
    FOREIGN KEY (data_tenant_id, parent_run_id)
        REFERENCES wyrd.experiment_runs (data_tenant_id, run_id),
    CHECK ((status = 'running') = (ended_at IS NULL)),
    CHECK ((status = 'running') = (closed_sequence IS NULL))
);

ALTER TABLE wyrd.experiment_runs ENABLE ROW LEVEL SECURITY;
ALTER TABLE wyrd.experiment_runs FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON wyrd.experiment_runs
    USING (data_tenant_id = wyrd.current_tenant())
    WITH CHECK (data_tenant_id = wyrd.current_tenant());
CREATE POLICY operator_access ON wyrd.experiment_runs TO CURRENT_USER
    USING (wyrd.operator_session()) WITH CHECK (wyrd.operator_session());
