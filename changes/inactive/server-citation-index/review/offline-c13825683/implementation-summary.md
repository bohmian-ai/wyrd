# TASK-001 offline implementation handoff

Review `7583880a4..c13825683` on `change/verdict-response-mapping` against [spec revision 1](../../spec.md) and [TASK-001](../../tasks/TASK-001-server-citation-index.md). The first two commits prepare the benchmark. Citation implementation starts after `d240c3001`. Compare [the prior review](../offline-fb90e870f5/verdict.md) with `git diff fb90e870f5 c13825683` for [R1](../offline-fb90e870f5/TASK-001-R1-offline.md).

- Clients upload originals. The server lazily extracts and stores canonical evidence by tenant, verified digest and extractor profile. Workspace evidence views and citation validation share that index.
- Within an execution, concurrent mounts and validation share verified originals when memory permits. Authorization and format checks still apply. Oversized inputs stream to scratch.
- The process ledger covers extraction, decoding, citation locations and retained output. SDK journeys, storage emulators and offline benchmark checks cover the affected paths.

The latest focused run passed 47 hosted unit tests and 41 PostgreSQL tests. Two concurrent mounts used one source GET. Validation after search used zero GETs. With index retention disabled, 50 aliases used two GETs initially and one on repeat. See the task and R1 for earlier gates and limitations. The live pilot remains deferred. GCS conditional creation requires cloud verification. This handoff requests an independent offline verdict only.
