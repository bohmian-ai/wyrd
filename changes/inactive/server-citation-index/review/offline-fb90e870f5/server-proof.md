# TASK-001 independent server remediation review

**Scoped verdict — FIX_REQUIRED**

Eight prior findings are closed. FIND-001-1 remains partially open because materializing canonical evidence units still bypasses working-memory admission. I also found two additional implementation defects affecting persistent reuse and the per-document read budget. Both need independent validation by the parent orchestrator before retention.

The verdict covers the offline server scope only. The deferred live pilot is excluded.

## Review subject

| Item | Reviewed identity |
|---|---|
| Approved authority | `SPEC-server-citation-index`, revision 1 |
| Original task | `changes/active/server-citation-index/tasks/TASK-001-server-citation-index.md` |
| Base | `7583880a48539519a6f202cf4afb644251ed9981` |
| Prior candidate | `88fdba0788db4558fd1945ce97cf1b6d2daf96d5` |
| Offline candidate | `fb90e870f5c5acffb8007dcb7acf2431b991798a` |
| Checked-out HEAD | `2c78f06048ca1c23bcc8470542df0ad9add6198e` |
| Assignment | Independent `ponytail-rev`, server remediation |
| Scope | Server portion of scenario 1, scenarios 2–4, server ownership in scenario 5, relevant authority and server gate fixes in scenario 6 |

I verified that the supplied base is the candidate's merge base and that the offline gate directory identifies the supplied candidate. I inspected the remediation and cumulative ranges using the immutable Git objects.

References below use these abbreviations.

- `hosted/` — `crates/wyrd/wyrd-server/src/verification/hosted/`
- `pg` — `crates/wyrd/wyrd-server/tests/integration/pg_citation_index.rs`
- `extract/` — `crates/wyrd/wyrd-extract/src/`
- `engine` — `crates/vala/vala-verify/src/blocks/engine.rs`
- `state` — `crates/wyrd/wyrd-server/src/verification/state.rs`

## Prior finding closure matrix

| Finding | Requirement | Disposition | Source and proof |
|---|---|---|---|
| FIND-001-1 | REQ-003 | **REVISED — FAIL** | `hosted/index.rs:219–253,296–326` fixes stored-body and encoding admission. `extract/extract.rs:176–214,249–299` admits canonical output growth. Consumer projection remains uncharged or charged after allocation at `hosted/evidence.rs:285–313,1046–1075`, `hosted/workspace.rs:1856–1868,1953–1967` and `hosted/inspection.rs:523–532`. |
| FIND-001-2 | REQ-003 | **CLOSED — PASS** | `extract/json.rs:36–43,101–106,115–135,179–208` replaces the resident estimate with charged container construction. `hosted/index/tests.rs:554–584` exercises 40 depth-100 chains, constrains capacity to the singleton slots, retries both cold and stored entry construction, and checks release. |
| FIND-001-3 | REQ-001, REQ-002 | **CLOSED — PASS** | `pg:163–199,467–548,577–652` binds the returned search source to the read unit, exact Page 2 marker and accepted quote, checks the provider functions and discovered tool set, and verifies the Artifact attachment. Python integration `test_verifier_building_blocks.py:2087–2198` supplies the nested bridge and denied/missing-source marker checks. |
| FIND-001-4 | REQ-003, read budget | **CLOSED — PASS for the original evidence gap** | `pg:1051–1139,1161–1249,1268–1303` measures independent source acquisition, absolute incremental GET/PUT counts, SQL capture, Bifrost read decisions and public HTTP counters at both sizes. The workspace search independently asserts zero additional IO. A separate multiple-slot defect is proposed below. |
| FIND-001-5 | REQ-003 | **CLOSED — PASS** | `pg:1307–1312,1342–1422` verifies the actual failed PUT, retryable outcome, absence of publication, typed workspace Busy cause and recovery using the same pressured index. `hosted/index/tests.rs:452–510` independently proves recovery after stored-object read failure and cold memory refusal. |
| FIND-001-6 | REQ-001, REQ-003 | **CLOSED — PASS** | `storage_e2e.rs:1056–1139` exercises both cloud upload seams with same-length substituted bytes and an honest control. `hosted/index/tests.rs:219–259` plants distinguishable prior/current version objects and performs actual lookups. `pg:1485–1588` verifies integrity refusal and foreign-tenant denial before reuse. |
| FIND-001-7 | REQ-003 | **CLOSED — PASS** | `pg:1630–1710,1724–1782` stalls a genuine PUT, observes the waiting validator before release, checks one successful build and validates the issued reference. Cancellation observes no partial publication and eventual release of detached work. `hosted/index/tests.rs:320–354,368–421` covers independent publishers and process-local contention. |
| FIND-001-8 | REQ-005 | **CLOSED — PASS** | `pg:1996–2012` asserts exact result cardinality before pairing classifications. A truncated or empty response now fails. |
| FIND-001-9 | REQ-003, REQ-005 | **CLOSED — PASS** | `pg:743–857` starts with the complete JSON document, mounts `inputs.record.public` through the actual engine, searches for the protected sibling, checks plain and evidence representations, verifies mapped original pointers, and exercises correction of a protected quote. |

