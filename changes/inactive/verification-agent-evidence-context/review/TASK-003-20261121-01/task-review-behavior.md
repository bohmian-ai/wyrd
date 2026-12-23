# TASK-003 primary behavior review

Subject: base `9ab076082308055da7bba61f51460350adfdb175` to candidate
`c1119d57e2fa4e722e08f0fe4c9d801157722bba`; inspected using the actual
three-dot Git diff and candidate files. HEAD remained the candidate. No production
source was modified and no Cargo command was run by this reviewer.

Authority: approved `SPEC-verification-agent-evidence-context`, revision 6,
`spec.md` REQ-001–005, REQ-007, REQ-009 and public tracking/read/schema appendices;
original `tasks/TASK-003-experiment-tracking-core.md`; root AGENTS.md;
`changes/spec-driven-development.md`; `TESTING.md`; maintainer style;
`architecture/wyrd-design.md` Experiment; and
`architecture/bifrost-design.md` Experiment tracking history. Python/TypeScript
recording wrappers, publication helpers, and hardware production belong to
TASK-004. The specialist reports cover detailed lifecycle/recovery,
SQL/security/storage, and cross-tier projections/documentation independently.

## Navigation and proof inspected

`wyrd-spec/src/experiment.rs` defines typed records, request validation, query
shapes, statuses, and read projections. `wyrd-client/src/experiments.rs` exposes
the builder, writer, reads, and one-shot requests. HTTP routes and MCP tools both
call `Tracking` in `wyrd-server/src/components/experiments/service.rs`; the CLI
calls the same client HTTP transport. `history.rs` stages Bifrost rows and reads
them through the existing query owner. `wyrd-sql` owns registration statements;
`vala-bifrost-redux/src/tables/experiments.rs` owns the four built-in schemas.

Inspected the actual assertions of the six Rust experiment journeys, writer unit
tests, query projection tests, and HTTP/MCP/CLI journeys. Task evidence C1–C9 and
gate results are recorded execution claims supplied with the immutable candidate;
this reviewer did not rerun them or independently observe their command output.
The journeys use real server/dependency boundaries and check concrete identities,
values, status/completeness, retry row counts, and errors. They support their
covered cases, but do not cover the counterexamples below. The unassociated
context journey positively asserts the wrong enqueue behavior.

## Proposed blocking findings

### B-1 — INCORRECT: search silently excludes eligible Runs after 1,000 starts

- Requirement: REQ-007 searches and ordering with bounded **paging**, including
  exact filters and best/latest selection; public query appendix says searches
  return matching Runs and defines ordering. There is no total-history cutoff.
- Location: `service.rs:1239-1244`, `:1252-1322`, `:1344-1369`;
  `wyrd-sql/src/queries/experiment_runs.rs:90-103` (`LIST_SQL`).
- Starting conditions/trigger: an exact Experiment has 1,001 recorded trials.
  Its earliest-started trial is the only trial with parameter `depth=8`, or has
  the best metric, or finishes last after a long training run. Search that
  Experiment by that parameter, by best metric, or latest finished.
- Expected: the matching/first-ranked Run remains discoverable, and paging can
  enumerate all matches with bounded pages.
- Actual: SQL first orders by start time and limits to `SEARCH_SCAN=1_000`.
  Parameter/metric/label/source filters and requested sorting run only afterward.
  The older trial is absent even when it is the only match or the best/latest
  result. No cursor can reach it: continuation is computed only within the same
  truncated vector, and `next_cursor=None` claims the search is exhausted.
- Evidence: the constant's own comment (`service.rs:60-65`) acknowledges the
  behavior; the three-Run journey cannot falsify it. This is source-established
  incorrect behavior, not merely missing scale evidence.
- Consequence: scientists receive false negatives or select an inferior/older
  result from valid recorded history.
- Smallest correction: preserve bounded resource use at the existing search and
  query owners while applying selection/order to the full eligible history and
  continuing through it. Do not turn the implementation cutoff into a new
  product contract. Add a focused real-path journey crossing the candidate
  boundary with an older-only match, ranking, and page exhaustion assertions;
  smaller internal tests may pin the scan/projection mechanics.

### B-2 — INCORRECT: named search continuation loses its selected Experiment

