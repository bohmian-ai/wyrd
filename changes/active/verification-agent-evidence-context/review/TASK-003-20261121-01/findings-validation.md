# TASK-003 independent findings validation

Recommended verdict: **FIX_REQUIRED**. TDD compliance: **VIOLATED**, separately.

Subject: base `9ab076082308055da7bba61f51460350adfdb175`, candidate `c1119d57e2fa4e722e08f0fe4c9d801157722bba`; approved SPEC-verification-agent-evidence-context revision 6; original `tasks/TASK-003-experiment-tracking-core.md`. Reviewed the actual three-dot diff, reports and candidate source without modifying the subject. HEAD remained the candidate. No CodeGraph directory exists. This is a fresh validator, separate from all discovery reviewers.

## Validation scope and evidence

Read all four selected reports: behavior, invariant, domain and repository. Independently traced their proposed findings through producers, shared owners, consumers and assertions; checked the assigned spec requirements and appendices, root/nested AGENTS, relevant architecture, TESTING and maintainer/agent-surface rules. The selected specialists cover the material lifecycle/recovery, persistent-data/security and cross-tier projection boundaries. The primary retains general behavior and search coverage. Separate system and maintainer reviewers are unnecessary: lifecycle recovery is explicitly in the invariant assignment, shared outbox durability is in domain, and primary/repository assess concrete owner shape and reuse. No selected report is missing.

The execution record in `verification.md` distinguishes independently reproduced results from implementation claims: six client writer tests, six real Rust journeys, six server projection/order tests, and focused HTTP, MCP and CLI journeys pass. I inspected the actual assertions supporting them. Existing C6/C7 and format/lint/dependency/tenant/codegen/docs/SDK checks remain candidate-bound implementation evidence rather than new review executions. They support the covered structural and ordinary behavioral cases; none exercises the retained counterexamples below. No new blocker was discovered by this validator, so no additional independent discovery pass is needed.

## Proposal dispositions

| Proposal | Disposition | Retained ID / reason |
|---|---|---|
| B-1, search cutoff | CONFIRMED | FIND-TASK-003-1; source limits before required filters/order, silently exhausting the result |
| B-2, name cursor | CONFIRMED | FIND-TASK-003-2; cursor omits resolved identity and continuation resolves the name again |
| B-4, predicate contexts | CONFIRMED | FIND-TASK-003-3; `find` precedes comparison despite explicit any-context contract |
| B-3 and INV-1 | REVISED | Consolidated in FIND-TASK-003-4, same admission defect |
| INV-2, description | REVISED | Included in FIND-TASK-003-4, same before-enqueue boundary with a distinct missing validation case |
| DOMAIN-1, contradictory UID | CONFIRMED | FIND-TASK-003-5; both metric membership and query resolution ignore supplied UID |
| DOMAIN-2, split acknowledgement | CONFIRMED | FIND-TASK-003-6; a concrete accepted configuration and valid multirow input reach false success |
| B-5, Rust interface | REVISED | FIND-TASK-003-7; retain only task-owned core accessors and borrowed plural calls; sampler extension stays excluded |
| REPO-1, refusal contracts | REVISED | FIND-TASK-003-8; factual response/error documentation mismatch plus bounded served-contract proof, not a runtime rejection defect |
| REPO-2, path attribute | CONFIRMED | FIND-TASK-003-9; explicit mandatory structural rule, deletion of one redundant attribute suffices |

No proposal is retained merely because multiple reviewers agree. The source traces below independently establish each. There are no rejected proposals creating remediation work.

## Validated findings

### FIND-TASK-003-1 — INCORRECT: matching and ranking exclude older eligible Runs

Authority: REQ-007 bounded paging, filters, explicit latest/best ordering; public query appendix. Locations: server `components/experiments/service.rs:60-65,1239-1247,1252-1364`; SQL `queries/experiment_runs.rs:84-94`.

Starting state/trigger: one Experiment has 1,001 Runs. The oldest-started Run alone matches a parameter, has the best requested metric, or completes last after a long training operation. Search for that match/ranking. Expected: it is discoverable and correctly ranked, and bounded pages can enumerate matching history. Actual: SQL selects only 1,000 newest starts before parameter/metric/source/label filtering and requested ordering. Neither the result nor its cursor can reach the omitted Run; `next_cursor=None` reports false exhaustion. This is a functional false negative/wrong-result defect, not an unspecified performance preference. The implementation comment acknowledges it, but no approved total-history cutoff exists. The small existing search journey cannot establish this guarantee.

