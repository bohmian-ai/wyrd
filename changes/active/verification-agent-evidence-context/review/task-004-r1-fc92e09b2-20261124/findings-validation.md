# TASK-004-R1 independent remediation validation

**Behavioral verdict: FIX_REQUIRED.** Six prior findings close. FIND-TASK-004-3
remains open at the required partial-failure boundary of the corrected TypeScript
multi-batch implementation. This is an incomplete correction of an existing
finding, not a new requirement or a new finding ID. **TDD: VIOLATED**, separately.

## Immutable subject and procedure

- Prior candidate/base: `d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`.
- Candidate: `fc92e09b240376abe909276141663b95d487f7b2`.
- Cumulative original base: `cebcf868973965e9d22880b7dfc973dd32711fcb`.
- Reviewed the actual 11-commit remediation diff (20 files), original TASK-004,
  prior full verdict/validated findings and relevant source-backed reports, and
  the committed TASK-004-R1 task/evidence. Unchanged coverage is carried forward
  only where this diff does not invalidate its producers, consumers or proof.
- Authority: approved working spec revision 11, unchanged TASK-004 revision-10
  assignments and REQ-001–009/public appendix; root and Python/TS AGENTS;
  spec-driven development; TESTING; maintainer style; owning Experiment/Artifact,
  Bifrost tracking/durability and security current-authority/permission contracts.
  Candidate-tracked historical spec and unrelated dirty authority edits are
  distinguished from implementation. No authority was edited for this review.
- CodeGraph preceded source tracing. Source, callers, native/public declarations
  and actual journey assertions were inspected rather than accepting the task's
  completion claims. HEAD and reviewed source stayed at the candidate.
- `fc92e09b2` additionally wraps Python imports; this is formatting only, so the
  recorded behavior runs at `ad7ad3cf2` remain applicable to the candidate.

One fresh remediation validator covers prior closure and affected shared/PyO3/
N-API boundaries, as the skill's remediation default requires. The only material
unresolved question received a separate independent source check in
[focused-multibatch-validation.md](focused-multibatch-validation.md), followed by
this validator's real SDK/server/Postgres reproduction. No SQL/authorization
owner, new server topology or UI workflow is introduced. Separate whole-task,
SQL/security, repo or process-recovery reviews would duplicate unchanged prior
coverage; the changed Cards materializer, shared sampler and language boundaries
were checked directly. No reviewer validated its own newly retained proposal.

## Prior finding closure matrix

Numbers abbreviate `FIND-TASK-004-<n>`. PASS is closure of the stated branch, not
an assertion that arbitrary untested inputs are supported.

