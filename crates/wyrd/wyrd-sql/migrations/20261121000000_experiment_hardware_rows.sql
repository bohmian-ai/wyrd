-- Experiment tracking: hardware rows get their own accepted total.
--
-- Hardware measurements live in their own `bifrost.experiments.hardware`
-- table, so a Run's terminal revision expects their count separately from
-- user metric rows. `hardware_rows` counts the hardware rows the accepted
-- operations recorded. No read searches the coordination rows by
-- Experiment, so the index created for that is dropped.

ALTER TABLE wyrd.experiment_runs
    ADD COLUMN hardware_rows BIGINT NOT NULL DEFAULT 0 CHECK (hardware_rows >= 0);

DROP INDEX wyrd.experiment_runs_by_experiment;
