# SQL remediation review and proposed next steps

> Superseded by the maintainer's design reset. Only Bifrost client updates and
> table-schema decisions remain approved. Other decisions/recommendations below
> are historical and must not guide implementation. See the
> [replacement TASK-006–008 proposal](tasks-006-008-proposal.md).


Status: exploring; recommendations only, not maintainer decisions.

This is the initial research review. Subsequent maintainer decisions in
[sql-remediation-decisions.md](sql-remediation-decisions.md) and the reconciled
[write/read proposal](synchronous-bifrost-proposal.md) supersede its affected
recommendations. In particular, neither dedicated `table_outputs` storage nor
generic retained-key fences are part of the current proposal.

Reviewed on 2026-12-09 against local `HEAD` `d0ce41f439` and local React
branch `thorrester/wyrd-ui-react` at `5c9aaddf4e`. The uncommitted packet was
also read. No fetch, checkout, merge, production edit, or runtime test was
performed. The statement counts in the summary are prior reported measurements,
not measurements reproduced by this review.

## Assessment

Keep the direction: caller-owned authorization, existing authentication and
Oracle cache owners, Bifrost analytical reads, and page-local loading. Do not
start revision 20 from the summary unchanged. Its React-session conclusion is
incorrect, one schema question is already resolved by a later migration, and
the proposed time predicates can hide accepted data.

The decisions file remains authoritative for maintainer choices. Recommendations
below identify amendments needed before those choices can become a coherent
specification; they do not amend that file or supersede existing architecture.

## Six schema questions