## Retained finding

### FIND-001-1 — REVISED · INCORRECT · Working memory remains unadmitted during evidence projection

**Authority:** REQ-003, spec lines 46–57, `architecture/wyrd-design.md:3033–3047,3104–3115,3144–3155`.

The original storage-body and canonical-output defects have been corrected. The remaining problem occurs immediately downstream of the newly charged output.

**Evidence**

- `extract/extract.rs:744–780` constructs an owned vector of canonical units. DOCX and XLSX additionally materialize a complete intermediate JSON representation.
- `extract/extract.rs:871–895` constructs an owned pointer for each JSON leaf, repeating ancestor pointer text across descendants.
- `hosted/workspace.rs:1861–1868,2691–2707` constructs the complete located vector and then the boxed citation units. `held` calculates and attempts the charge only after both transformations have happened at lines 1953–1967.
- `hosted/evidence.rs:285–313` returns an ordinary owned vector after the source charge leaves scope. `validate` retains those vectors in its per-slot map at lines 1046–1075 without a corresponding consumer charge.
- `hosted/inspection.rs:523–532` admits the typed extraction but subsequently creates the unit vector without admitting its separate allocation. Pagination happens afterward at lines 463–465.

**Concrete reproduction**

Upload a valid JSON document with one moderately long property name containing an array of many short scalar values. A 4 KiB property name and 10,000 single-digit values fit comfortably within the normal source and extraction limits.

The canonical JSON tree stores the property name once. The evidence projection creates approximately 40 MiB of pointer text alone because every leaf owns the complete ancestor pointer. This excludes vector slots, citations, scalar text and temporary allocations.

Use a ledger with enough capacity for the source and canonical tree, but insufficient room for those pointers. A validator can materialize and retain the expanded representation without a corresponding admission. The workspace can allocate it before eventually returning Busy.

A small tool response limit does not protect this path because materialization precedes pagination and matching.

**Why the current proof passes**

`hosted/index/tests.rs:554–584` constrains construction of `ExtractOutput`. `extract/extract/tests.rs:440–469` checks output growth and rollback. The existing workspace lifetime tests observe the charge after the evidence units have been built. None establishes admission before the projection's potentially dominant allocation or covers the validator retaining that projection.

**Correction scope**

Correct canonical unit production at its shared owner. Admit materialized buffers before growth and preserve their charge until their last consumer releases them, or avoid materializing the unnecessary buffers through bounded traversal. Preserve original pointers, exact quote behavior, existing tool limits and source authorization.

The same correction should serve workspace evidence, validation and affected inspection paths. Do not introduce an independent canonical representation.

**Regression proof**

Add a focused extractor or hosted test with an expanding JSON pointer shape and limited real ledger capacity. Exercise the evidence view and validator with capacity sufficient for the canonical tree alone. Verify typed Busy, no rejected-citation classification, release of temporary charges, and successful retry after pressure is released. Include an assertion capable of detecting allocation before admission, rather than observing only the final returned error.