| Finding / existing authority | Implementation and inspected assertions | Execution and disposition |
|---|---|---|
| 1 / REQ-007 | Shared `Experiments::{download_artifact,recorded_artifact}` (`experiments/mod.rs:324–397`) pages exact-path current/history associations and checks optional kind/name/version/UID before reusing `Cards::download_card_artifacts`. Existing materializer retains bounded verified transfers and staged destination replacement; original public Cards method remains feature-gated and returns unit. Python native registration/exports/stubs and TS native/public methods project this owner. All three new download journeys compare current/prior/replaced and directory bytes/counts, refuse missing/prefix/nonassociated selections, unknown/foreign Runs and denied credentials, and assert no new Run associations or refused destination. | Recorded real Rust/Python/TS journeys; fresh Python download journey PASS. **PASS, closed.** |
| 2 / REQ-003 | Python `PyMetric::{input,inputs}` and `PyParameter::{input,inputs}` now call existing `plain` before PyDict dispatch (`src/experiment.rs:350,401,493,519`). Existing managed journey adds all four MappingProxyType forms and exact readback, plus invalid fields/nonfinite/name and all-or-none refusal assertions. | Fresh real Python managed-input journey PASS. **PASS, closed.** |
| 3 / REQ-006 | TS `table_batches` reads every nonempty Arrow batch or one typed empty batch; native `log_table` loops through shared append (`native/src/experiments.rs:651–681`). Publication journey checks two actual batches, exact values/nulls, one output and correct end total; empty table registers. However the loop loses the whole-call partial-failure state described below. | Recorded two-batch happy-path journey PASS. Fresh real TS negative reproduction returns 413 on batch two, then `end()` returns finished. Separate focused source validation CONFIRMED. **FAIL, remains open.** |
| 4 / REQ-006 | Shared `ExperimentRun::log_plot_file` (`publish.rs:185–198`) asynchronously reads then reuses existing image/path/publication validation; TS `logPlot(string)` routes to it. Rust publication journey adds PNG and JPEG file input, byte/file identity and missing/text/mislabeled/unsupported-extension refusal with no malformed publication. TS adds file route/refusals; Python conversions remain unchanged. | Recorded real Rust/TS publication journeys pass. Fresh TS package build/import check passes. **PASS, closed.** |
| 5 / REQ-005/008 | Shared sampler `record` (`hardware.rs:307–335`) preserves every refused measurement as a deduplicated producer/measurement/reason limitation. `queue_hardware_state` (`mod.rs:1406–1410`) retains one replacement state slot beyond ordinary record admission, so a full queue cannot discard the final outcome or initial enabled state. Existing failed-delivery branch still fails end; sampling remains optional/nonfatal. New unit fills capacity and inspects limitations; new Rust journey fills actual queue, reads limitation and counts every accepted metric through Bifrost. | Fresh exact shared unit is in 21/21 PASS slice; recorded real Rust saturation and ordinary hardware journeys pass. Language wrappers reuse this same sampler without new sampling lifecycle. **PASS, closed.** |
| 6 / REQ-006 | New shared `TableData` owns portable scalar/null validation and Arrow decoding (`experiments/table.rs`); ordered unique names, row widths, homogeneous/inferred numeric types and explicit ambiguous typing are covered. Python TableData/_convert/schema path and TS TableData/schema IPC use that owner; typed native branches are preserved. Actual Rust/Python/TS journeys read typed ordered values/nulls and terminal totals, including explicitly typed all-null/empty outputs; negative inputs are refused before binding. Four pure tests cover malformed/inferred/ambiguous/explicit schemas. | Fresh shared units and real Python portable journey PASS; recorded Rust/TS portable journeys pass. **PASS, closed.** |
| 7 / REQ-002 | Native Python finish (`src/experiment.rs:1258–1270`) and TS end (`native/src/experiments.rs:772–779`) retain the shared Experiments only after successful end and reuse server-owned `end_run`. Writer/drain remains one-shot; failed first drain cannot populate replay state. Python/TS actual journeys compare identity/status/ended_at on repeat, require STATUS_CONFLICT for another status and closed writes, and preserve one metric; failed-drain scenarios now require another end remain closed and durable Run remain running. | Fresh real Python repeated-end and failed-drain journeys PASS; recorded TS equivalents pass. **PASS, closed.** |

REQ-001/004/009, prior ordinary query/read value projections, original docs/examples
and unchanged negative paths retain the prior source-backed acceptance evidence.
Changed output/sampler/end seams were specifically rechecked above. The only
remaining failed requirement is REQ-006 at finding 3; this review does not restart
discovery across unrelated unchanged areas.

## Retained finding

### FIND-TASK-004-3 — INCORRECT — later Arrow-batch refusal permits finished completion

**Validation: REVISED, remains open.** The original unsupported multi-batch input
now works on the happy path. The correction omits the existing finding's required
partial-failure/completion preservation. The independent focused check confirms
the cause, and a real native SDK/server/Postgres reproduction establishes the
observable result.

**Authority:** REQ-006 explicitly states accepted batches survive partial failure,
which remains explicit and cannot silently become successful finished completion.
The owning `architecture/bifrost-design.md` tracking contract repeats that failed
delivery cannot silently report finished completion. The prior finding and R1
closure explicitly preserve these semantics; no new promise is introduced here.