| Question | Recommendation | Evidence and consequence |
|---|---|---|
| 1. Run partition name | Keep `started_at`; correct the SQL examples, but also resolve the timestamp-value problem below. | [Runs layout](experiment-tables.md#layouts) and [Bifrost owner](../../../../architecture/bifrost-design.md#experiment-tracking-history) partition on `started_at`. Renaming a column buys nothing. |
| 2. Bound native outputs | Keep a dedicated `table_outputs` JSONB column on the PostgreSQL coordination row and project its identities into Bifrost history. Do not delete binding state with completeness checks. | `Tracking::recorded` at `service.rs:1071-1087` refuses rebinding an output name to another table. The resumed writer and typed empty outputs also need durable identities. [Existing Rust journey](../../../../sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs:3085), Python and TypeScript journeys exercise discovery and totals. Removing `expected_rows` is a separate public-contract revision; decision 9's removal of counting does not itself settle retaining accepted totals. |
| 3. Readable names | Keep Experiment and Repository names/versions in history. Resolve on writes and reuse the resolved values when constructing later revisions. | [Bifrost authority](../../../../architecture/bifrost-design.md#experiment-tracking-history) expressly requires these alongside UIDs. `Run::revision` and `Operation::revision` already carry them. They support readable search/lineage without per-read registry work. If PostgreSQL must alone reconstruct each revision, specify where these retained descriptors live; the proposed PostgreSQL columns currently contain only the Repository UID. |
| 4. `metric_rows` | Drop the metric counter after removing its completeness consumers. Assess `hardware_rows` in the same change; it is omitted from the proposed PostgreSQL schema even though it exists today. Retain sequences and close/retry fencing. | `experiment_runs.rs` increments these counters; `Run::revision` projects them to `Completion`; `history.rs` uses them for completeness. No separate consumer was found in the tracking owners. This recommendation amends decision 17's instruction to keep counters. It does not justify removing per-output accepted totals. |
| 5. Runs-by-Experiment index | Record as already absent; add no new drop migration and do not recreate it. | [20261123000002_experiment_hardware_rows.sql](../../../../crates/wyrd/wyrd-sql/migrations/20261123000002_experiment_hardware_rows.sql:12) already drops it. Current coordination queries look up `run_id` or `start_key`. The schema draft inspected the original migration without applying the later one. |
| 6. Hardware columns/Blooms | Keep shared managed attribution dimensions. Interpret decision 18's five columns as the authored sample payload, dropping child `run_started_at`/`run_sequence`; use lookup Blooms on `run_id` and `name`, unioned with required inherited Blooms. Resolve deterministic sample pagination before removing its existing tie keys. | [Current Bifrost owner](../../../../architecture/bifrost-design.md#experiment-tracking-history) requires shared dimensions and bounded deterministic hardware pages. Current ordering uses observation time, sequence and ordinal. Equal-time samples become indistinguishable under the proposed five-field shape. Either retain the minimum stable tie identity or explicitly change the pagination contract; do not silently lose samples. |

## Findings requiring alignment

### R1 — React data routes still resolve sessions (decisions 3, 19, 24, 26)

The summary reads `board.integration.test.ts:612` as proving only Account
calls the session endpoint. That assertion concerns **unfiltered enumeration**
at `/auth/browser/session`. Lines 604-609 separately require a selected-session
call at `/auth/browser/session?tenant=...` on Home and Account.

More decisively, on the pinned React branch:

- `app/server/session.ts:101-109`: `requireApiSession` calls `selectedSession`.
- `app/server/session.ts:9-11`: it invokes `browserSessions.read` once per
  request, sharing a promise only inside that request.
- `app/lib/server/auth/browser-sessions.ts:330-348`: `read` calls
  `/auth/browser/session?tenant=...`.
- `app/routes/tenant-observe-support.tsx:17`: a data route uses that helper.
- `BrowserSession::api` at lines 171-177 forwards only the selected tenant's
  cookie and trusted origin. `client()` forwards the same cookie via the SDK.

Recommendation: reuse that forwarding boundary while allowing data routes to
construct the caller transport without first fetching identity. Rust still
authenticates every operation. Preserve same-origin checks, refusal mapping and
cookie relay. Keep selected-session resolution for page identity. Decision 3
remains implementation work after merging React; this is not another cache.

Use nested routes/loaders for Experiment tabs and framework intent prefetch.
[React Router v7 Link documentation](https://api.reactrouter.com/v7/interfaces/react-router.LinkProps.html)
supports `prefetch="intent"` on hover/focus. This supports decisions 19/24
without an Experiment memo layer. Parent loaders must remain limited to shared
header data; they must not fetch every child tab. Verify actual requests,
including navigation, direct documents, hover and resource loads. Framework
prefetch is not a guarantee that hover and click always cause exactly one
network request.

### R2 — Run identity time is not database start time (decisions 15, 21)

`Tracking::start` creates `Uuid::now_v7()` at `service.rs:791`, while
`REGISTER_SQL` sets `started_at` using PostgreSQL `statement_timestamp()` at
`queries/experiment_runs.rs:35`. These are separate clocks and precisions.
`started_at = timestamp_from_uuid(run_id)` is therefore not a valid lookup;
near midnight even the inferred partition day can differ.

Recommendation: preserve the database's actual timestamp, already copied into
Bifrost Run/child rows, and use that value for child equality predicates.
Decide the first Run lookup explicitly: a link/request can carry the actual
start time from the Runs page, but an existing ID-only SDK/deep-link lookup
still needs a correct discovery path. The smallest correctness-preserving
exception is an initial Bifrost lookup by Run ID, followed by exact bounds for
children; its possible partition scan must be acknowledged. If pruning that
first lookup is mandatory, approve a lookup/time contract change instead.
Never invent a fixed clock-skew allowance or silently change existing
`started_at` semantics. This is a material amendment, not a column wording fix.

Retain accepted `run_sequence` as the latest-revision authority. The current
Bifrost contract selects the highest sequence; replacing it with only
`ORDER BY recorded_at DESC` can select ambiguously tied timestamps or a later
delivered older revision. Recording time is useful history metadata, but its
source and ordering guarantees have not been defined here. Query latest state
by accepted sequence and filter mutable metadata afterwards.

### R3 — Run lifecycle dates cannot bound observation dates (decisions 8, 15, 18, 22)

`Metric::with_timestamp` accepts producer time; `RecordRunRequest::validate`
requires a timestamp but does not constrain it to Run lifecycle dates.
`Tracking::record` copies it to `observed_at` (`service.rs:913-917`).
The [Bifrost owner](../../../../architecture/bifrost-design.md#experiment-tracking-history)
explicitly says never infer observation bounds from Run dates and distinguishes
interval-latest from lifetime-latest.

Recommendation: preserve lifetime-latest semantics and explicit observation
windows. Do not apply `observed_at BETWEEN started_at AND ended_at` implicitly.
For the UI, pass its selected observation interval as an explicit chart filter.
If every lifetime read must also prune time partitions, that needs a different
layout or proven bounds on accepted timestamps; neither exists in this proposal.
Changing valid producer timestamps merely to simplify reads would change the
recording contract. Proof must include accepted pre-start/post-end observation
times, not just timestamps from a synchronized local sampler.

### R4 — A resolver alone cannot enable dotted search fields (decision 22)

`query/floor.rs:318` handles `Expr::Identifier`, while the final wildcard at
line 401 rejects other forms. Unquoted `metrics.loss` parses as a compound
identifier, so a callback accepting a string cannot make it pass this walker.
The callback also returns a boolean, not a rewritten expression.

Recommendation: extend the existing predicate owner with a narrowly scoped,
opt-in identifier-resolution/rewrite facility for Experiment search. Preserve
Observe's accepted grammar and refusal behavior. Reuse its parser and walker;
do not add a second parser or splice filter text into SQL. Define supported
quoted names, parameter value types, missing values and ordering/cursor ties.
Call the contract the agreed MLflow-style subset unless broader parity is
separately specified. Select latest Run rows before filtering mutable metadata;
reduce parameter/metric joins to one row per Run before pagination. Tests should
exercise dotted/quoted keys, missing values under OR/IS NULL, denied joined
tables and tied sort values.

### R5 — Warm counts need explicit conditions (decisions 2, 26, 31)

The inspected Oracle planner obtains the initial cut through
`read_cut_cached`, authorizes resolved tables, then materializes object metadata.
No additional ordinary PostgreSQL wait was found in that planner/materialization
path. This is source evidence, not an exhaustive runtime proof of every query
entry point. Existing safety behavior deliberately adds reads:

- `catalog/cut_cache.rs:13-23`: lost/stalled LISTEN clears the cache; queries
  read PostgreSQL while it is unavailable.
- `oracle/planner.rs:140-168`: a missing selected metadata object forces one
  fresh PostgreSQL reread.
- Publication revision validation can evict a stale cut; cache invalidation
  already prevents a load racing a change from refilling old data.
- Session entries reload after five seconds even when no table changed.

`read_cut_cached` still lacks shared misses on both inspected branches.
Reuse `Flights` as approved, retaining generation/invalidation handling and
rechecking cache state inside the flight. The key must preserve tenant, table
set and freshness requirements; requests needing newer cuts cannot consume an
older shared result.

Recommendation: define the zero-statement case as warm session/authority/cuts,
healthy listeners, no invalidation or safety retry. Count TTL reloads, cold
loads and safety rereads separately. Do not weaken correctness to enforce an
unconditional one-query-per-commit ceiling. Exclude background confirmation and
asynchronous audit writes from request-local counts while testing their owners
normally. Constant statement counts do not prove constant scanned rows, object
IO, latency or cost: latest-per-Run windows and search joins may still scan
growing history. Retain source/plan checks for bounded projections and reads;
no benchmark is proposed.

### R6 — Artifact changes cross the SDK and Agent inspection contract (decisions 12-16, 25)

`ExperimentRun::log_artifact` in `experiments/publish.rs` currently accepts a
path or an existing Artifact Card and returns a Card reference through ordinary
Card publication. The proposed Run-owned object row has neither that Card nor
the current earlier-snapshot behavior. Unique `(run_id, path)` also needs durable
write-side enforcement across resume/retry; a later Bifrost lookup cannot be the
uniqueness authority.

Recommendation: specify the replacement upload/result/read identity across
Rust/Python/TypeScript and Agent discovery → download → open before planning.
Reuse shared storage upload/completion and Artifact preview mechanics; preserve
their authorization, digest verification and readiness behavior. Decide existing
Card input, directories, duplicate-path refusal versus transport replay, and
the fate of current/earlier snapshot download arguments. Identify the durable
owner of the path reservation. Do not add a new byte store or rely on SDK-only
duplicate checks. Keep required inspection flows from TASK-005, updating their
recording fixtures/contracts where the approved amendment changes publication.

## React integration evidence

`git merge-tree --write-tree --name-only HEAD thorrester/wyrd-ui-react`
reported **60 conflicted paths: 21 UI and 39 outside the UI**. This simulates
the merge using Git objects without touching the index or worktree; it does not
include uncommitted edits and does not establish that a resolved merge builds.
The source tree at the two pinned commits is the reproducible input.

Non-UI conflicts:

```text
AGENTS.md
Cargo.lock
Cargo.toml
agent_docs/agent-surfaces.md
crates/shared/workspace-hack/Cargo.toml
crates/shared/wyrd-client/src/bifrost/mod.rs
crates/vala/vala-bifrost-redux/src/gate/mod.rs
crates/vala/vala-bifrost-redux/src/namespaces.rs
crates/vala/vala-bifrost-redux/src/tables/mod.rs
crates/vala/vala-sql/src/row_types/forge_tasks.rs
crates/wyrd-spec/examples/gen_schemas.rs
crates/wyrd-spec/src/auth/permission.rs
crates/wyrd-spec/src/auth/permission_scope.rs
crates/wyrd-spec/src/registry/mod.rs
crates/wyrd/wyrd-cli/src/cli.rs
crates/wyrd/wyrd-cli/src/client.rs
crates/wyrd/wyrd-cli/src/lib.rs
crates/wyrd/wyrd-cli/tests/cli.rs
crates/wyrd/wyrd-cli/tests/gateway_server_journey.rs
crates/wyrd/wyrd-mcp/tests/bifrost/mcp/connectivity.rs
crates/wyrd/wyrd-mcp/tests/bifrost/mcp/discovery.rs
crates/wyrd/wyrd-mcp/tests/bifrost/mcp/gateway.rs
crates/wyrd/wyrd-server/src/components/cards/service.rs
crates/wyrd/wyrd-server/src/components/storage/inventory.rs
crates/wyrd/wyrd-server/src/components/storage/routes.rs
crates/wyrd/wyrd-server/src/mcp/gateway.rs
crates/wyrd/wyrd-server/src/mcp/mod.rs
crates/wyrd/wyrd-server/src/scribe_outbox.rs
crates/wyrd/wyrd-server/src/state.rs
crates/wyrd/wyrd-server/tests/integration/pg_openapi_contract.rs
crates/wyrd/wyrd-testing/src/gateway_capture.rs
crates/wyrd/wyrd-testing/tests/bifrost/server/main.rs
crates/wyrd/wyrd-testing/tests/bifrost/server/verification_runtime.rs
crates/wyrd/wyrd-testing/tests/gateway/operations.rs
mise.toml
scripts/gen_ts_types.py
sdks/wyrd-sdk-rust/src/lib.rs
sdks/wyrd-sdk-ts/wyrd/src/card-types.ts
sdks/wyrd-sdk-ts/wyrd/tests/integration/verifier-building-blocks.test.ts
```

The React side has no changes since the common base under
`wyrd-server/src/components/experiments`, `wyrd-auth/src/browser_sessions.rs`
or `wyrd-sql/src/queries/auth/browser_sessions.rs`. Storage changed materially:
inventory fact production moves to shared storage, and reconciliation/routes
also change. Its inventory still describes SYSTEM-backed reads. Preserve that
shared producer refactor while applying decision 4 to caller reads; choosing
one entire side would discard required behavior. Scribe/state/permission and
generated-export conflicts also need owner-level resolution.

## Completed-task impact and connected proof

| Prior work | Remediation owns | Proof to retain or revise |
|---|---|---|
| 003/003A core and reads | Coordination columns, retained output binding/fencing, new history tables, first-parameter projection, latest/search SQL, caller authorization | Start/retry, record/replay, resume, closed-Run refusal, exact identity and tenancy; revise completeness, association and parameter-conflict expectations under revision 20. |
| 004 recording SDKs | Remove `log_card`/association projections and replace Card-per-file publication; simplify sampler payloads | Real Rust/Python/TypeScript recording and readback; queue/drain failures, language lifetime behavior, native tables and typed empty outputs. |
| 004A projections | Wire shapes, stubs/exports, CLI/MCP and examples affected by removed methods/errors/search fields | Existing shipped-surface journeys; regenerate from owning contracts, never hand-edit generated files. |
| 005 Artifact inspection | Adapt native Run discovery/download/open to the replacement file identity | Actual original bytes, image pixels/tabular cells, integrity and denied reads; unrelated Artifact Card inspection stays covered. |
| 006 UI | React workspace and shared data-route forwarding changes | Selected tab only, hover/focus, direct link, pagination, files/plots/hardware, request SQL counts and caller RBAC. |
| 008 smoke | Replace obsolete association/completeness assumptions in native review inputs | Agent finds the intended Run, discovers files, downloads and opens real content, cites evidence. Keep external MLflow behavior distinct. |

Concrete affected evidence includes the Rust tracking journey file around lines
682 (refusals), 801/1095/2464 (search), 1805 (raw schemas), 3085 (native tables),
3711 (publication), 4209 (hardware) and 4625 (earlier snapshots); Python
`test_experiment_tracking.py`; TypeScript `experiment-tracking.test.ts`; and
`history.rs` completeness fixtures. These are source-backed impact locations,
not tests run by this review. Subsequent tasks must attach actual focused
commands under the repository workflow.

No Experiment display needs the PostgreSQL Run row if history retains the
metadata, readable references and output identities above. Start/resume/record/end
still need it for coordination. Bifrost visibility may lag successful recording;
a missing history row is unavailable/pending evidence, not proof that the Run
does not exist. Caller-supplied Experiment UID must be checked against the
selected Run as well as `card:read`; an unrelated permitted UID grants no access
to another Run. Each joined Bifrost table needs the caller's permission.

## Proposed sequence

1. Resolve R2/R3 time semantics, native-output totals, replacement file identity
   and hardware paging. Correct the React-session and already-dropped-index
   claims. Keep these as proposed amendments until the maintainer decides.
2. Preserve the current uncommitted work through a maintainer-owned checkpoint.
   Integrate a pinned React/main baseline as a separate bounded integration
   step. Resolve owner behavior rather than selecting whole files. Regenerate
   contracts after source conflict resolution. Recheck affected completed
   journeys; prior PASS records remain historical evidence, not proof of a
   changed candidate. No commit or merge is authorized by this review.
3. Use `$wyrd-spec` for revision 20 and the owning security/Experiment/Bifrost
   text together. Explicitly remove superseded read/completeness/association
   contracts and clarify the bounded search grammar and warm-count conditions.
   Obtain human approval before changing those behaviors.
4. Use `$wyrd-plan` to form cohesive deliverables: shared auth/data forwarding;
   caller read authorization; tracking writer/schema plus all SDK contracts;
   recorded reads/search; React Experiment workspace with connected count
   proof. Reuse merged Card work and amend only missing kind-specific behavior;
   do not create a redundant Card rewrite task. Each deliverable owns its
   affected tests rather than postponing all proof to a final counting task.
5. Implement the approved tasks; request independent reviews explicitly.
   TASK-007 can proceed when its own dependencies permit; no evidence here
   requires serializing it behind every SQL/UI task. TASK-008 waits for the
   integrated UI/context and revised discovery-to-inspection journey.

Design remains exploring. No changes to approved decisions, spec, tasks or
architecture were made in this review.