This is an implementation defect within the existing working-memory requirement.

## Additional findings for independent validation

### SERVER-NEW-1 — INCORRECT · A valid cold index can exceed its own persistent read bound

**Authority:** REQ-001, REQ-003, REQ-004 and spec lines 125–131.

**Locations**

- `hosted/index.rs:219–253,310–313,375–380`
- `extract/extract.rs:183–197,234–242`
- `hosted/mod.rs:65–68,141–148`
- `crates/wyrd/wyrd-server/src/config.rs:2115–2119,2272–2283`

**Concrete reproduction**

Configure the supported `WYRD_VERIFICATION_EXTRACT_TEXT_MAX_MIB=1` while retaining the ordinary 20 MiB file limit. Upload a CSV containing approximately 65,536 rows of 100 empty fields, with a small amount of actual text if needed for a searchable marker.

The source is roughly 6.25 MiB. The CSV extractor counts field text against its extraction limit. Empty fields consume no text quota but remain real cells in the canonical output.

The serialized JSON representation needs roughly 19 MiB for the empty cells, punctuation and rows. Its typed representation also exceeds the default 64 MiB retention budget on supported 64-bit targets. With sufficient process memory, the cold extraction succeeds and stores the object.

The stored read bound is only 17 MiB under this configuration. On every subsequent access, `read` rejects the successfully written object as oversized, returns `None`, and causes another extraction and create attempt. `StorageHandle::create_object` treats the occupied key as an existing object, so this behavior persists across retries and restarts.

This directly defeats successful persistent reuse, including for documents too large to retain in memory.

**Why the current proof passes**

`hosted/index/tests.rs:430–440` reduces retention for a small PDF whose serialized form is far below the storage bound. `pg:1424–1436` uses the same strategy. The canonical round-trip corpus does not exercise structural amplification relative to the configured text limit.

**Correction scope**

Make the persistent read bound valid for every canonical output the approved cold path can successfully publish. Account for structural overhead independently of extracted text limits while preserving bounded reads and process admission. Do not reject documents that fit the existing approved extraction and workspace limits or increase those limits to accommodate the cache.

**Regression proof**

At the existing index/storage owner, use a bounded sparse CSV fixture, a lowered supported text limit and an unretained index. Assert one extraction, a subsequent storage hit, equivalent canonical output after restart, and no second PUT. The test may scale down the fixture using explicit `ExtractLimits` if it preserves the same structural discrepancy.

### SERVER-NEW-2 — INCORRECT · The validator deduplicates by slot instead of distinct document key

**Authority:** REQ-001, REQ-002, REQ-003 and the explicit per-document read budget at spec lines 125–131.

**Locations**

- `hosted/evidence.rs:907–968,1046–1075`
- `hosted/index.rs:198–225,331–339`
- `pg:1161–1249,1424–1436`

**Concrete reproduction**

Admit two distinct evidence slots containing the same supported File bytes and format for the same tenant. Cite one valid location through each slot in a single validation call. Use the existing reduced-retention test configuration to represent an output larger than retention capacity.

`validate` caches located results by `SlotName`. Each slot therefore invokes `located` separately. The process index declines to retain the first output. The second slot performs another persistent GET for the identical verified document key.

A cold validation can consequently issue one missed index GET, one successful PUT and another index GET for the same key. A restarted validation can issue two storage GETs for that key. Repeating citations through additional aliases increases index IO with the number of slots.

The shared process key correctly separates tenant, digest and extractor profile. The operation-local reuse boundary loses that identity.

**Why the current proof passes**

The 1/50 budget case always creates one slot at `pg:1176–1178`. The unretained case at `pg:1424–1436` performs separate validation calls. Neither combines an unretained result with multiple authorized references to the same verified document within one operation.

**Correction scope**

Reuse the canonical result or located data for a distinct verified document key within the validation operation. Keep authorization and integrity checks for every source and preserve each citation's original slot. Avoid treating equal client-declared hashes as evidence of authorization or content equality.

Check the analogous workspace search over multiple mounted paths where the same unretained key can be encountered during one search.