**Location:** `sdks/wyrd-sdk-ts/native/src/experiments.rs:668–677`; consumed shared
`crates/shared/wyrd-client/src/experiments/mod.rs:1009–1040` and `:1196–1226`.

**Supported start/trigger:** a same-schema two-batch Arrow Utf8 Table contains one
small first row and one oversized singleton in its second batch. The first batch
is accepted and its rows reported. The second exceeds the client's existing
frame ceiling and is definitively refused with
`WYRD_CLIENT_413_PAYLOAD_TOO_LARGE`. The scientist catches that append error and
then calls end, as ordinary cleanup can do.

**Expected:** accepted first-batch rows remain; the partial-delivery failure stays
explicit at completion, so end cannot claim finished success. No whole-call
rollback, atomicity or replay is required.

**Actual/cause:** each native loop iteration is a separate shared `log_table`
call. The shared owner tracks accepted slice offset only inside one call and
marks its writer failed after a refusal only when that local offset is positive
or the error is not a definitive refusal. On the second call, offset is zero;
413 is a definitive refusal. Native `?` returns its error but discards knowledge
that a preceding batch in the same public call was accepted. The writer has no
failure state, so explicit end drains and returns finished. Existing intra-batch
slice logic protects the same invariant, but cannot see the new outer batch loop.
The disclosed missing fault test therefore exposes a concrete implementation
defect, not merely a request for more testing.

**Real reproduction:** after normal repository Postgres/migration setup, actual
SDK output on the candidate was:

```text
batches 2
append error WYRD_CLIENT_413_PAYLOAD_TOO_LARGE 413
end finished
```

Reconstructable review command (no subject source or fixture changed):

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && node --input-type=module' <<'JS'
import { startTestServer } from '@wyrd/testing';
import { WyrdClient } from 'wyrd-ai';
import { Table, Utf8, vectorFromArray } from 'apache-arrow';
const server = startTestServer({});
process.env.WYRD_SERVER_URL = server.baseUrl;
process.env.WYRD_GRPC_URL = server.grpcUrl;
process.env.WYRD_API_KEY = server.apiKey;
delete process.env.WYRD_ACCESS_TOKEN;
delete process.env.WYRD_WORKLOAD_TOKEN;
try {
  const experiments = WyrdClient.connect().experiments;
  const run = await experiments.startRun({experiment:'r1-partial-probe'});
  const first = new Table({value:vectorFromArray(['accepted'],new Utf8())});
  const second = new Table({value:vectorFromArray(['x'.repeat(5*1024*1024)],new Utf8())});
  const table = first.concat(second);
  console.log('batches', table.batches.length);
  try { await run.logTable(table,{name:'rows'}); console.log('append accepted'); }
  catch(error) { console.log('append error',error.code,error.status); }
  try {const summary = await run.end(); console.log('end',summary.status);}
  catch(error) {console.log('end error',error.code,error.status);}
} finally {server.shutdown();}
JS
```

This used the real WyrdTestServer, native addon, shared writer and repository
Postgres. It generated only a bounded input, not synthetic host load. Source
inspection establishes the preceding accepted append/report; the probe did not
separately query its rows. The durable-row preservation and refused-completion
closure must both be asserted in remediation.

**Smallest correction:** preserve the existing shared owner's knowledge of
partial acceptance across the public multi-batch call. Route failed completion
through the same writer failure/end semantics that already protect partially
delivered slices. Keep a first-batch definitive refusal recoverable, preserve
accepted earlier rows, one binding/layout/count ownership, typed empty input,
ordinary retries and no atomicity promise. Do not add a second TS lifecycle or
rollback engine. Private helpers/control flow remain implementer-owned.

**Closure:** a real TS SDK/server journey sends a valid first batch followed by a
deterministically refused later one. Assert the explicit append error, exact
accepted first rows/counts, refusal of successful finished completion after the
error is caught, and no duplicate/retracted rows. Preserve the existing successful
two-batch/RecordBatch/typed-empty cases and first-refusal behavior. A bounded
negative shared test may supplement the actual language journey.

## Disclosed choices and gates

- Missing logical output/nonassociated exact Artifact uses existing experiment
  422 validation; no specified experiment Artifact-not-found code exists. Unknown
  or unreadable Run remains 404 and existing Cards/storage denial/transfer/integrity
  errors propagate. Actual journeys exercise this supported boundary. No new
  catalog entry is required by the settled contract.
- Ungating the private Cards materializer makes its existing verified download
  path available to the first-class Rust SDK; the public internal Cards method
  is unchanged. No new credential, auth bypass, transport, staging or atomic
  replacement implementation was added.
- TS portable nonfinite JSON refusal uses the existing shared strict-JSON 400
  code; exact unsafe int64 values use supported Arrow input. Neither contradicts
  a specified TableData-specific code or bigint-cell promise. Typed Arrow and
  existing parameter int64 promises remain available; no extra defect retained.
- No dependency, wire schema or generator changed, so missing codegen execution
  is not independently a contract-projection blocker. Generated native declarations
  changed legitimately through the existing napi path. The review ran check:deps
  and package build/clean import successfully rather than retain an avoidable
  execution gap. Other recorded narrow format/lint/type checks remain evidence.

## Execution evidence and limits

Fresh during this review:

1. `mise exec -- cargo nextest run --locked -p wyrd-client --features internal
   --lib -E 'test(/^experiments::/)'`: **21/21 passed**, 291 skipped, including
   portable conversion, saturation limitation, final sample and shutdown tests.
2. `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run
   db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q
   -m integration tests/integration/test_experiment_tracking.py -k "managed_trial
   or portable_rows or recorded_artifact or ending_a_handle or failed_drain"'`:
   **5 passed, 5 deselected**, 13.02s; both migration prerequisite tests pass.
