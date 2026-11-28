# Write-path redesign planning

Current contract: spec.md revision 5, approved.
Exactly one new task covers the redesign:
TASK-004-shared-wal-and-key-flush.md.

The proposed task follows shared WAL, key routing, per-key flush and staging,
with the routing A/B between those increments and the full clean writes sweep
at closeout. The named architecture revisions are enacted; TASK-004 may
proceed under revision 5.

TASK-003-bounded-write-pipeline.md is unchanged revision-4 pipeline history.
It remains on its original contract; its implementation is not repeated by
TASK-004. Revision-3 planning remains under review/revision-3-packet/ as
historical context. No implementation or benchmark was performed by this plan.