- Requirement: REQ-007 “Cursors retain the selected query and Experiment
  identity”; public query appendix `spec.md:617` resolves a name once per
  query/cursor. `RunQuery.experiment` rustdoc repeats this contract.
- Location: `service.rs:303-312` (`SearchPosition`), `:1170-1185`,
  `:1197-1211`, `:1358-1369`.
- Starting conditions/trigger: search name `ranking`, with two matching Runs in
  latest Active version V1 and `limit=1`; retain its cursor. Declare a newer
  Active Experiment V2, then continue with the same query/cursor.
- Expected: the second page continues exact V1; a fresh explicit search can
  resolve V2.
- Actual: cursor stores only a hash of the unresolved query plus the last Run
  UUID. Every page resolves the name again using `get_latest_card_by_range`.
  V2 is searched, then the V1 UUID cannot be found, producing
  `WYRD_EXPERIMENT_422_INVALID_INPUT` instead of V1's remaining result. If the
  name no longer resolves, the early return can silently report an empty page.
- Evidence: no resolved Experiment identity is serialized or recovered;
  existing paging tests use an exact reference and test only changed sort.
- Consequence: ordinary version publication interrupts a valid historical read.
- Smallest correction: extend the existing search cursor to retain and reuse
  the initially resolved exact Experiment identity, preserving query checking
  and tenant/object authorization. A focused journey should publish V2 between
  V1 pages, continue V1, and show a fresh search selects V2.

### B-3 — INCORRECT: unassociated metric references enqueue and poison delivery

- Requirement: REQ-003 requires exact matching-kind Model/Data references
  associated with the Run, including associations queued earlier on the handle;
  invalid references fail **before enqueueing**. REQ-004 repeats pre-enqueue
  recording validation. Task scenario 4 explicitly says invalid inputs cannot
  enqueue.
- Location: `wyrd-client/src/experiments.rs:454-479`, `:509-526`,
  `:558-562`; `wyrd-spec/src/experiment.rs:405-421`;
  Rust journey `experiment_tracking.rs:762-773`.
- Starting conditions/trigger: open a Run, queue valid data, then log a metric
  using a well-formed Model reference never associated with that Run.
- Expected: that logging call fails synchronously; the rejected metric consumes
  no queue capacity and leaves accepted valid records deliverable. A Model/Data
  association queued earlier remains immediately usable, also after delivery
  and sequential resume.
- Actual: `Metric::validate` checks shape/kind but not association membership.
  The writer initializes no known context set and blindly enqueues the metric.
  The server later rejects the whole recording batch; the writer saves that
  error and stops delivery, so `end` fails and valid co-batched records do not
  arrive. The journey explicitly expects `log_metric` to succeed and only
  `end` to reject, contradicting the assigned promise.
- Evidence: direct caller-to-enqueue trace and the existing executable journey's
  assertion of the incorrect behavior; not a hypothetical malformed shape.
- Consequence: an input validation mistake stops unrelated accepted recording
  and surfaces only during asynchronous delivery or final cleanup.
- Smallest correction: keep known associated contexts in the shared Rust writer,
  initialized from authoritative start/resume information and updated by
  successful local association acceptance. Validate metric context atomically
  before enqueueing, preserving server checks and the queue bound. Test the
  rejected call, unaffected valid record delivery, queued association use,
  already-delivered association use, and resume. No network call on synchronous
  logging and no language-specific duplicate validator are needed.

### B-4 — INCORRECT: unqualified metric predicates inspect only the first context

- Requirement: REQ-007 context-aware finite metric comparisons; public query
  appendix `spec.md:615-616`: “An unqualified metric predicate matches any
  context of that metric”. REQ-005 defines latest independently per series.
- Location: `service.rs:1283-1293`, `:1304-1307`;
  `history.rs:561-567` sorts latest series by name/Model/Data.
- Starting conditions/trigger: one finished, complete Run has latest unqualified
  `auc=0.1` and latest `auc=0.9` in associated Model M context. Search for
  unqualified `auc > 0.8`.
- Expected: the Run matches because M's latest series value satisfies it.
- Actual: `.find()` chooses only the first name/context match, then tests its
  value. The unqualified series sorts first (`None` before `Some`) so `0.1`
  makes the predicate false and M's `0.9` is ignored. With two model contexts,
  UID ordering similarly decides which single value is examined.
