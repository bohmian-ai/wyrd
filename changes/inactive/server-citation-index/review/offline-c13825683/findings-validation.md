# TASK-001-R1 — Independent offline findings validation

**Offline recommendation: FIX_REQUIRED**, subject to independent validation of the new findings below. The live pilot remains explicitly deferred.

## Review subject

| Item | Identity |
|---|---|
| Specification | `SPEC-server-citation-index`, approved revision 1 |
| Original task | `TASK-001-server-citation-index.md` |
| Remediation | `offline-fb90e870f5/TASK-001-R1-offline.md` |
| Base | `7583880a48539519a6f202cf4afb644251ed9981` |
| Previous candidate | `fb90e870f5c5acffb8007dcb7acf2431b991798a` |
| Candidate | `c13825683ecca7b86ea45b365fe8aecce3a161de` |

I inspected the remediation diff directly against the previous snapshot. Both candidates descend from `2c78f06048ca1c23bcc8470542df0ad9add6198e`. The candidate remained unchanged during review.

The governing references are the approved spec, `architecture/wyrd-design.md:519–529,2309–2315,3008–3047`, the security posture, verifier-artifact-workspaces revision 4, and repository implementation and testing rules.

## Prior findings

| Finding | Disposition | Independent assessment |
|---|---|---|
| FIND-001-1 | **CLOSED** | `wyrd-extract/src/units.rs:46–78,193–249` admits vector capacity, pointer and scalar storage before allocation. Workspace conversion admits overlapping source and destination vectors at `hosted/workspace.rs:1960–1999`. Validation retains charged `Arc<Units>` values at `hosted/evidence.rs:268–343,1116–1164`. Inspection transfers its working charge at `hosted/inspection.rs:447–521,529–543`. The refusal probe, escaped-pointer lifetime test and PostgreSQL memory/reload test exercise the original defect. |
| FIND-001-2 | **CLOSED** | Charged JSON construction remains in place. `wyrd-extract/src/json.rs:101–135` preserves array growth and admits temporary pairs and the final map independently. Starting temporary pairs at one addresses the diagnosed small-map pressure without weakening admission. |
| FIND-001-3 | **CLOSED** | The connected PDF search, read, original Page reference and accepted quote assertions remain at `pg_citation_index.rs:498–662`. |
| FIND-001-4 | **CLOSED for the original case** | The one-document, one/50-unit measurement remains effective. The separate workspace alias case below exposes an uncovered path. |
| FIND-001-5 | **CLOSED** | Failed publication, Busy classification and recovery remain exercised at `pg_citation_index.rs:1551–1680` and `hosted/index/tests.rs:535–611`. |
| FIND-001-6 | **CLOSED for implementation** | Tenant separation and digest verification remain intact. `pg_citation_index.rs:1708–1830` adds recovery after restoring the original bytes. The final storage-matrix execution limitation is recorded below. |
| FIND-001-7 | **CLOSED** | Contention and cancellation still reach the actual persistent publication boundary at `pg_citation_index.rs:1840–2030`. Detached workers can publish a complete result while retaining their charges. |
| FIND-001-8 | **CLOSED** | Hosted canonical validation continues to assert classification cardinality in `pg_citation_index.rs:2037` onward. |
| FIND-001-9 | **CLOSED** | The real selected-input journey remains at `pg_citation_index.rs:743–857`. `workspace.rs:1832–1851` projects only selected bytes and restores their original pointer prefix. |
| FIND-001-10 | **REVISED — FAIL** | The incorrect encoded-size ceiling is removed. The replacement still permits successful publication of a supported document that cannot reload under the same otherwise available process budget. See PONY-1. |
| FIND-001-11 | **CLOSED for validation** | `evidence.rs:290–343,612–627,1116–1164` resolves each declaration before sharing projections by verified digest and format. `pg_citation_index.rs:1345–1428` measures one and 50 aliases, disabled retention, separate profiles, invalid format and unpinned access. Workspace searches retain the analogous defect described in PONY-2. |
| FIND-001-12 | **CLOSED** | `test_policy_citations_benchmark.py:421–480,582–626` compares the complete ordered multipart content against independently constructed document labels, bytes, CSV wrapper and question. An earlier instruction, extra message or altered wrapper now fails the comparison. |

The six prior SDK findings remain closed. The remediation leaves their underlying client implementation and assertions unchanged. The prior SDK report establishes the upload inventory, authoring, removed options, real evidence journeys, exact Wyrd request and registered mounts. The execution qualification below applies to journeys crossing the changed server acquisition path.

## Findings requiring independent validation

### PONY-1 — REVISED FIND-001-10 · INCORRECT · Persistent reload can permanently exceed the cold-build budget

**Authority:** REQ-001, REQ-003 and REQ-004. A supported document exceeding retention capacity must remain usable through the bounded persistent path.

**Locations**

- `crates/wyrd/wyrd-extract/src/extract.rs:183–197,262–278`
- `crates/wyrd/wyrd-extract/src/json.rs:101–106,196–210,230–243,262–265`
- `crates/wyrd/wyrd-server/src/verification/hosted/index.rs:219–224,235–252,308–321,332–334`
- `crates/wyrd/wyrd-server/src/verification/hosted/index/tests.rs:449–495`

