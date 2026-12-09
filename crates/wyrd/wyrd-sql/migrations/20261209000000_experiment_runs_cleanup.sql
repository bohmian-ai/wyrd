-- Experiment tracking coordination cleanup.
--
-- Replaces the opaque JSONB `state` blob and accepted row counters on
-- `wyrd.experiment_runs` with explicit metadata columns used only for
-- write-path lifecycle coordination. Parameter digest storage and
-- completeness row counts are removed. RLS, policies, status/ended_at/
-- closed_sequence checks, and the dropped `experiment_runs_by_experiment`
-- index remain unchanged.

ALTER TABLE wyrd.experiment_runs
    DROP COLUMN state,
    DROP COLUMN metric_rows,
    DROP COLUMN hardware_rows,
    DROP COLUMN association_rows,
    ADD COLUMN run_name              TEXT,
    ADD COLUMN description           TEXT,
    ADD COLUMN labels                JSONB   NOT NULL DEFAULT '{}'::jsonb
        CHECK (jsonb_typeof(labels) = 'object'),
    ADD COLUMN source_repository_uid TEXT,
    ADD COLUMN source_commit         TEXT,
    ADD COLUMN source_uri            TEXT,
    ADD COLUMN source_dirty          BOOLEAN,
    ADD COLUMN hardware_enabled      BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN hardware_limitations  JSONB   NOT NULL DEFAULT '[]'::jsonb
        CHECK (jsonb_typeof(hardware_limitations) = 'array'),
    ADD COLUMN start_hash            TEXT    NOT NULL DEFAULT '';