3. `mise run check:deps`: PASS, including its inline-source boundary test
   (`65d35938-a19f-4d51-8b38-d6ad049322d9`).
4. `mise run ts:pack:check`: PASS; cached native/facade build and clean packed
   package import. Tracked generated declarations remain equal to candidate.
5. The real TS negative probe above reproduces retained finding 3; both managed
   migration tests also pass for that isolated lifecycle.
6. HEAD and tracked product-source diff rechecks, plus `git diff --check`: clean
   relative to candidate for reviewed code; existing dirty authority/packet edits
   were preserved.

Recorded implementation evidence at ad7ad3cf2 (transfers across formatting-only
fc92): six Rust journeys, seven selected Python journeys, ten TS experiment cases
and 25 shared units, plus listed format/lint/type/napi checks. Actual assertion
bodies were inspected. This review did not rerun every listed Rust/TS journey,
all broad gates, codegen, or production-wheel boundary builds. Python existing
native module was used; TS pack task rebuilt the current native/facade. No
dependency feature/config changes invalidate the prior wheel boundary evidence.

Only Linux x86_64 is executed. Prior task records explicitly accept portable
source reuse without separate macOS/Linux arm64 runs; no multi-platform execution
claim is made. No benchmarks, paid providers, artificial host load, product edits,
commits, merge, push or deployment were performed. Added waits remain explicitly
awaited SDK publication/download/end work; no verification/gateway/Oracle/Scribe
hot-handler wait or new server storage/permission owner is introduced.

## TDD and convergence

TDD is **VIOLATED** for code-first download, TableData, Rust plot-file journey
and full-queue journey. Reported RED for mappings/repeated end, TS multi-batch/
plot-file cases and the saturation unit is distinct. Later mutation checks
strengthen assertions but do not establish test-first history. No retrospective
RED or churn is demanded. Existing earlier TASK-004 process deviations remain.

This is the first remediation review of the full task's seven findings. Six close;
one correction fixes the happy path but misses the already-required partial-failure
completion boundary. That is incomplete closure, not an expanding expectation,
and does not call for another full discovery round. Return one focused R2 task
for FIND-TASK-004-3; all unchanged validated closure evidence can carry forward.