**Journey.** A user uploads a CSV containing 32,768 rows of 96 empty cells. It occupies 3 MiB of source bytes and consumes no extracted-text quota. Use the existing sparse-CSV test’s 128 MiB process ledger with retention disabled, or the production 64 MiB retention ceiling.

Cold extraction admits precisely 96 `String` slots per row. On the supported 64-bit platforms these occupy 72 MiB, plus row storage and approximately 9 MiB of encoded JSON. The cold publication fits.

Reload first materializes all rows as `serde_json::Value` arrays. Geometric growth allocates 128 slots per 96-cell row, totaling 4,194,304 slots. Even at 32 bytes per `Value`, these slots alone consume 128 MiB, before the encoded body, enclosing arrays or typed output. The decoder also retains the wire charge until typed conversion finishes.

The new read-size check therefore succeeds, but the subsequent decode returns Busy. Repeating the request with the same fully available ledger cannot recover. The existing 4,096-row regression is too small to distinguish these outcomes.

**Consequence.** An ordinary cold search can succeed and publish an index that prevents a later search or citation validation from succeeding under the same limits. This defeats the explicit nonretained-document guarantee.

**Smallest correction.** Address peak reload allocation at the canonical decoder owner. Preserve typed output, admission before growth, malformed-object handling and exact process accounting. Avoid requiring the complete generic wire tree alongside the typed output for this supported case. Do not raise limits or fall back to repeated extraction.

**Closure proof.** Extend the existing sparse CSV restart case to a size that fits cold publication but exceeds the current intermediate representation budget. Verify equal output, one successful publication, one subsequent storage hit, no second extraction or PUT, and release after the last reader. Retain the genuine-pressure refusal test.

### PONY-2 — INCORRECT · One evidence search can fetch the same nonretained index per mount

**Authority:** REQ-001–003 and the spec’s per-distinct-document read budget. Verifier-artifact-workspaces REQ-005 explicitly permits mounting the same source at different destinations.

**Locations**

- `crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs:1650–1681,1728–1752,1856–1868,1908–1923`
- `crates/wyrd/wyrd-server/src/verification/hosted/index.rs:198–225,326–334`
- `crates/wyrd/wyrd-server/tests/integration/pg_citation_index.rs:1254–1335,1345–1428`

**Journey.** Mount the same authorized document at `/inputs/a.csv` and `/inputs/b.csv`. Search `/inputs` in evidence view using a query that does not fill the result budget. The canonical result exceeds retention capacity, or the existing test index has retention disabled.

`search_evidence` visits each path independently. Each `units_of` call reads the staged bytes and calls `indexed`. The projected units do not retain the canonical index entry. Once the first path finishes, the next path misses process retention and performs another persistent lookup for the same tenant, digest and profile.

A cold search therefore performs two index GETs and one PUT. A later search performs two index GETs. More aliases increase the count. The source-sharing cell cannot prevent this because it owns original bytes, and the validator’s `LocatedDocuments` map is local to validation.

The new workspace test opens two workspaces but searches only one path with an already retained index. The 50-alias case exercises validation exclusively.

**Consequence.** A single supported tool call exceeds the approved storage-wait budget even though every individual GET is authorized.

**Smallest correction.** Reuse distinct verified document work within one evidence search. Preserve path ordering, source-specific citations, selected-content confinement, distinct extractor profiles, bounded memory and early truncation. Do not introduce another persistent cache or broaden source authorization.

**Closure proof.** Extend the existing measured hosted search with one and multiple same-document mounts and disabled retention. Measure cold and subsequent searches separately. Require one index GET per distinct key, one cold PUT, zero incremental SQL/Bifrost/public HTTP calls and correct original references for both destinations. Include a distinct-format or restricted-source control.

### PONY-3 — EVIDENCE_GAP · Final source-sharing revision lacks affected SDK and storage journey evidence

**Authority:** TASK-001 scenarios 1, 3 and 7, R1 focused verification, and `changes/implementation-execution.md:253–261`.

**Locations**

- `changes/active/server-citation-index/review/offline-fb90e870f5/TASK-001-R1-offline.md`, offline results
- `changes/active/server-citation-index/tasks/TASK-001-server-citation-index.md:96–119,186–232,274–284,413–441`
- `crates/wyrd/wyrd-server/src/verification/hosted/evidence.rs:352–362,410–455,612–681,796–854`
- `crates/wyrd/wyrd-server/tests/integration/storage_e2e.rs:994–1011`

The R1 record associates its rebuilt SDK journeys and storage matrix with tree `751cf4148125010ac745ef2b012376186002d9da`. Direct comparison with the candidate shows subsequent changes to `evidence.rs`, `workspace.rs`, `pg_citation_index.rs` and `pg_hosted_artifacts.rs`.

These changes replace the actual original-object acquisition path, introduce execution-scoped source sharing and change the storage read mechanism used by citation validation. The cloud-emulator integrity journey calls this validator directly. The SDK and benchmark server journeys also exercise the modified path.