**Regression proof**

Extend the existing measured hosted integration case with two authorized slots for the same bytes, retention disabled, and citations through both. Capture source acquisition separately. Require one incremental cache GET and at most one cold PUT across the validation, equivalent accepted citations under the original slots, and no unauthorized reuse. Repeat after creating a fresh process index over the stored object.

## Scenario and boundary assessment

| Scenario | Scoped result | Assessment |
|---|---|---|
| 1. Raw PDF to required-citation verdict | **PASS** | Connected File and Artifact journeys establish original Page 2, the actual matched passage, exact allowed tools, required citations and a single extraction. Nested and refusal evidence is present in the Python server journey. |
| 2. Persistent reuse and restart | **PASS for the exercised lifecycle** | `pg:360–384,577–664` replaces the runtime over existing storage, clears the observed process index, and separates first lookup from later reads and validation. The unsupported reuse case identified in SERVER-NEW-1 remains a separate REQ-001 defect. |
| 3. Build safety and bounded reads | **FAIL** | The original failure, identity, concurrency and measurement probes are materially improved. Consumer working-memory admission and the additional persistent reuse/read-budget cases remain deficient. |
| 4. Canonical round trips and truthful views | **PASS for fidelity and confinement** | `extract/extract/tests.rs:585–684` checks all nine formats, equality after reload, action serialization and locator/quote behavior. `pg:1804–2061` reaches both hosted consumers and enforces classification cardinality. `pg:743–857` reaches real selection staging. |
| 5. Server-owned parsers | **PASS** | `crates/wyrd/wyrd-extract/Cargo.toml:15–30` owns all ten parser dependencies. The cumulative loader manifest removes them. Explicit extraction, Artifact inspection, image handling and hosted action contracts remain exercised. |
| 6. Relevant authority and gate fixes | **PASS** | The architecture and superseded workspace packet agree on server ownership, lazy evidence views and permitted storage waits. The storage and Experiment gate changes preserve their material assertions. |

## Wait and lifecycle audit

### Newly introduced external waits

| Operation | Production path | Authorization |
|---|---|---|
| Persistent cache GET | `hosted/index.rs:219–220,296–326` → `wyrd-storage/src/handle.rs:307–328` | Approved spec lines 118–131 permit one persistent lookup on a memory miss. The size and stream come from the same GET. |
| Cold create-only PUT | `hosted/index.rs:243–252` → `wyrd-storage/src/handle.rs:477–498` | Approved spec lines 118–131 permit one successful cold write. An existing object is handled as a concurrent publication. |

I found no new PostgreSQL statement, Scribe acknowledgement, Vault access, public HTTP request or Bifrost query in the index owner or its production lookup path. The additional repeated GETs described above violate the operation budget despite using an individually authorized storage primitive.

Existing upload inventory lookup, Artifact metadata authorization, original object acquisition and integrity checks remain outside the incremental cache work. `hosted/evidence.rs:412–480,748–784` verifies staged and loaded bytes. The process index hashes those acquired bytes again at `hosted/index.rs:198`.

No source SQL change requires a new EXPLAIN gate.

### Concurrency and publication

`hosted/index.rs:202–213,279–289` shares a per-key build lock inside the process. The retained-entry check after acquiring the lock closes the ordinary same-process race. The blocking owner performs storage work away from the asynchronous request task.

`wyrd-testing/src/bifrost/object_reads.rs:183–212` injects failure or stalls the real backing PUT before forwarding it. The probe establishes actual contention and failed-write execution.

The cancellation case intentionally allows a detached blocking build to finish and publish a complete object. `pg:1747–1782` checks absence of early publication, eventual charge release and successful fresh-index reload. REQ-003 prohibits partial usable publication. I found no basis to require discarding an otherwise complete successful object solely because the awaiting caller was cancelled.

Independent process indexes can race to create the same object. `hosted/index/tests.rs:320–354` verifies the create conflict and subsequent canonical reload. I have not imposed a distributed build-lock requirement.

### Extraction output lifetime

The remediation establishes a coherent charge transfer for newly produced extraction actions.