Smallest correction: correct the existing search/query owners so filtering/ranking/paging covers eligible history with bounded resource use. Do not replace bounded paging with an undocumented history cap, unbounded allocation or a new product limit. Closure: focused real search journey crossing 1,000 candidates with an older-only match, older winning rank and complete page enumeration; internal selection tests may support it.

### FIND-TASK-003-2 — INCORRECT: named continuation reselects Experiment version

Authority: REQ-007 cursors retain query and Experiment identity; `spec.md:617` resolves a name once per query/cursor. Locations: service `SearchPosition:303-309`, `search:1170-1211,1344-1364`.

Starting state/trigger: page one selects Active V1 by name and returns a cursor; V2 becomes latest Active before page two. Expected: continuation stays on V1; a fresh search may choose V2. Actual: cursor stores only unresolved-query digest and last Run UUID; every continuation resolves the name anew. It searches V2 and fails to find V1's last Run, returning invalid cursor, or returns empty if the name no longer resolves. Existing tests use exact selection and changed-query rejection, not this supported publication sequence. Result: ordinary version publication interrupts an otherwise valid historical read.

Smallest correction: bind the existing cursor to its initially resolved exact Experiment and reuse it, preserving query validation and tenant/permission decisions. Closure: real journey publishes V2 between V1 pages, continues V1, then shows a fresh search selects V2. No snapshot-of-all-changing-results guarantee is added.

### FIND-TASK-003-3 — INCORRECT: metric predicate checks only the first context

Authority: REQ-007 and public appendix `spec.md:615-616`, explicitly any context for an unqualified predicate. Locations: service `search:1283-1307`; history `histories:552-559` orders separate series by name/model/data.

Starting state/trigger: a complete Run has unqualified `auc=0.1` and latest `auc=0.9` for associated Model M; search unqualified `auc > 0.8`. Expected: match because M's latest series satisfies the predicate. Actual: `latest` uses `.find` before comparing, picks the first series (`None` context sorts first), and rejects the Run on 0.1. UID ordering similarly chooses one of multiple Model contexts. Existing search fixtures give one series per metric and cannot detect this. Result: an unrelated series hides a valid result.

Smallest correction: compare against any latest series matching the predicate's supplied context constraints, retaining AND across predicates and false for absent metrics including `ne`. Keep metric sort behavior separate; this does not add a best-across-context sorting policy. Closure: focused real search with multiple same-name contexts, qualified/unqualified passing and failing predicates and absent metric.

### FIND-TASK-003-4 — INCORRECT: invalid recording inputs enter and poison the writer queue

Authority: REQ-003 invalid associated references fail before enqueueing; REQ-004 recording validation before enqueueing; REQ-005 validated bounded logging; REQ-007 description updates. Locations: client `experiments.rs:457-479,509-522,558-562,582-584`; spec `Metric::validate:405-420`, `RecordRunRequest::validate:710-711`, `bounded:1212-1219`; server `record:809`, `recorded:992-1002`.

Starting state/trigger A: queue a valid metric on a running Run, then log a well-formed exact Model/Data context never associated with that Run. Expected: synchronous refusal without queue mutation; valid records remain deliverable; associations already queued on the handle are immediately usable and accepted associations remain usable after resume. Actual: the client checks only shape/kind, stores no association membership and enqueues the invalid metric. The server later rejects its entire batch, saves delivery failure and prevents successful end. The real journey `experiment_tracking.rs:762-773` explicitly asserts the wrong local-success/late-failure behavior; a passing rerun corroborates that assertion, not compliance.

Starting state/trigger B: call `set_description(Some(empty_string))` or pass over 4,096 characters after valid records. Expected: synchronous input refusal under the common description contract and no queue mutation. Actual: setter directly enqueues; only server request validation refuses the containing batch. Valid co-batched records are also lost to failed delivery. Existing invalid-record tests omit this setter case.

