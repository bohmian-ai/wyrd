# TASK-004 TypeScript boundary review

Subject: `cebcf868973965e9d22880b7dfc973dd32711fcb...d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`.
HEAD remained the candidate throughout this review; no production source was edited.
This is fresh full TASK-004 discovery, not a closure review of TASK-004A. Earlier
review verdicts were not used.

Authority: root and TypeScript `AGENTS.md`, `changes/spec-driven-development.md`,
`agent_docs/maintainer-style.md`, `TESTING.md`, `architecture/wyrd-design.md`
Experiment section, approved packet REQ-001–009 and tracking interface appendix,
original TASK-004 scenarios 1–5. The current working spec is approved revision 11;
its revision 10/11 changes retain TASK-004's assignments. The candidate contains
revision 9. TASK-004A implementation records were inspected as evidence, not as
new authority or acceptance. Publication design clarifies the same approved
bytes/file and Arrow-batch behavior.

## Boundary and navigation

Public `WyrdClient.experiments` obtains `NativeExperiments` from the existing
client. Start/resume call shared `Experiments`; `ExperimentRun` converts language
inputs and delegates to `NativeExperimentRun`; native methods use the shared
writer/publication/end owner. `withRun` owns callback cleanup only. Native JSON
results pass through catalog-error projection and the lossless tracking reader.
Read shapes originate in `wyrd-spec` schemas and `scripts/gen_ts_types.py`, with
targeted int64 overlays in the public wrapper. Reviewed consumers include actual
SDK journeys, native-result fixture, compile-time type assertions, and guide.
CodeGraph was used before source tracing; direct reads filled omitted ranges.

## Coverage and observed proof

| Assigned promise | Implementation/assertions inspected | Result in this boundary |
|---|---|---|
| REQ-001/002 start/resume, explicit handles, managed success/error/abort, failed drain | `index.ts:4420–4501`, native start/resume/end; journey managed recording, callback failure, failed drain/resume, abandoned child process | PASS for exercised paths; shared replay/idempotence belongs to primary/shared lifecycle assessment |
| REQ-003/004 typed and structural inputs, validation, exact int64 parameters/steps | `index.ts:4241–4393`, synchronous log methods, native `metrics`/`decode`; journey bound/refusal assertions; type assertions | PASS for exercised paths |
| REQ-005 live delivery and explicit errors | Calls delegate to the shared writer; failed-drain journey awaits live parameter visibility before conflict, checks AggregateError order and running status | PASS for tested projection; periodic delivery implementation assessed by shared specialist |
| REQ-006 ordinary snapshots, Cards, typed tables | Publication journey checks changed/current/history outputs, no reupload identity, path/image refusals, authored Data and exact links, typed nulls read through Bifrost | FAIL: TS-1 and TS-2 below; existing journey uses one-batch tables and image bytes only |
| REQ-007 typed reads and artifact download convenience | `getRun`, `searchRuns`, `getMetricHistory`, `listArtifacts`; type fixture checks bounds, JSON numbers, optional fields | Read projection PASS; download convenience is absent (corroboration below) |
| REQ-008/009 hardware projection and storage ownership | Native delegates sampling; hardware journey reads enabled/measurements and dedicated Bifrost hardware table; disabled Run reads `{enabled:false}` | PASS for Linux exercised projection; other platforms and nonempty limitations not exercised here |
| Schema/declaration projections | `skipped_option` changes mirror serde omission; schemas exported through existing generator, generated structural reads, handwritten language overlays, generated native declarations | Source and focused type assertions agree; full generation/pack checks not rerun by this specialist |

Fresh checks on candidate source:

- `mise exec -C sdks/wyrd-sdk-ts/wyrd -- pnpm exec vitest run tests/unit/experiment-values.test.ts`: **1 passed**.
- `mise exec -C sdks/wyrd-sdk-ts/wyrd -- pnpm exec tsc --noEmit`: **exit 0**, including `tests/types/experiment-tracking.test-d.ts`.
- `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts'`: **7 passed**, 16.68 s Vitest duration. Both narrow migration tests also passed. The isolated Postgres wrapper rebuilt its own project once after a transient connection refusal, then ran normally. No product redesign or source change was involved.
- `git diff --check cebcf8689 d951b2abe`: **exit 0**.

The native-result fixture proves signed i64 min/max, unsafe steps/output counts,
float/bool distinctions, JSON parameters remaining JSON numbers, and all affected
read projections. It supplements the actual server journey; it does not replace
it. The real journey verifies bigint parameter/step bounds through the server,
finite-number/range/unknown-field refusals, omitted fields, table rows, lifecycle,
callback/cleanup errors, cancellation, process exit and hardware.

## Proposed finding TS-1 — supported multi-batch Arrow Tables are rejected