- `hosted/evidence.rs:1130–1155` separates original-source admission from the action output and transfers the latter through `action_value`.
- `extract/json.rs:399–411,428–519` admits projected containers, moves owned payloads and releases consumed typed slots.
- `vala-verify/src/blocks.rs:285–333` associates runtime values with their optional charge.
- `engine:923–979,1712–1735,2762–2823,2958–2990` preserves charges through report construction, admitted checkpoint copies and fanout aggregation.
- `wyrd-server/src/components/verification/service.rs:872–904` retains the remaining charge through direct staging and compaction.
- `state:292–318,386–400,774–790,829–839,1000–1021,1147–1162` transfers or accounts for accepted checkpoint and terminal buffers. `verification/runner.rs:1743–1747` moves the selected outcome into the terminal owner.

The focused tests at `hosted/evidence.rs:1261–1298`, `vala-verify/src/blocks/engine/tests.rs:5432,5493` and `state:1600–1660` address conversion refusal, retained bindings, cancellation, fanout and mandatory settlement copies.

I found no independent defect in these newly introduced ownership transfers. This conclusion does not extend to unrelated recovered-state accounting.

## Server-side gate fixes

### Storage emulator and integrity journeys

The Floci GCP replacement in `crates/wyrd/wyrd-storage/docker/docker-compose.yml:39–62` supports the previously failing XML multipart path. `mise.toml:1023–1052,1073–1091` retains the cloud journeys and adds the misleading-hash exercises to the emulator and cloud selections.

The recorded `storage.log` includes successful GCS and Azure misleading-hash journeys alongside multipart coverage. The GCS create-only precondition remains in the real-cloud lane. The emulator's known inability to enforce that precondition is accurately disclosed in TASK-001 lines 226–235.

The local create-conflict test provides executable proof of the index's conflict handling independently of the emulator limitation.

### Experiment and Oracle gate corrections

`examples/tests/track_an_experiment.rs:86–115` flushes the test server, checks observable final Run state and verifies parameters and metric values.

`crates/wyrd/wyrd-testing/tests/bifrost/oracle/tracking.rs:34–41,126–143,574–596,639–664` retains scan exclusion and row/byte comparisons, uses sequence and ordinal to disambiguate tied timestamps, and projects the same columns in both native-output controls. The filtered and broad result assertions still check exact returned records.

I found no evidence that these corrections weaken the material storage-read gate to conceal the original failure.

### Authority

`architecture/wyrd-design.md:519–529,2309–2315,3008–3047` and `changes/active/verifier-artifact-workspaces/spec.md:64,213,269,321–323` consistently supersede client preparation and the previous exclusion of persistent extraction waits. Explicit scratch extraction and selected-content restrictions remain intact.

## Verification evidence and limits

I used the candidate's task evidence, the supplied prior server report and available files under `/tmp/wyrd-offline.shumbNvv`.

- The task records 117 focused extraction, engine, hosted/state and PostgreSQL tests at lines 206–223.
- `views.log` records 31 passing workspace and inspection tests.
- `storage.log` records successful storage matrix selections, including both misleading-hash journeys.
- `rustfinal.log` records four executed Rust journey tests. The earlier zero-selection result does not establish coverage and was superseded by the journey-profile run.
- The final gate status records successful Experiment and Oracle reruns, Rust formatting, linting, dependency checks, tenant isolation, generated projections and documentation checks.
- The supplied offline directory does not contain a separate raw nextest transcript for every one of the 117 claimed focused tests. I relied on the task's recorded results and inspected the corresponding source assertions. I did not independently reproduce those executions.

This was a read-only source review. I ran no builds, tests, benchmarks or live pilot, edited no files and spawned no agents.

**Recommended bounded remediation:** finish FIND-001-1 at the shared canonical unit producer and its consumers. Independently validate SERVER-NEW-1 and SERVER-NEW-2 before assigning stable finding IDs. Their corrections belong at the persistent index read boundary and the operation-local document reuse boundary respectively. The eight closed findings do not require another discovery pass absent a change affecting their proof.