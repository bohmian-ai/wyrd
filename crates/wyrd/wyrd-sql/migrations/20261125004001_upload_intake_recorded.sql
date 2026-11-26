-- Usage accounting: once-only object intake across completion replays.
--
-- A completed upload stays replayable, but the Scribe receipt that absorbs a
-- repeated intake row leaves retry history after an hour. `intake_recorded_at`
-- is the durable fence that outlives it: set once the upload's intake row is
-- acknowledged, after which every replay records a reconciliation row with no
-- intake. Uploads completed before this migration were already metered or
-- predate accounting, so they are marked recorded and nothing is backfilled.
ALTER TABLE wyrd.storage_multipart_uploads
    ADD COLUMN intake_recorded_at TIMESTAMPTZ;

UPDATE wyrd.storage_multipart_uploads
   SET intake_recorded_at = completed_at
 WHERE status = 'completed';