- Evidence: the projection correctly retains separate series, but search
  reduces them prematurely. Existing search journey gives each Run only one
  series for a given metric, so all its predicates can pass despite this bug.
- Consequence: valid comparable results disappear based on an unrelated series.
- Smallest correction: at the existing predicate owner, test whether **any**
  latest series matching the supplied context constraints satisfies the
  predicate; preserve AND across predicates and false for absent metrics.
  Keep sorting semantics separate; no new best-across-context policy is implied.
  Add a focused real search/read journey with two same-name contexts and
  passing/failing qualified and unqualified predicates, plus a small predicate
  test if useful.

### B-5 — MISSING: the Rust recording interface omits approved core accessors and borrowing

- Requirement: the public tracking appendix `spec.md:521-535`, implementing
  REQ-001/003, explicitly specifies `client.experiments()`, read-only handle
  `run_id`, `experiment_ref`, `run_name`, `status`, and borrowed typed slices for
  plural recording. TASK-003 owns the shared Rust client and Rust SDK surface;
  TASK-004 extends it with helpers, sampling, and language wrappers.
- Location: `wyrd-client/src/client.rs` (`impl WyrdClient` has no experiments
  accessor); `wyrd-client/src/experiments.rs:422-433`, `:480-489`, `:509`,
  `:539-542`.
- Starting conditions/trigger: a Rust scientist follows the approved client
  interface, opens a trial through `client.experiments()`, checks its name/status,
  or logs an already-owned `&[Metric]` / `&[Parameter]` batch.
- Expected: these calls are available without changing ownership of the batch.
- Actual: callers must instead discover `Experiments::connect_with`; the handle
  exposes only identity and exact Experiment, and the plural methods require
  `IntoIterator<Item=Metric>` / `Item=Parameter`, which borrowed slices do not
  satisfy. The shipped journeys exercise the alternative API and owned arrays,
  so do not establish the specified public call path.
- Consequence: approved Rust examples do not compile; an existing batch requires
  caller cloning or surrendering ownership, contrary to the promised interface.
- Smallest correction: expose the core access path and read-only handle metadata
  through the existing owning types, and accept borrowed typed record slices at
  the plural methods, copying only into the bounded writer where ownership is
  necessary. Prove the approved call path with the focused Rust journey and
  compile-time usage of borrowed batches. Do not add sampling in this correction:
  `record_hardware(true)` remains TASK-004's assigned extension.

## Acceptance and verification limits

Scenario 1's start/record/read identity, independent trial, exact reference,
parent, and negative paths have concrete Tier 1 assertions. Scenario 2 has sparse
before-end reads, repeated observations, latest ordering, bounded writer/refusal
tests, and mutation evidence; lifecycle specialist owns final recovery judgment.
Scenario 3 has resume/state preservation and terminal transition assertions;
lifecycle specialist covers interruption and replay boundaries. Scenario 4's
shape/range checks and retry row-count assertions support their covered cases,
but pre-enqueue reference validation is **FAIL (B-3)**. Scenario 5's small-sample
AND filters, latest/best, exact source, foreign tenant, and ordinary paging are
asserted; general search correctness and named continuation are **FAIL (B-1,
B-2, B-4)**. Detailed storage/schema and security acceptance await the selected
specialists; this report does not claim their independent coverage.

The projection Tier 2 tests are colocated with production projection SQL in the
server crate and execute its actual SQL/decoder. Moving those tests into redux
would create the dependency cycle described by TESTING.md. Their placement is
not itself a behavior defect. Exact final-drain attempt count is a private
constant rather than an approved product requirement; no finding is proposed
merely because the mutation evidence permits one extra attempt. Reference-only
documentation and rejection of old authored Experiment projections are not
behavior defects by themselves; the latter agrees with owning architecture.

TDD compliance: **VIOLATED**, independently of behavioral acceptance. Preserve
task-recorded tests-after-behavior for scenarios 2–4 and portions of 5. Later
mutation checks improve proof but cannot repair that history. Scenario 1's
original failure text was not retained; do not reconstruct historical RED.

Primary recommendation: **FIX_REQUIRED**, subject to independent validation of
B-1–B-5 and integration of specialist reports. These are settled-contract
corrections; no spec change, new guide requirement, or production rewrite to
repair TDD history is requested.