Classification: **INCORRECT**. Requirement: REQ-006 supported typed Arrow inputs,
ordinary append semantics and explicit multi-batch partial-failure contract;
TASK-004 scenario 2. Public signature itself advertises `Table`.

Location: `sdks/wyrd-sdk-ts/wyrd/src/index.ts:4749–4756`,
`sdks/wyrd-sdk-ts/native/src/experiments.rs:562`; unchanged decoder
`sdks/wyrd-sdk-ts/native/src/lib.rs:539–550` is the consumed dependency.

Start with a valid Arrow Table containing two RecordBatches of one schema (e.g.
a chunked/concatenated scientist result). Call `run.logTable(table, {name:
"predictions"})`. The wrapper serializes the whole table as one IPC stream, but
the native projection calls the single-write decoder, which explicitly refuses
a second batch with `one write carries exactly one Arrow batch`. It never reaches
the shared table registration/append owner. A supported table therefore fails
before recording any rows. Existing tests send a single-batch Table, then a
separate RecordBatch, so both pass without exercising this case.

Bounded public-wrapper probe, run through `mise exec -C sdks/wyrd-sdk-ts/wyrd --
node --input-type=module`, built these actual Arrow values:

```js
const first = tableFromArrays({ x: Float64Array.from([1]) });
const second = tableFromArrays({ x: Float64Array.from([2]) });
const table = new Table(first.schema, [...first.batches, ...second.batches]);
await run.logTable(table, { name: "multi" });
```

A fake native handle at the existing wrapper boundary decoded the received IPC
with Arrow `tableFromIPC`: **2 rows, 2 batches, one native call**. Combined with
the actual decoder's explicit second-batch rejection, this establishes the path.
A typed empty Table probe produced one zero-row batch, so it is not part of this
finding. This was a representation probe, not a real-server failure reproduction.

Smallest correction boundary: adapt the TS table projection to send the supported
Table's batches through the existing shared `log_table` owner, preserving layout,
binding/count semantics, zero-row registration, accepted batches and explicit
partial failure. Do not add another ingestion engine or weaken the single-batch
decoder used by ordinary writes. Add a focused actual SDK/server journey using
one two-batch Table and assert both rows, one output binding and terminal total.

## Proposed finding TS-2 — plot file inputs are missing from the TS surface

Classification: **MISSING**. Requirement: REQ-006 explicitly supports portable
PNG/JPEG **bytes or files**, reinforced by publication design's statement that
Rust and TypeScript callers supply rendered bytes/files; TASK-004 scenario 2.

Location: `sdks/wyrd-sdk-ts/wyrd/src/index.ts:4712–4713` (`logPlot`) and native
`experiments.rs:500–509` (buffer-only projection).

A scientist already has `roc.png` on disk and calls the plot helper with that
file. The only TS parameter type is `Uint8Array`; the public type rejects a file
path. At runtime a JS path string passes to `Buffer.from(image)`, producing UTF-8
path text, not image contents, and the shared image validator refuses it. A
bounded fake-native wrapper probe confirmed `/tmp/roc.png` arrives as precisely
those path bytes. `logArtifact(path)` does not supply the plot helper's promised
content/extension validation. Existing plot journeys only use a Buffer.

Smallest correction boundary: support file inputs through the existing plot
publication owner/projection without introducing plotting adapters or separate
artifact publication. Preserve bytes, path validation, image matching and exact
ordinary Artifact results. Add a focused SDK/server journey publishing an actual
PNG/JPEG file and checking its bytes/association, plus invalid-file refusal.

## Corroborated shared omission — tracking artifact download

REQ-007 and the public read-method table explicitly require
`download_artifact(run_id, logical_path, destination, optional exact_artifact)`
returning existing DownloadOutcome. TS `Experiments` ends at `listArtifacts`
(`index.ts:4547–4550`); its native facade also lacks the method. Existing Cards
download is a separate owner, not a tracking convenience. The primary reviewer
independently owns the consolidated cross-language finding and correction; this
report adds no second remediation item for the same missing capability.

## TDD and limits

Behavioral green evidence does not erase the recorded TDD violations. TASK-004
records one initial Python/TS missing-wrapper RED followed by scenarios 1–5
implemented together rather than per-scenario RED. TASK-004A records type/native
fixture RED but the added TS journey boundary assertions after production fixes.
Those later assertions are regression proof, not test-first history.

I did not rerun broad suites, package builds/generation/packing, paid providers,
benchmarks, or non-Linux platforms. Existing built SDK/native outputs were used
for fresh checks; the source revision was rechecked and remained the candidate.
No new security/tenancy/storage owner was introduced by the TS projection; those
shared owners and their required proof remain with the primary/shared reviewers.
