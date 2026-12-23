# Revision 20 approval record

The maintainer explicitly approved the proposed specification amendment and then
settled its remaining role/context question on 2026-12-09: keep Card logging
helpers, remove role/context from Run reads, filters and helper options, and keep
the approved run_cards schema unchanged. No replacement association storage is
introduced.

The amendment is incorporated into [canonical approved revision 20](../spec.md),
including recording/read semantics, schemas, public helper/read shapes, UI proof
scope, context and smoke dependencies. The narrow Experiment clauses in the
Wyrd/Bifrost architecture documents are aligned. The canonical spec is the
contract; this file preserves the approval reference and is not a second spec.
[Revision 19](revision-19.md) preserves the prior approved contract.

TASK-005A and TASK-006–008 now reference revision 20. Preparation and consumer
work retain existing upload/write/read paths and Scribe ACK semantics, client
Run duplicate avoidance and no new Experiment PostgreSQL coordination. The
approval authorizes the contract; no implementation, merge or paid provider
execution was performed while recording it.
