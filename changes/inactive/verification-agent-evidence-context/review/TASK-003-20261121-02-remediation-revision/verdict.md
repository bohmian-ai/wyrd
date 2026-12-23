# TASK-003 remediation revision: FIX_REQUIRED

This is a maintainer-approved correction to the remediation scope, not a new
implementation review or a claim that findings are fixed. The candidate remains
`c1119d57e2fa4e722e08f0fe4c9d801157722bba`, base
`9ab076082308055da7bba61f51460350adfdb175`. The original review audited spec
revision 6. [Its verdict and sole acceptance matrix](../TASK-003-20261121-01/verdict.md)
and [validated finding ledger](../TASK-003-20261121-01/findings-validation.md) remain
historical evidence; no original report or task has been rewritten.

The maintainer subsequently approved retaining `wyrd.experiment_runs` for write
coordination, and clarified that Bifrost owns all recorded-result reads and all
tracking search, including completeness. PostgreSQL still owns Card definitions
and registry listing/resolution. The three terminal expected counts in
[spec revision 7](../../spec.md) make completeness answerable inside Bifrost;
there is no SQL completeness lookup or recorded-metadata fallback. Narrow
architecture and storage-design sections now record that agreed correction.

The first R1 packet left search ownership too loose and did not cover recorded-read
independence. Its correction scope is superseded by
[TASK-003-R1 revision 2](TASK-003-R1-tracking-integrity.md). The original storage
PASS row remains a statement about the revision-6 schema review, not acceptance
evidence for revision-7 ownership/completion fields. The earlier review also did
not establish explicit table authorization; the maintainer's subsequent approval
settles retention, without granting it a search role. No new FIND ID is assigned
to these human-approved scope revisions.

Retained findings are **FIND-TASK-003-1 through FIND-TASK-003-9**, unchanged in
identity and unclosed. Behavioral verdict stays **FIX_REQUIRED**. Original TDD
compliance stays **VIOLATED** for scenarios 2–4 and portions of 5. New remediation
must follow ordinary test-first execution, without reconstructing historical RED.

The revised packet requires connected SDK/server/Bifrost search/readback,
>1,000-Run discovery/paging, context predicates, version-stable cursors, terminal
completion evidence, server-tier proof that reads survive removed coordination
rows, shared HTTP/MCP/CLI consumers and honest query failures. Existing writer,
outbox, exact-identity, public API/docs and CLI structural corrections remain.
Schema change follows Bifrost's creation-only policy; no deployed-data deletion,
backfill or compatibility migration is authorized.

The source-backed diagnosis corrected one earlier explanation: the candidate loads
history with five batched Bifrost queries over SQL-selected Run IDs, not one query
per Run. Its defect is SQL selecting the search universe and Rust filtering/ranking
recorded evidence, not merely the number of queries. The revised owner boundary
removes that composition rather than raising its cap.

A fresh independent validator checks this artifact amendment for scope fidelity,
schema/completeness consistency, proof boundaries and preservation of prior
findings; see [artifact validation](findings-validation.md). It does not rerun the
original discovery or independently review any new implementation. The prior
behavior/invariant/domain/repository reviewer assignments and omission reasons
remain in the original verdict; no selected implementation report is missing.

Only contract/design and review/remediation documents changed. No production/test
code, migration, generated artifact or warehouse changed; no runtime test,
benchmark, commit, push, merge or deployment occurred in this revision. Original
execution evidence remains attributed to its candidate and does not prove the new
contract. The next work is implementation of the revised R1, followed by a separate
maintainer-initiated review of that implementation.
