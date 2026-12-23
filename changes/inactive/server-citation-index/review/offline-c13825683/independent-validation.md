# Independent validation — TASK-001-R1

**FIX_REQUIRED** against approved spec revision 1. All four findings are confirmed, with correction boundaries below.

Reviewed `7583880a…c13825683`, prior candidate `fb90e870f5`, R1 evidence tree `751cf414`, and the subsequent source-sharing changes. Candidate HEAD remained unchanged.

## PONY-1 — CONFIRMED · INCORRECT · FIND-001-10

**Requirement:** REQ-001, REQ-003, REQ-004.

Cold extraction of 32,768 rows containing 96 empty CSV cells allocates 72 MiB of cell slots plus row storage and approximately 9 MiB of serialization. This fits the existing 128 MiB test ledger. The 3 MiB source also fits default hosted limits.

Reload grows each generic JSON array to 128 slots. At 32 bytes per `Value`, cell slots alone require 128 MiB, excluding the charged encoded body and typed conversion. Ledger refusal propagates as Busy. Retrying with the same available capacity cannot succeed.

R1 corrected the encoded-size ceiling. Its 4,096-row regression misses this independent allocation failure.

**Sources:** `wyrd-extract/src/extract.rs:183–197,262–278`, `json.rs:35–43,101–106,196–210,230–265`, `hosted/index.rs:219–252,308–334`, `hosted/index/tests.rs:449–495`.

**Correction:** Reduce peak charged reload memory at the canonical decoder. Extend the existing sparse restart case to demonstrate equal output, one extraction and PUT, one storage hit and charge release. Preserve genuine pressure refusal and malformed-object handling. No limit increase or repeated extraction.

## PONY-2 — CONFIRMED · INCORRECT

**Requirement:** Spec revision 1, read budget at lines 125–129. Workspace revision 4 explicitly permits repeated sources at distinct destinations, line 117.

A directory evidence search visits both mounts independently. `units_of` obtains the canonical entry separately for each path. `indexed` drops that entry after projection. When retention is disabled or insufficient, the second mount performs another persistent GET for the same key.

The execution source cache shares original bytes. Validation separately shares projections. Neither mechanism deduplicates workspace search lookups.

**Sources:** `hosted/workspace.rs:1650–1681,1728–1752,1856–1868,1908–1923`, `hosted/index.rs:198–225,326–334`, `pg_citation_index.rs:1254–1428`.

**Evidence gap:** The workspace measurement searches one retained path. The nonretained alias measurement exercises validation only.

**Correction:** Bound index lookups per distinct verified key within one search. Preserve per-path references, authorization, format distinctions, ordering and truncation. Measure cold and subsequent searches over repeated mounts with retention disabled. Cross-search retention is optional.

## PONY-3 — CONFIRMED · EVIDENCE_GAP

**Requirement:** TASK-001 scenarios 1, 3 and 7, R1 focused verification, `changes/implementation-execution.md:256–261`.

R1 associates the rebuilt SDK journeys, benchmark server journey and storage matrix with `751cf414`. The subsequent diff changes original-byte acquisition, staging and citation validation in `evidence.rs` and `workspace.rs`.

The GCS/Azure misleading-hash journeys directly invoke the changed validator. The raw-document SDK journeys and Python benchmark traverse the changed hosted path. The recorded 47 hosted and 41 PostgreSQL tests do not execute those SDK or emulator boundaries.

**Sources:** `TASK-001-R1-offline.md` offline results, original task lines 96–119, 186–232, 274–284, 413–441, `hosted/evidence.rs:410–455,612–681,796–854`, `storage_e2e.rs:984–1018,1056–1139`.

**Correction:** Rebuild affected server artifacts and record final-revision execution of the affected Rust, Python and TypeScript raw-document journeys, Python benchmark server journey and GCS/Azure misleading-hash selections. Preserve unaffected authoring and offline comparison evidence. No production change follows solely from this finding.

## INV-01 — CONFIRMED · VIOLATION

**Requirement:** REQ-003 and `architecture/wyrd-design.md:3140–3145`.

A previously retained source can be mounted again with scratch available and the memory ledger exhausted. The cached branch calls `write_all` without additional admission. Tokio 1.52.3 copies up to 2 MiB into each writer’s internal buffer and hands it to a blocking operation. The existing source charge covers the retained bytes. Workspace reservation covers scratch.

Concurrent cached mounts therefore allocate additional working memory outside admission.

**Sources:** `hosted/workspace.rs:194–204,856–871`, `hosted/evidence.rs:421–445,632–646,820–839`, `Cargo.lock:9896–9897`, Tokio `src/fs/file.rs:752–769`, `src/io/blocking.rs:27,224–230`.

**Evidence gap:** Concurrent mount coverage establishes download reuse. Projection-pressure coverage establishes source lifetime. Neither exercises cached staging under exhausted shared memory.

**Correction:** Avoid the additional copy or admit its working memory through actual write completion, including cancellation. Verify constrained-ledger refusal where allocation is necessary, recovery and release. Preserve authorized source reuse.

---

Retain **FIND-001-10** for PONY-1. The orchestrator can assign stable IDs to the other three findings. All corrections remain within approved behavior.

Offline source and recorded-evidence review only. No edits, delegation, tests or live calls. The live pilot remains deferred.