# TASK-005-R2 independent remediation validation

Behavioral recommendation: **FIX_REQUIRED**. The original null/empty-leaf zero-charge case is corrected. **FIND-TASK-005-6 remains open** for the same retained-representation invariant: invalidating a registered view releases its charge while a concurrent evidence reader still owns the units. Findings 1–5 remain closed.

## Subject, scope and authority

Candidate `48115fed52fe1dbb4982e65c3eb1952a7d766a0d`; prior reviewed candidate `3c0d28fc362605c0db5f7a4d05e4904b9bfc902a`; cumulative base `89d9638d4986d8ed833bfc99cd4ce28007afdb8b`. Reviewed `git diff 3c0d28fc3 48115fed5` directly. The prior candidate is an ancestor, so no patch-correspondence reconstruction is needed. Production changes are limited to `Workspace::extract` and `ExtractedView` documentation, with one new Workspace test and one corrected accounting expectation; other changed files import prior review/remediation records.

Authority is approved SPEC-verdict-response-mapping revision 7, REQ-015–020, the original TASK-005 and its R2 remediation, root AGENTS, `changes/spec-driven-development.md`, `TESTING.md`, `agent_docs/{index,rust,maintainer-style}.md`, architecture authority map, and owning workspace/evidence/hosted-resource sections of `architecture/wyrd-design.md`. No nested AGENTS governs the changed server path. CodeGraph was consulted before source tracing. Pre-existing uncommitted design work was excluded from authority and left untouched.

Independent scope covered extraction's producer/admission/staging path, shared materialized-unit accounting, registered view and reader ownership, write/digest invalidation, read/search consumers, hosted dispatch/tracked blocking work, ByteLedger refusal/release, changed assertions, candidate-owned execution records and unchanged prior acceptance evidence. No source, configuration, dependency, export, generated contract or SDK projection was changed by this reviewer. The independent focused lifetime check is recorded in [lifetime-validation.md](lifetime-validation.md); the orchestrator records reviewer assignments and specialist selection in the verdict.

## Prior closure and carried evidence

`Workspace::extract` at `workspace.rs:1993–2007` now calls the existing `held` owner, moves its units and charge together into `ExtractedView`, and admits that charge before `persist_noclobber`. `held` at `:1842–1856` counts each Unit, owned slot, text and JSON pointer. The prior text-only zero-byte counterexample is therefore closed without a new resource owner or policy. Failure drops the temporary file and unregistered view before publication.

The new test at `workspace/tests.rs:916` proves nonzero retained bytes for ten null/empty leaves, original `/0`–`/9` coordinates, no extra charge from a registered reader, inability to reuse the view's room while registered, workspace release and Busy/no-output/no-view refusal when retained admission cannot fit. The existing extraction-budget test at `:843` retains its temporary-memory, scratch, cleanup and release assertions with the corrected representation expectation. Both independently pass. The new reader is a temporary dropped at the end of locator collection (`:939–947`); workspace release is tested after that reader is gone. Those assertions do not prove the concurrent invalidation lifetime below.

FIND-TASK-005-1 through FIND-TASK-005-5 remain **CLOSED** on the prior source-backed validation: canonical five-provider example/mock, named-Verdict schema gate, traversal-cut reporting, input-unit lifetime and truthful tool/reference documentation. None of their code or governing contracts changes in R2. Prior connected SDK/engine/provider/result-inspection evidence therefore remains applicable; the independent input-unit and extracted-page/freshness regression reruns also pass. No unrelated original area is reopened.

## Reconciled acceptance matrix

This single matrix retains the original requirement/scenario mapping and prior source-backed rows. It records acceptance; it adds no obligations.

| Requirement / original scenarios | Implementation, assertions and execution evidence | Result |
| --- | --- | --- |
| REQ-015 / 9 | Carry forward the prior validated canonical smoke/example and shared mock closure, real-photo/five-provider assertions and recorded mock/live/affected-consumer passes. R2 changes none of these owners. | **PASS** |
| REQ-016 / 2, 4–5 | Carry forward authoring/boolean projections, native-transform refusal and engine accepted-count enforcement, with connected requiredness assertions. No relevant declaration/result contract changes. | **PASS** |
| REQ-017 / 1–3 | Carry forward exact ready/line-2 optional regression, accepted/rejected classification, whole-source/mixed/negative cases and transient infrastructure-error proof. Engine and reader classification policy is unchanged. | **PASS** |
| REQ-018 / 4–5 | Carry forward SDK/HTTP/MCP, retained outcomes, UI inspection and generated/prose projection evidence. R2 changes no public wire, schema, persisted result or generated projection. | **PASS** |
| REQ-019 / 6–7; R2 closure observations 1–3 | Prior connected workspace/provenance/selected-visibility/traversal evidence remains valid. R2 producer sizing, original JSON pointers, Busy/no-partial-output and release-without-readers assertions independently pass. Existing original-page/freshness regression also passes. Shared charge ownership across registered-view invalidation and live readers is still incorrect. | **FAIL**, FIND-TASK-005-6 |
| REQ-020 / 6, 8; R2 closure observation 2 | Carry forward named/raw specialization, attempt isolation, shown-only references, ID rejection/resolution and canonical recording proof. Resource budgets still govern the extracted units consumed to issue references; a live reader can lose its representation charge on invalidation. | **FAIL**, FIND-TASK-005-6 |

## Retained validated finding

### FIND-TASK-005-6 — VIOLATION: invalidating a view releases its charge before its retained readers