Smallest correction: complete admission at the existing shared Rust writer using common validation. Retain known accepted/locally queued contexts, seed resumed handles from authoritative associations, and validate descriptions before mutation using the existing contract. Preserve server validation, queue bounds and synchronous enqueue; no logging-time network round trip, language-specific duplicate engine, lease or ledger. Closure: immediate exact-error refusal with unchanged queue and subsequent valid delivery/end, valid queued/delivered/resumed contexts, and empty/oversized description refusal. Use focused writer tests plus the real Rust recording journey; update the journey currently asserting late rejection.

### FIND-TASK-003-5 — INCORRECT: supplied exact UID is silently retargeted

Authority: REQ-003 exact associated references; REQ-007 exact association/context/source filters; CardRef identity with optional UID. Locations: service `context:907-916`, `uid:1142-1146`, compared with existing `linked:450-455`; consumers `recorded:992-1002`, staging and `search`.

Starting state/trigger: associated Model A has tuple kind/name/version and UID A; caller supplies that tuple with well-formed UID B as metric context or an exact query filter. Expected: no recording is accepted as A and no query silently treats B as A; omitted UID remains supported. Actual: context matching and query resolution compare/resolve only tuple and ignore supplied UID. Recorded metric is rewritten to A and returned with A's provenance, or an exact filter matches A. Association/start's `linked` already rejects the same contradictory UID, establishing the intended consistency rule. Existing tests do not cover the contradiction. Result: explicit lineage inconsistency is accepted and rewritten.

Smallest correction: preserve optional-UID consistency in the existing reference resolution and membership owners, reusing established checks rather than adding a registry. Closure: real recording with mismatched context UID refuses exact error and leaves history unchanged; exact Experiment/Model/Data/source query contradictions do not return A; omitted and matching UIDs still work.

### FIND-TASK-003-6 — INCORRECT: split recording reports success after partial Scribe rejection

Authority: REQ-002 failed drain cannot succeed, REQ-005 explicit delivery failure/no silent drops, REQ-009 accepted history ownership; Bifrost tracking-history authority. Locations: server `scribe_outbox.rs:1633-1653,1807-1834,1893-1915,2129-2138,2154-2182`; service `stage:572-598`.

Concrete supported trigger: configure `scribe.ingest_request_bytes=65,536` with otherwise valid geometry. Config validation checks nonzero/representability and its independent Scribe geometry; it does not impose a larger minimum. Submit one valid parameter batch with a small value followed by a string value larger than the ceiling. Parameter validation constrains name and finite float, not string value bytes. The quarter-ceiling frame budget splits the two rows; the first small stream can succeed and the oversized single-row stream is refused by `scribe/ingress.rs:78-82`. `ScribeRefusal::from_scribe:855-859` treats that refusal as terminal. This is a supported configurable boundary and input, not synthetic load.

Expected: a FencedRows operation succeeds only after all streams containing its rows succeed. Permanent partial rejection fails the waiter/drain; transient refusal retains retry without early success. Actual: all split streams carry the same owner index; `tally` takes that owner's only oneshot sender on the first successful stream. A later terminal rejection merely marks the owner lost; success cannot be revoked. `Tracking::stage` therefore returns success, the client discards its batch, and terminal end can succeed despite permanently missing parameter history. Completeness remains pending, which avoids false read-completeness but neither reports delivery failure nor recovers discarded input. The new multirow FencedRows reuses an acknowledgement branch previously used for single-row fences. No later document modifier, outer tally or lost-set check reverses the consumed sender.

Smallest correction: acknowledge a FencedRows owner only after all its split streams have succeeded through the existing outbox, retaining stable batch identities and nonblocking audit behavior. Do not introduce another delivery subsystem. Closure: focused outbox test using current fixtures and small configured frame budget proves first-success/later-terminal and first-success/later-transient refusal never acknowledge early; focused real recording seam/journey proves permanent partial rejection cannot produce successful completion. No broad fault campaign is needed.

### FIND-TASK-003-7 — MISSING: approved core Rust access path and borrowed batches are absent

Authority: public tracking appendix `spec.md:521-535` under REQ-001/003; TASK-003 owns shared Rust client/core SDK. Locations: client `client.rs` inherent impl; `experiments.rs:422-433,482-490,509,539-542`.

Starting state/trigger: a Rust scientist uses `client.experiments()`, reads handle `run_name`/`status`, or passes an already-owned `&[Metric]` / `&[Parameter]` to plural logging as specified. Expected: the approved calls compile without transferring the caller's batch. Actual: no experiments accessor exists; callers must discover `Experiments::connect_with`; the handle exposes only Run ID and Experiment; plural methods require owned iterator items, which borrowed slices do not satisfy. Existing journeys use that alternative access path and owned arrays. These are explicit public promises, not a preferred coding style.