The follow-up records 47 hosted unit tests, 41 PostgreSQL tests, formatting, tenant isolation and focused Clippy. Those tests supply useful server evidence. They do not establish execution of the SDK boundaries or cloud-emulator storage seams against the changed implementation.

**Smallest correction.** Record successful execution on the final corrected source of the affected raw-document SDK journeys, the Python benchmark server journey and the existing GCS/Azure integrity selections. Rebuild the relevant server artifacts. Preserve the unchanged offline benchmark unit and authoring evidence. No production change is required solely for this finding.

## Verified source reuse and lifecycle

The added source-sharing mechanism is coherent with the existing execution owner.

- **Trust boundary.** `evidence.rs:371–391,546–603,612–627,755–785` resolves File and Artifact identities through the existing tenant-bound owners. Artifact inventory hits repeat the caller’s permission decision. Source cells use resolved object path, digest and size. Each File declaration checks its own format before projection reuse.
- **Integrity.** `evidence.rs:796–854` bounds every chunk, checks final length and hashes actual bytes. The cell receives a completed `Loaded` only after successful verification. The restored-object regression exercises retry after a digest mismatch.
- **Concurrency.** `evidence.rs:421–445,617–623,632–646` releases the source-map mutex before awaiting. The asynchronous initialization cell coordinates concurrent readers. A failed or cancelled initializer leaves the cell available for another attempt. The existing index build lock continues to coordinate blocking extraction and publication.
- **Allocation lifetime.** Retained source bodies carry their original `ByteCharge`. Scratch staging can relinquish optional retention to admit a chunk. `pg_citation_index.rs:1439–1527` verifies that a Busy projection releases temporary work while the retained original survives until execution teardown. `workspace/tests.rs:1930–1964` independently tests last-reader release.
- **Failure behavior.** Memory and transient storage failures propagate as infrastructure outcomes. Invalid source content and unavailable locations remain distinct from those failures. No new durable negative entry or partial successful source publication was identified.
- **Scope.** The changed image mock identity is supported by the recorded context-accounting diagnosis. Existing image and pressure assertions remain intact.

## Wait audit

| Wait | Assessment |
|---|---|
| Original object metadata HEAD | Removed from the shared loader. |
| Original object GET | Existing authorized acquisition now obtains stream and size together. Eligible retained sources eliminate repeated downloads within an execution. |
| Citation Index GET | Authorized by spec revision 1 on a process-memory miss. PONY-2 identifies repeated waits for one distinct key within a search. |
| Citation Index create-only PUT | Authorized on successful cold build. Existing publication conflict handling remains in place. |
| PostgreSQL, Bifrost, Scribe, Vault and public HTTP | No additional or moved wait identified in the remediation. Existing inventory and permission boundaries remain. |

No changed SQL requires a new EXPLAIN test. No benchmark was run or requested for this offline review.

## Reconciled coverage

| Scenario | Requirements | Offline result |
|---|---|---|
| 1. Raw documents through required-citation verdict | 001, 002 | **UNRESOLVED** — server proof passes. Final affected SDK execution remains open under PONY-3. |
| 2. Persistent reuse and restart | 001, 004 | **FAIL** — ordinary restart passes. PONY-1 identifies a supported nonretained case. |
| 3. Build safety, identity and read budget | 001–004 | **FAIL** — original projection and validator alias corrections pass. PONY-1 and PONY-2 remain. Storage evidence requires refresh under PONY-3. |
| 4. Canonical fidelity and confinement | 005 | **PASS** — typed Office projections, escaped pointers, inclusive lines, exact and overlapping quotes, selected mounts and scratch provenance retain credible proof. |
| 5. Thin clients and server parser ownership | 006, 007 | **PASS** — prior client removal, dependency, versioning, authoring and projection evidence remains applicable. |
| 6. Authority and cleanup | 008 | **PASS** — no new contradiction or stale client preparation path identified. |
| 7. Comparable arms and corpus v2 | 009, 010 | **UNRESOLVED offline** — complete control request comparison and corpus tests pass. Refresh the affected server journey under PONY-3. Live proof is separate. |

## Review limits and handoff

This was a read-only independent review. I used the immutable Git comparisons, candidate source, approved packet, prior specialist reports, validation record and recorded execution evidence. I did not run tests, build artifacts, access external services, inspect the excluded harness, edit files or spawn reviewers.

The original server and SDK specialist coverage remains applicable to unchanged boundaries. The new source-sharing path was reviewed here for authorization, allocation lifetime, failure recovery, concurrency and waits. PONY-1 through PONY-3 require independent focused validation before retention. Preserve FIND-001-10 for PONY-1 if confirmed. Assign new stable IDs to confirmed additional findings through the orchestrator.

**Deferred live evidence:** The three-arm corpus-v2 pilot, provider transcripts, accuracy, grounding, hallucinations, turns, cost and error measurements remain open by maintainer direction. GCS generation-precondition enforcement remains cloud-only. Emulator coverage does not establish that property.

**Offline recommendation: FIX_REQUIRED.** The original projection, validator alias and prompt-comparison defects are corrected. Persistent reload under a fixed budget, repeated workspace lookups and final affected execution evidence prevent offline acceptance.