**CONFIRMED** by a fresh independent focused source check in [lifetime-validation.md](lifetime-validation.md). Retain the existing stable ID: this is incomplete correction of the original retained-memory ownership invariant, not a new product expectation or an R2 regression. R2 fixes the charge amount but leaves the charge's lifetime shorter than the allocation's lifetime on a supported concurrent path.

- **Requirement/authority:** revision 7 REQ-019–020 applies existing resource budgets to workspace evidence; `architecture/wyrd-design.md:2390–2396,2452–2455,2474–2478,2523–2527` requires shared accounting of retained memory and no capacity promised twice. R2 explicitly requires charging the complete retained representation while reachable and covering affected reader lifetimes. Existing tool concurrency is supported (`architecture/wyrd-design.md:2416–2419`), rather than requiring reads to exclude writers.
- **Location and ownership:** `workspace.rs:1805–1813` clones `ExtractedView.units` under the views mutex, retaining only its `Arc<[Unit]>`. `:1831–1834` returns it as `HeldUnits` with `_memory: None`. The sole representation charge stays inside the map's `ExtractedView` (`:680–687`). `Workspace::write` removes that entry at `:2162–2166`; digest-mismatch invalidation also removes it at `:1822–1829`. Dropping the entry drops ByteCharge and returns the full charge even if the cloned unit array remains alive.
- **Supported starting state/trigger:** a charged Agent workspace extracts a declared document. An ordinary evidence fs.read or fs.search obtains the registered units and starts consuming them. A concurrent fs.write replaces the extraction output and invalidates its registered view before that reader finishes. Actual hosted dispatch at `tools.rs:345–378` gives read/search no writer lock and gives fs.write the writers-only lock; `:441–455` runs the work on the tracked blocking pool. `read_evidence` at `workspace.rs:1483–1514` and `search_evidence` at `:1661–1683` keep their local HeldUnits across rendering/matching. Thus invalidation during consumption is supported and needs no fabricated public API.
- **Expected:** invalidation prevents fresh use of stale provenance while one charge continues to cover the shared unit representation until its last owner releases it. Existing readers must not duplicate the charge, and other work must not reuse those bytes early.
- **Actual/evidence:** the map-owned charge is released at invalidation; the consuming reader's cloned array, Unit values, strings and citation pointers remain live without a representation charge. ByteLedger can admit those same bytes for other work. A second reader detecting changed content can cause the same premature release while an earlier reader consumes its array. The new test has already dropped its reader before removing the workspace and cannot falsify this case. Passing functional freshness tests likewise do not assert memory ownership across invalidation.
- **Materiality:** concurrent tools are explicitly supported, and units remain live through real rendering/matching work. This omits the complete representation charge during that interval, not allocator-estimate overhead. No observed OOM, outage, cross-tenant leak or load measurement is claimed.
- **Smallest correction/proof:** keep the existing private Workspace view/reader and ByteLedger owners, but let every owner retaining the same unit representation retain its one admission charge for the same lifetime. Preserve writers-only serialization, original coordinates, freshness checks, already issued pinned references, Busy/no-partial-output behavior and extraction JSON. At the existing unit tier, keep a registered reader alive across invalidation, assert retained bytes remain unavailable, release the last reader and assert room returns; verify multiple readers share the charge and a fresh read cannot use invalidated provenance. Exercise the existing invalidation owners without broad journey rebuilds or a new quota/pool/configuration. No source change is demanded outside that ownership boundary.

## Verification and limits

Independent candidate-bound commands, run sequentially after inspecting source and owning mise tasks:

```bash
mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=verification::hosted::workspace::tests::extracted_views_stay_charged_for_their_units) | test(=verification::hosted::workspace::tests::extraction_charges_process_memory_and_scratch)'
mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=verification::hosted::workspace::tests::extracted_documents_cite_their_original_pages_while_unchanged) | test(=verification::hosted::workspace::tests::input_units_stay_charged_until_released)'
git diff --check 3c0d28fc3 48115fed5
```

Results: **2 passed** (nextest run `f6d84d80-47fb-4a69-ba4e-489427f563ae`), **2 passed** (run `3d465d02-c2e8-4a05-9102-3beee88cec60`), diff check clean. These are pure Workspace tests, requiring no Postgres. No reviewed source/test was edited to manufacture a reproduction; the retained lifetime defect is source-backed and separately independently validated.

Candidate-owned R2 records additionally report expected `0 held for ten units` RED before the fix, focused GREEN, 46 hosted tests through `scripts/postgres/with-test-postgres.sh`, format and lints. Those are inspected implementation records, not reviewer reruns. Original/R1 connected journey, provider and generated/documentation proof is carried forward only for unchanged paths. No new Postgres run, paid provider call, broad suite, format mutation, workspace lint or codegen run was launched by this reviewer. Full integrated qualification remains change-review work; this report is not a cumulative codegen certification.

R2 adds no IO or asynchronous wait and reuses existing synchronous charge/refusal/RAII. Prior wait inventory and explicit task-specific L1/retrieval-experiment waivers remain applicable. No generalized retrieval-quality or measured throughput claim is made.

TDD is separate: R2 records a credible expected behavioral RED/GREEN for its sizing correction; reviewer GREEN confirms current behavior, not historical ordering. The original task's recorded **VIOLATED** production-before-test history remains nonblocking under prior maintainer direction and is not erased. No retroactive RED or production churn is requested.

Convergence: R1 closed findings 1–5 and exposed this missed original defect. R2 corrects its sizing/admission case but incompletely fixes retained ownership. After these two unsuccessful remediation reviews, the next bounded scope is solely the shared representation/charge lifetime and focused invalidation/reader proof. No fix-induced regression or expanding behavioral expectation was found. HEAD remained the specified candidate; only this assigned report was written.