Smallest correction: expose the core accessor/metadata on existing owners and support borrowed typed plural batches with ownership acquired only as needed by the bounded queue. Closure: focused Rust journey uses the approved access path and borrowed batches; compile-time usage proves their signatures and read-only metadata. Exclude hardware sampling and `record_hardware` implementation, publication helpers and Python/TypeScript wrappers assigned to TASK-004. No new facade or recording engine is required.

### FIND-TASK-003-8 — INCORRECT: published refusal contracts disagree with runtime

Authority: TASK-003 shipped errors/schemas/docs; agent-surface guide requires served OpenAPI proof; `docs/src/content/docs/api/openapi.md` promises each operation declares its returned Wyrd codes. Locations: routes `experiments/routes.rs:46-53` and sibling extractor operations; shared `http/error.rs:115-120`; MCP `mcp/experiments.rs:212-214`; CLI reference `experiment-commands.md:47`; client `experiments.rs:155-157`.

Trigger A: HTTP start contains unknown `flush` field. Expected: canonical rejection accurately declared in the operation contract. Actual: HTTP journey `experiment_tracking.rs:82-87` proves 400 `WYRD_SPEC_400_VALIDATION`, while new OpenAPI operations omit 400 and only declare tracking-input 422. Independent inspection of OpenAPI modifiers confirms they alter authentication/media types, not add missing responses. Trigger B: repeat terminal end. Runtime same-status end succeeds and different status returns STATUS_CONFLICT; MCP/client docs describe RUN_CLOSED, and CLI's blanket terminal-end refusal contradicts both runtime and its own specific conflict row. Result: agents following advertised recovery/error contracts are misdirected.

Smallest correction: correct the bounded refusal projections at their existing owners without changing runtime rejection semantics; regenerate machine-readable docs. Add a focused served-document assertion tying tracking's actual refusal status/code to the operation, under the existing OpenAPI contract suite/runner. The task's C1-C9 and listed checks contain no served-document execution, and the unchanged contract suite has no tracking-specific runtime/refusal assertion. That gap needs focused executable proof, not a guide page or new product requirement.

### FIND-TASK-003-9 — VIOLATION: new CLI module uses forbidden path attribute

Authority: TESTING Layout explicitly prohibits `#[path]` attributes. Location: `crates/wyrd/wyrd-cli/tests/cli.rs:7`, newly added in the reviewed diff.

Trigger: integration target registers the tracking journey. Expected: native module registration. Actual: redundant `#[path = "experiment_journey.rs"]` is added. Cargo declares this file as the crate root with autotests disabled, so native resolution reaches the same sibling; no duplicate execution is alleged. This is a mandatory structural-rule violation with a one-line correction, not a subjective request to reorganize the CLI tree.

Smallest correction: delete only the new redundant attribute and retain the journey/target; exact CLI journey still selects and passes. No unrelated attribute cleanup is required.

## Reconciled coverage

The canonical reconciled acceptance matrix is in [verdict.md](verdict.md#reconciled-acceptance-matrix). I checked that its requirement/scenario rows and finding references faithfully carry this validation; the matrix is not duplicated here.

## Limits and excluded concerns

TDD remains **VIOLATED** for scenarios 2-4 and portions of 5. Mutation checks and these GREEN reruns strengthen assertions without establishing historical RED. Scenario 1's original failure text is not retained; do not reconstruct it. No production churn or historical process remediation is requested.

No tracking guide is required by this task's governing behavior; reference coverage is evaluated on its actual claims. Rejecting old authored Experiment membership/summary fields agrees with architecture. Projection tests beside server-owned SQL execute the actual SQL and decoder; the real journeys cover their Bifrost/catalog dependency and make moving them into redux unnecessary. Final-drain exact attempt count is a private policy; its disclosed mutation limit does not create a blocker. Hardware sampling, publication conveniences and Python/TypeScript recording ergonomics remain TASK-004 scope.

No broad aggregate, benchmark or new fault injection was executed by this validator. Source-proven counterexamples remain uncorrected, and passing existing tests do not cover them. No speculative redesign, optional refactor or new product limit is retained.
