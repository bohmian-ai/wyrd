---
id: TASK-009
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 3
obligations: [REQ-031]
start_after: []
review_after: []
---

# Generic background table expiration

## Outcome and scope

A tenant administrator sets a table horizon and Forge removes only eligible old
partitions without changing ingest, Scribe admission/group commit or query paths.
Own the generic policy/eligibility contract, durable state, server administration
over HTTP, the CLI, the tenant-admin Settings expiration panel and Forge expiration
as one task. No MCP tools or SDK projections (maintainer decision 2026-11-25). Revision 3 was approved
by the maintainer on 2026-11-25.
Customer teams choose retention; Wyrd supplies its enforcement mechanism.
Read-time visibility stays in TASK-006/TASK-007. Source-map binary cleanup stays
with TASK-008's existing object inventory/storage owner. No row deletion engine,
new maintenance scheduler, per-feature retention UI or RUM-specific expiry pipeline.

## Existing owners and connected flow

The maintainer amendment of 2026-11-25, recorded in spec REQ-031, supersedes older
RUM retention assumptions in `design/decision-recommendations.md` decision 6 and
the runbook's earlier expiry limitation. Preserve the usage/platform/profile
semantics in `design/usage.md`, `design/platform-performance.md` and
`design/gateway-performance-query.md` except for the explicit ownership amendment.

Reuse `architecture/bifrost-design.md` Layout/Table versions and publication,
Maintenance: Forge, and Convergence, retention, and cleanup; security principles
and two-plane authorization in `architecture/wyrd-security-posture.md` govern.
Existing Forge strategies expire snapshots and reclaim unreferenced objects;
they do not remove old live table data. Extend that owner with a separate
expiration task kind beside snapshot expiry, rather than duplicate its scheduler,
lease/fence, commit, recovery or GC orchestration.

Verified tenant admin → typed server policy API → tenant-qualified durable
Postgres policy → background Forge selection → metadata-only whole-file Iceberg
removal → existing snapshot expiry → expired-object cleanup/orphan GC. Table
identity, declared expirable flag, optional bounds and resolved UTC hour/day
layout come from the existing catalog/definition owner. Files never mix tenants;
`vala.file_list` carries the complete partition tuple and independent time bounds.
Use the complete partition/spec and conservative partition upper bound: a file
with early rows inside a not-yet-expired partition is not eligible. No row scan,
rewrite or delete file is needed. Partition-granular expiry may retain rows longer
than a horizon; live-snapshot removal precedes physical object reclamation.

Only published files with exact promotion evidence can leave the live Iceberg
snapshot. Unpromoted hot files, WAL/staged custody, uncertain effects, definitions
and reader windows retain their existing roots. Reuse Forge's exclusive maintenance
authority and optimistic commit/reconciliation rules; do not add reader locks or
policy lookups to hot paths. Background discovery must revisit eligible tables,
including quiet tables and late-promoted files, without relying on new ingest.

## Ownership and dependencies

Own eligibility at `vala-bifrost-redux/src/catalog`/table definitions, Forge
planner/worker/commit integration, `vala-sql` Forge strategy/task state and policy
queries/migrations. Keep public types/stable errors in `wyrd-spec`, authorized
HTTP operations in `wyrd-server`, the CLI in `wyrd-cli` and the Settings panel in
`wyrd-ui` (tenant Settings shell shared with TASK-004/005; keep shell edits minimal
and reuse the existing admin settings components). No MCP or SDK projections. Use tenant RLS/TenantConn for tenant
policy; only the existing privileged maintenance capability can enumerate work
across tenants. Namespace `system` alone does not confer deployment ownership:
usage history is tenant accounting, while private platform diagnostics and
query-profile policies use their deployment configuration owners. Tenant admin
credentials cannot select a system owner or change deployment policies.

No predecessor task supplies the generic mechanism: existing catalog, Forge,
Postgres and test fixtures suffice. Initial consumer bindings come from TASK-004
(usage default/minimum 13 calendar months, configurable longer), TASK-006 (private
platform traces, seven-day visibility), TASK-007 (query profiles, seven-day default,
deployment-configurable) and TASK-008 (RUM events, no implicit horizon). Those tasks
register eligibility/policy inputs through this shared owner and test their real
bindings; TASK-009 proves the generic flow using existing registered table support.
It must not wait for their final task reviews, which would create a cycle.

Reserve migration identities `20261125009000`–`20261125009999` in both owning SQL
migration trees as needed. Coordinate catalog/boot/table definitions with
TASK-004/006/007/008, Forge and vala-sql shared roots with the orchestrator, and
spec/auth/generated/client registration roots sequentially. TASK-009 owns the
Forge/policy machinery; consumers own their table declarations, configuration
wiring and read-time behavior. Update the owning Bifrost/security authority with
this contract during implementation, preserving custody and two-plane boundaries.

Each task has one implementer in its own worktree. You are not alone in the
codebase: do not revert another task's work. Coordinate overlap and preserve the
approved spec. `review_after` names real integrated inputs required for complete
review; it does not prevent independent scenarios from starting. Shared-file
coordination and the review/remediation loop are in
[the orchestrator runbook](../implementation-plan.md).

## Ordered acceptance and execution evidence

Follow one RED → GREEN → REFACTOR scenario at a time. Add actual assertion locations,
exact focused commands, observed RED/GREEN results and limitations directly beneath
each entry. Test-owner paths identify runners, not invented test names. Do not
claim missing-behavior RED from setup/compilation errors.

Scenario suffixes divide existing acceptance groups into individual cycles; they
do not add tasks or requirements. Retain existing proof where behavior already
holds rather than manufacturing RED.

### S01a — Policy survives restart

Maps: REQ-031.

Given a registered expirable tenant table with old data and no policy, a Forge pass retains it. Through a real HTTP call, its tenant admin sets a horizon, restarts the server and reads back the same tenant/table policy. Assert durable state and no data deletion in the policy request. A second table without policy remains retained.

Proof owner/tier: Policy SQL/RLS integration and HTTP → WyrdTestServer/repository Postgres → HTTP journey;

RED target: missing typed policy operation or durable tenant-qualified persistence;
record the exact failing assertion/command before implementing it.

Evidence:

- Journey: `crates/wyrd/wyrd-testing/tests/bifrost/server/expiration.rs::expiration_policy_survives_restart_and_deletes_nothing`.
  Command (server journey lane, narrowed):
  `CARGO_BUILD_JOBS=8 scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && mise run build:server && cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E "test(/expiration::/)"'`.
  An admin registers two datasets over `POST /v1/bifrost/tables`, publishes
  rows into both, and `PUT`s a 30-day horizon on one: the response carries the
  stored policy and effective horizon, and the published file listing is
  unchanged ("the policy request deletes nothing"). After `restart_bound`, a
  fresh admin's `GET` returns the same policy (horizon and `updated_at`) and
  `GET /v1/bifrost/expiration` lists the other dataset with no policy and no
  effective horizon. A production maintenance pass leaves both tables' files
  in place (rows are newer than the horizon). Old data under no policy is
  retained by the pass: S02b `expiry_revalidates_the_policy_before_its_commit`.
  Durable tenant-qualified persistence and RLS:
  `crates/vala/vala-sql/tests/integration/pg_table_expiration.rs`.
- GREEN: 2 passed (with S01b).
- Pre-implementation failure: not observed; the HTTP handlers were written
  before this journey. Mutation check: replacing the `PUT` commit with a drop
  fails at "the same durable policy" (`left: Null`).

### S01b — Eligibility, bounds and authority

Maps: REQ-031.

With expirable and non-expirable tables and the declared usage minimum, submit unsupported-table and below-minimum horizons through HTTP, the CLI and the admin UI panel. Assert exact stable errors, unchanged policy/data, and audited refusals for a principal without tenant-admin authority and for cross-tenant attempts. Confirm tenant callers cannot alter deployment-owned policies; audit delivery failure is logged/counted without changing the authorization result.

Proof owner/tier: Real server HTTP and CLI journeys, a production browser journey for the panel's refusal states, plus SQL RLS and permission/audit owner seams;

RED target: missing declared eligibility/bounds or ineffective tenant/admin enforcement;
record the exact failing assertion/command before implementing it.

Evidence:

- HTTP journey: `crates/wyrd/wyrd-testing/tests/bifrost/server/expiration.rs::expiration_refusals_leave_the_policy_unchanged`
  (S01a command). Against a stored 7-day policy: the retained built-in
  `bifrost.traces.spans` refuses `PUT`, `DELETE` and `GET` with `400
  WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED`; amount 0 is `400
  WYRD_VALA_400_EXPIRATION_HORIZON_INVALID`; an unknown unit is `400
  WYRD_SPEC_400_VALIDATION`; a principal without `table_expiration:write`
  gets `403 WYRD_PERMISSION_403_DENIED_RBAC` on `PUT` and `DELETE`, and both
  denials are retained in the tenant's `bifrost.system.audit_log`; another
  tenant's admin gets `404 WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND` on `GET`,
  `PUT` and `DELETE`, its list is empty, and its three decisions are retained
  in its own tenant's audit log. The stored policy is unchanged after every
  refusal; the admin then clears it.
- Below-minimum and deployment-owned refusals: no table registered at this
  task's base declares a minimum or a deployment horizon (every built-in is
  `Retained`; the usage, RUM, trace and profile declarations land with
  TASK-004/006/007/008). The refusals are proven at the declaration owner,
  `wyrd-spec::vala::expiration::tests::tenant_writes_follow_the_declaration`,
  which every write and clear handler calls before storing; the HTTP status
  and code mapping is the `WyrdError` derive on `BifrostError`. The consumer
  tasks' connected scenarios observe them over HTTP on their tables.
- Audit delivery failure: `audit::authorize` stages on the existing
  nonblocking Scribe outbox; a failed delivery is logged and counted there
  and never changes the decision (existing owner proof in
  `crates/wyrd/wyrd-testing/tests/bifrost/server/audit_retention.rs`).
- GREEN: 2 passed. Mutation check: with the `check_tenant_write` call
  removed, amount 0 reaches Postgres and fails as `503` instead of `400
  WYRD_VALA_400_EXPIRATION_HORIZON_INVALID` (the policy table's CHECK
  constraint also refuses it).
- Pre-implementation failure: not observed (handlers preceded the journey).
- OpenAPI/authorization: `mise run test:principals:integration` passed.
- CLI journey: `crates/wyrd/wyrd-cli/tests/expiration_journey.rs::pg_tests::tenant_admin_manages_expiration_through_the_cli`.
  Command: `CARGO_BUILD_JOBS=8 scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo test --locked -p wyrd-cli --test cli -- --test-threads=1 expiration_journey'`.
  `wyrd expiration list|get|set|clear` against a booted server: an admin's
  list shows the new dataset with no policy, `set --days 30` and
  `set --months 13` store the horizon, a viewer's `set` and `clear` fail with
  `WYRD_PERMISSION_403_DENIED_RBAC`, `set` on `bifrost.traces.spans` fails with
  `WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED`, `get` on an unregistered dataset
  fails with `WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND`, `get` then returns the
  13-month policy unchanged, and `clear` removes it. Passed.
- Settings panel journey: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts`,
  test "an administrator sets and clears a table horizon in Settings, and
  refusals change nothing" (production browser against BFF and server).
  Prerequisites: `mise run ts:build && mise run ts:build:testing && mise run build:server`.
  Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && WYRD_UI_INTEGRATION=1 WYRD_UI_CAPTURE_DIR=<dir> pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t "sets and clears a table horizon"'`.
  The admin reaches Settings, then Data expiration, from the nav, sets a
  30-day horizon inline, and the row shows the policy and "30 days" in force.
  Posted refusals show their stable problem and "Nothing was changed." with
  the policy unchanged: amount 0 gives `WYRD_VALA_400_EXPIRATION_HORIZON_INVALID`,
  a retained built-in gives `WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED`, an
  unregistered table gives `WYRD_SPEC_404_NOT_FOUND` (the BFF's tenant-scoped
  not found). A principal without tenant-admin authority gets the page refusal
  `WYRD_PERMISSION_403_DENIED_RBAC` with no table region, and its direct post
  is refused 403. The admin then clears the policy. Passed. The expiration
  codes were added to the generated UI problem catalog
  (`crates/wyrd-spec/examples/gen_schemas.rs`, regenerating
  `ui_problem_examples.json` and `packages/ui/src/lib/problems.json`); before
  that the BFF collapsed them into a generic validation problem.
- UI query audit (maintainer hard rule 2). The page reads Postgres policy
  state, not a Bifrost OLAP table, so pruning predicates and aggregates do not
  apply; the count is still pinned.

  | Page / interaction | Backend calls |
  |---|---|
  | Settings, Data expiration (nav or direct load) | `GET /v1/bifrost/expiration` once: one tenant-scoped statement over registered tables and stored policies |
  | Set | `PUT /v1/bifrost/tables/{ns}/{name}/expiration`, then the reload's one `GET /v1/bifrost/expiration` |
  | Clear | `DELETE .../expiration`, then the reload's one list `GET` |

  Query-count regression: the same browser test records every proxied
  `/v1/bifrost` and `/v1/query` call and asserts exactly
  `['GET /v1/bifrost/expiration']` for the nav click and for a direct load.
- Layout: maintainer-approved layout 2026-11-25 (no mock): the Secrets list
  pattern, one row per expirable table with policy, horizon in force, updated
  time and inline set/clear. Screenshots, light and dark at the Settings
  capture widths 1280 and 390:
  `/home/thorrester/.cache/wyrd-task009/shots/expiration-expiration-{light,dark}-{1280,390}.png`.
  Differences from the Secrets pattern: no stats strip (the page has no
  counts to summarize), and set/clear are inline row controls rather than a
  separate form. At 390 the table scrolls horizontally inside its labelled
  region. Ruling (coordinator, 2026-11-25): both differences accepted as
  following the maintainer's layout ruling, and the expiration codes' addition
  to the generated UI problem catalog accepted.

### S02a — Whole-partition expiry

Maps: REQ-031.

Given tenant-isolated published files across UTC hourly and daily partitions, including extra dimensions and retained partition-spec versions, configure a horizon and run real Forge maintenance. Only complete partitions with upper bounds strictly older than the cutoff leave the live snapshot in a metadata-only commit. Boundary/straddling/newer partitions remain even if their actual rows are older. Assert no rewritten data objects or row-level deletes and unchanged data for another tenant.

Proof owner/tier: Forge tier-2 Iceberg/file-list integration and tier-1 Forge query journey;

RED target: no generic live-file expiration strategy or incorrect partition/time-bound selection;
record the exact failing assertion/command before implementing it.

Evidence:

- Mechanical deviation (coordinator-approved 2026-11-25): selection reads the
  live promotion-branch snapshot's manifests, not `vala.file_list`. Managed
  rewrite outputs get no `file_list` row (`forge/live_replace.rs`), and
  compaction already plans from manifests, so `file_list` cannot name every live
  file. The manifest list is pruned by its partition field summaries before any
  manifest opens (`forge/expiration.rs::manifest_may_expire`). The rule prunes on
  the manifest's **lower** time-partition bound: a manifest is skipped only when
  its earliest partition ends after the cutoff. Pruning on the upper bound, as
  first worded, would skip a manifest that mixes old and new partitions and miss
  its expired files; the lower-bound rule still opens zero manifests on an
  all-new table. A file is eligible when its whole time partition (resolved from
  its own spec id, so every retained spec version applies) ends at or before
  the cutoff: every row is then older than the cutoff.
- Commit: one `overwrite` snapshot on `main` that only deletes data files
  (`Forge::commit_partition_expiry`), `check_file_existence` on, delete-filter
  manager off. The worker re-reads the policy and declaration under the claim
  and applies the earlier of the planned and current cutoffs, so a cleared or
  lengthened policy narrows or cancels the removal. The terminal transaction
  settles the task and announces the table's cut change together.
- Tier-2 tests: `crates/vala/vala-bifrost-redux/tests/integration/forge/partition_expiry.rs`
  `daily_expiry_removes_only_complete_partitions_before_the_cutoff` (daily, two
  spec versions with an identity dimension, a second tenant's same-named
  table; no-policy pass retains; asserts the exact surviving partition set,
  `Operation::Overwrite`, zero added data and delete files, the exact deleted
  count, and the other tenant unchanged) and
  `hourly_expiry_keeps_the_straddling_hour` (hourly + identity; the hour the
  cutoff falls inside stays even though its rows are older than the cutoff).
- Command: `CARGO_BUILD_JOBS=8 scripts/postgres/with-test-postgres.sh -- mise exec -- cargo nextest run --locked -p vala-bifrost-redux -P journey --run-ignored=all -E 'test(/partition_expiry::/)'`
- RED (strategy admitted to validation as unsupported, no pass): daily failed at
  `partition_expiry.rs:260` with all eight partitions still live (expected four);
  hourly failed at `:318` with the two expired hours still live.
- GREEN: 2 passed.
- Prune unit test: `forge::expiration::tests::manifest_prune_opens_only_manifests_that_may_hold_expired_days`
  (an all-new table opens zero manifests; a mixed manifest and one without a
  summary are opened; a delete manifest is not). Command:
  `CARGO_BUILD_JOBS=8 mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=forge::expiration::tests::manifest_prune_opens_only_manifests_that_may_hold_expired_days)'`.
  Written with the prune function, not before it.
  Mutation check: forcing the prune to open every manifest fails the test.
- FIND-TASK-009-2 closure (review r1): cutoffs are coordination time and are
  now derived by `PostgreSQL`. `ExpirationDeclaration::bounding_horizons`
  (`wyrd-spec`) names the horizons whose earliest cutoff is the effective one
  (policy or default, plus the minimum), proven equal to
  `effective(..).cutoff(..)` by
  `vala::expiration::tests::bounding_horizons_enforce_the_effective_cutoff`.
  The SQL owner `vala-sql::queries::table_expiration::earliest_cutoff` binds
  only those horizons and computes `min(statement_timestamp() - interval)`
  (days exact, months calendar in UTC); the leader plans through
  `forge_catalog_operator::expiration_cutoff_for_operator` and the claimed
  commit revalidates through `earliest_cutoff` on the same tenant connection
  that read the policy. The Forge process clock no longer enters planning or
  revalidation. Tests:
  `partition_expiry.rs::expiry_cutoff_follows_database_time_not_the_forge_clock`
  (three-day horizon, day-3 and day-5 partitions; only the Forge clock moves
  48 hours ahead; day 5 is removed and day 3 retained) and
  `crates/vala/vala-sql/tests/integration/pg_table_expiration.rs::cutoffs_are_derived_from_database_time`
  (30-day and two-month cutoffs bracketed by `statement_timestamp()` read
  before and after, on the operator and tenant paths; the earlier one wins;
  no horizon is no cutoff). `hourly_expiry_keeps_the_straddling_hour` now
  places the straddling hour on database time (it had set the Forge clock 30
  minutes behind, which only the old process-clock cutoff honoured).
  Mutation check: deriving both cutoffs from the Forge clock fails the
  database-time test at "database time expires day 5 and retains day 3"
  (left `[]`). Commands: S02a command (8 passed);
  `CARGO_BUILD_JOBS=8 scripts/postgres/with-test-postgres.sh -- mise exec -- cargo nextest run --locked -p vala-sql --test integration --run-ignored=all -E 'test(/pg_table_expiration::/)'`
  (2 passed); `CARGO_BUILD_JOBS=8 mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(/vala::expiration::tests::/)'`
  (5 passed).

### S02b — Protected roots and reclamation

Maps: REQ-031.

With an expired eligible partition, an existing pinned reader, unpromoted Scribe files and an unresolved Forge attempt, run expiration and snapshot/cleanup passes. Live-snapshot removal respects publication custody; protected objects remain readable until their existing reader/custody roots permit removal. Settle/recover through real owners and run maintenance again: snapshot expiry and cleanup reclaim only proven unreferenced objects and settle file-list state. Retry/takeover preserves the known effect and never deletes a newly retained input; policy changes are revalidated before destructive commit.

Proof owner/tier: Forge/Scribe/SQL recovery integration plus real Forge reader journey;

RED target: expiration bypassing existing roots/fences or failing to hand off safely to existing cleanup;
record the exact failing assertion/command before implementing it.

Evidence:

- Tier-2 tests in `crates/vala/vala-bifrost-redux/tests/integration/forge/partition_expiry.rs`
  (command as S02a):
  - `expiry_respects_custody_roots_then_hands_off_to_reclamation`: a seeded
    running Forge attempt on the table admits no expiry (live set unchanged);
    once resolved, the expired promoted file leaves the live snapshot while the
    six-hour snapshot retention window (Bifrost's reader root, see
    `reader_expiry_ordering.rs`) keeps its object; an unpromoted Scribe file
    sealed into an expired day keeps its uncompacted `vala.file_list` row and
    object; after the window, the existing snapshot expiry and expired cleanup
    delete exactly the expired object and its `file_list` row, and every live
    object remains.
  - `expiry_revalidates_the_policy_before_its_commit`: a production worker runs
    a recorded plan naming every live file with cutoff now; with no policy it
    removes nothing, with a three-day policy it removes only the file that
    policy expires; both attempts settle `succeeded`.
- Retry/takeover: the commit is delete-only with `check_file_existence`, and
  the worker re-selects from plan inputs still live, so a replayed or
  successor attempt can only remove files still live and still expired; a
  lost settlement leaves nothing to reconcile (`dispatch_partition_expiry`
  rustdoc). Newly retained inputs (policy lengthened or cleared) are proven by
  the revalidation test.
- Pre-implementation failure: not observed. Both tests passed on first run
  because S02a already implemented the claim-time revalidation and delegated
  reclamation. Mutation check: applying the planned
  cutoff without re-reading the policy fails
  `expiry_revalidates_the_policy_before_its_commit` at "no policy in force:
  nothing is removed".
- GREEN: passed under the S02a command.
- FIND-TASK-009-1 closure (review r1): `Forge::commit_partition_expiry` now
  takes the attempt's `ForgeLease` and stop token and follows the Forge
  fenced-commit pattern of snapshot expiry: renew with a full commit window
  before building the transaction, `require_fence` plus the commit-window
  check and a stop check immediately before the single `commit_once`
  submission, and the submission raced against
  `iceberg_total_retry_timeout` and stop, either of which reports
  `ForgeError::Reconciliation` (unknown acceptance, transient: the attempt is
  retried, never settled as success by the cancelled worker). The commit had
  used a retried `commit` under `catalog_request_timeout` with no fence after
  preparation. Test-support gates `partition_expiry_submit` and
  `partition_expiry_accepted` (`forge/expiry_gates.rs`) hold the attempt.
  Test `partition_expiry.rs::expiry_submits_nothing_after_losing_its_claim`:
  the prepared attempt is held, its claim lapses, and released it submits no
  overwrite (head and live files unchanged, attempt `retryable`); the tenant
  lengthens the horizon to 30 days and a successor that takes the attempt
  over revalidates and settles `succeeded` with the newly retained input
  live; a second attempt held after its commit is accepted and then
  cancelled is not `succeeded`, and the successor that takes it over settles
  it with no further snapshot. Mutation check: removing the pre-submission
  fence fails the test (the stale attempt's overwrite lands).

### S03a — Tenant admin expiration journey with concurrent ingest

Maps: REQ-031.

Using the real registered-table API, create two tenants with older and newer partitions. Tenant A admin sets its table horizon in the tenant Settings expiration panel (real browser against the BFF/server), and the CLI reads back and changes the same policy over HTTP. Trigger the production Forge maintenance path while deterministic fixtures hold an admitted concurrent append/query. Assert only A’s older partitions leave the current table, the accepted append survives and ACKs without waiting for expiration, queries keep their existing admission path, and tenant B is untouched. An unauthorized principal then attempts the same policy change: exact refusal is audited and the stored policy stays unchanged. Audit delivery uses the existing nonblocking outbox.

Proof owner/tier: Connected browser panel/HTTP/CLI → WyrdTestServer + repository Postgres/storage → Forge → authorized query journey (production browser test owner via `mise run test:identity:ui`); source-based hot-path wait audit;

RED target: disconnected policy/Forge flow, tenant leakage or a new foreground dependency on expiration;
record the exact failing assertion/command before implementing it.

Evidence:

- Journey: `crates/wyrd/wyrd-testing/tests/bifrost/forge/partition_expiry.rs::tenant_horizon_expires_old_partitions_while_ingest_and_query_continue`.
  Command: `CARGO_BUILD_JOBS=8 scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test forge -P journey --run-ignored=all -E "test(/partition_expiry::/)"'`.
  One embedded pod with the elected Forge leader. Tenants A and B each
  register the same day-partitioned dataset through `POST /v1/bifrost/tables`
  and append rows dated three days and one day ago through public gRPC
  ingest; the production Forge drains promotion, so both live snapshots hold
  both days. A's admin stores a two-day horizon with `PUT .../expiration`. An
  append into A's table is admitted and held at the Scribe seam
  (`stall_next_bifrost_write_into`); with it held, the leader's production
  maintenance pass completes (the append has not returned), a public query is
  admitted and returns only A's one-day-old rows, A's live snapshot holds only
  the one-day-old partition, and B's snapshot and rows are unchanged. Released,
  the append acknowledges and its rows read back with A's remaining rows. A
  principal without tenant-admin authority then gets `403
  WYRD_PERMISSION_403_DENIED_RBAC` on `PUT`, the denial is retained in A's
  `bifrost.system.audit_log`, and the stored policy reads back unchanged.
  Audit staging uses the existing nonblocking outbox (`audit::authorize`).
  Passed.
- Mutation check: with the `expire_partitions` call removed from
  `run_maintenance`, the journey fails at "a query admitted during the held
  append reads only A's unexpired rows" (the three-day-old rows are still
  returned). Restored.
- Hot-path wait audit (source): expiration code appears only in
  `vala-bifrost-redux/src/forge/{expiration,gc,worker,phase,metrics}.rs`, the
  `tables` declaration resolver (called by Forge and the server's expiration
  handlers only), `vala-sql` policy, operator-candidate and Forge-task
  queries, and `wyrd-server/src/bifrost/expiration.rs`. Nothing under
  `scribe/`, `gate/`, `oracle/` or the ingest and query handlers references
  it, so no ingest, Scribe admission, group commit or query path waits on or
  looks up a policy. Expiry commits under the table's existing Forge claim,
  which Oracle never takes.
- Mechanical deviation: in this journey the policy is set over HTTP. A
  browser and a CLI subprocess cannot share one Rust Forge fixture, so the
  panel and the CLI are proven against the same routes and policy rows in
  their own journeys (S01b): the browser sets and clears a horizon and the CLI
  sets, reads back, changes and clears one. All three surfaces write the same
  `vala.table_expiration_policies` row through the same handlers, and this
  journey proves what Forge does with that row.
- Pre-implementation failure: not observed; the Forge strategy and routes
  preceded this journey.
- Review r1 rerun: after the FIND-TASK-009-1/2/3 fixes the journey passed
  again under the command above (with `WYRD_FORGE_PRODUCTION_GEOMETRY=1`).
  Hot-path audit unchanged: the fixes add one cutoff statement per candidate
  table per leader maintenance pass and one per claimed commit, both on the
  maintenance timer; no ingest, Scribe, query or Oracle path is touched.

### S03b — Background discovery and consumer configuration

Maps: REQ-031.

With no fresh writes, exercise the normal maintenance timer, leader turnover and later Scribe promotion against an eligible table. Assert policy remains durable and subsequent passes discover newly eligible published files. Exercise declared consumer policies through the shared owner: absent RUM policy retains; usage applies the explicit 13-calendar-month default/minimum and accepts longer history; deployment-owned trace/profile policies are not tenant-writable. Keep read-time visibility assertions in TASK-006/007. Actual consumer-table wiring proof is recorded in those tasks’ dependent scenarios after TASK-009 lands.

Proof owner/tier: Forge scheduling/SQL integration using existing registered tables; connected consumer proof in TASK-004 S05b, TASK-006 S01b, TASK-007 S02b and TASK-008 S05a;

RED target: caller-specific dispatch, a hidden tenant horizon or expiration discovery requiring foreground writes;
record the exact failing assertion/command before implementing it.

Evidence:

- `expiry_discovers_quiet_tables_after_leader_turnover_and_late_promotion`
  (same file and command as S02a): a policy is stored on a quiet table, the
  promoting leader resigns before any maintenance, and a successor with empty
  volatile maintenance sets and no fresh write removes the expired file and,
  because the table rejoins its maintenance sets, reclaims its object. A file
  Scribe promotes later into an expired day is removed by the next pass.
  Discovery reads `vala.bifrost_tables` + `vala.table_expiration_policies` in
  one operator statement every pass (`list_expiration_candidates_for_operator`,
  proven in `crates/vala/vala-sql/tests/integration/pg_table_expiration.rs::policies_are_tenant_scoped_and_listed_for_forge`).
- Pre-implementation failure: not observed for discovery (implemented in
  S02a). Mutation check: dropping the post-expiry membership refresh
  fails the test at "the expired table rejoined maintenance and its object was
  reclaimed".
- Normal timer: the production `maintain` loop (`forge/scheduler.rs`) calls
  `run_maintenance`, whose first step is `expire_partitions`
  (`forge/gc.rs`). Tests drive the same loop through its trigger; the fixture's
  quiet mode defers the periodic tick by design, so the periodic tick itself
  is source-cited, not timed.
- Consumer declarations through the shared owner:
  `wyrd-spec::vala::expiration::tests::{tenant_writes_follow_the_declaration, effective_horizon_resolves_policy_default_and_minimum, cutoff_counts_calendar_months_and_days}`
  (absent RUM-style `TENANT` policy retains; a 13-calendar-month
  default/minimum applies, accepts longer and refuses shorter; deployment
  declarations refuse tenant writes and clears) and
  `vala-bifrost-redux::tables::tests::table_expiration_resolves_declarations`
  (built-in const, dataset default, retained otherwise). Consumer table
  bindings are those tasks' proof.
- FIND-TASK-009-3 closure (review r1): `expire_table_partitions` refreshes the
  table's maintenance membership for every discovered table with a cutoff,
  right after loading it and before the empty-selection returns, so a
  successor leader keeps reclaiming what an earlier term's removal replaced.
  Test `partition_expiry.rs::emptied_quiet_table_is_reclaimed_after_leader_change`:
  every live file of a quiet table is expired by one leader under a six-hour
  reader window, the leader resigns, and the successor (no fresh write,
  nothing left to remove) keeps both objects inside the window; past it, the
  table keeps only its emptied head snapshot, both removed objects are
  deleted and their `vala.file_list` rows settled, while an unpromoted hot
  file in an expired day and another tenant's same-named table's object
  remain. The case with newer live files remaining takes the same path (an
  empty selection on the successor) and is already covered within one term by
  `expiry_respects_custody_roots_then_hands_off_to_reclamation`. Mutation
  check: refreshing membership only after a removal fails the test (the
  removed objects are never reclaimed).

## Verification and handoff

Use the existing Forge journeys in `crates/wyrd/wyrd-testing/tests/bifrost/forge/`,
Scribe/server siblings, redux Forge integration modules, vala-sql Postgres
integration modules and the production UI browser owner
`wyrd-ui/src/lib/ui-pages.integration.test.ts` (`mise run test:identity:ui`).
HTTP/CLI tests exercise the actual server contracts.
Do not add test-only production controls or guess new test names/selectors.

Owning lanes from `mise.toml`/`TESTING.md`: `mise run test:sql`,
`mise run test:bifrost:integration:redux`, `mise run test:bifrost:journey:forge`,
`mise run test:bifrost:journey:scribe`, `mise run test:bifrost:journey:server`,
`mise run test:cli:journey`, `mise run test:identity:ui` and `mise run ui:check`. Use `mise run test:principals:integration`
for changed runtime OpenAPI/authorization contracts. Record each new test's exact
supported focused command before RED, preserving the lane's Postgres/emulator setup.

Run the affected subsets, `mise run fmt`, `mise run lints`,
`mise run codegen:check`, `mise run check:tenant-isolation`,
`mise run check:deps` and `mise run check:storage:drift`, plus the affected UI checks. Serialize Cargo/artifact/service use per the
runbook. Source-based hot-path audits accompany deterministic concurrency proof;
no benchmark or synthetic host load is required. Integrated closeout owns `gate`.

Final verification, on merge `766ac1f47` (task commits through `c5845bcd7`
plus `change/wyrd-ui-refresh`, whose merge changed only process documents):

- `mise run fmt`, `mise run lints`, `mise run codegen:check`,
  `mise run check:tenant-isolation`, `mise run check:deps`,
  `mise run check:storage:drift` and `mise run ui:check` (11 files, 123
  tests): all exit 0. `mise run test:principals:integration` passed after the
  routes landed; no runtime OpenAPI or authorization change followed.
- Focused tests, one Postgres session, all passed: `wyrd-spec`
  `vala::expiration::tests::` (4); `vala-bifrost-redux`
  `tables::tests::table_expiration_resolves_declarations` and
  `forge::expiration::tests::manifest_prune_opens_only_manifests_that_may_hold_expired_days`;
  `vala-sql` `pg_table_expiration::` (1); redux integration
  `forge::partition_expiry::` (5); `wyrd-testing` server `expiration::` (2)
  and forge `partition_expiry::` (1); the CLI `expiration_journey`; and the
  browser expiration test, with the commands recorded above.
- Authority updated: `architecture/bifrost-design.md` (maintenance pass order;
  partition expiry under Convergence, retention, and cleanup) and
  `architecture/wyrd-security-posture.md` (expiration authority under Tenant
  and data isolation).

Return IMPLEMENTED with evidence and behavioral/TDD status to the orchestrator;
that is not task PASS. The orchestrator invokes independent Codex `$wyrd-task-review`
on an immutable candidate. On FIX_REQUIRED, the original implementer uses
`$wyrd-implement` with the review-produced remediation and updates evidence in place.
Do not self-review, merge, push, spawn a reviewer or rewrite approved behavior.
A material ambiguity returns SPEC_REVISION_REQUIRED with the exact missing decision;
private mechanics remain implementation-owned.

## UI performance remediation

Audit: `review/ui-performance-audit/TASK-009.md` (UIPERF-009-1..3, all
blocking). Pre-fix commit `ea8f60ea1`; all three are closed.

- **UIPERF-009-1, closed: bounded listing.** `GET /v1/bifrost/expiration`
  now takes `limit` (1–200, default 100) and `cursor`, and returns
  `next_cursor` (`TableExpirationListQuery`, `TableExpirationList.next_cursor`
  and the page constants in `wyrd-spec/src/vala/expiration.rs`). The one
  statement, `vala-sql` `list_expirable_page`, applies eligibility in SQL before
  the `LIMIT`: either the fqn is one of the built-ins whose deployment
  declaration may expire (the handler derives these from the declaration
  owner), or it starts with `bifrost.datasets.`. It reads at most `limit + 1`
  rows after the cursor (`fqn > $cursor`, ordered by fqn). New migration
  `20261126009000_bifrost_tables_active_fqn.sql` adds the partial index
  `(data_tenant_id, fqn) WHERE status = 'active'`, so pages skip deprecated and
  quarantined registrations. The Settings page forwards `?cursor=` and shows
  "First tables" / "Next tables" links. It never fetches pages automatically
  and never runs a count query. The CLI `wyrd expiration list` gains
  `--limit` and `--cursor`. Pinned by:
  `vala-sql` `pg_table_expiration::pg_tests::expirable_tables_page_in_one_bounded_statement`
  (one sqlx statement and at most `limit` rows per page; retained built-in,
  deprecated and other-tenant rows never appear; each eligible row appears
  once, in order). Also by
  `wyrd-testing` server `expiration::expiration_listing_pages_through_every_table_once`
  (HTTP cursor walk, limit 0/201 and an empty cursor refused with
  `WYRD_SPEC_400_VALIDATION`), the CLI journey (`list --limit 1`, then
  `--cursor`), and the browser test (a cursor load is exactly
  `GET /v1/bifrost/expiration?cursor=…`).
- **UIPERF-009-2, closed: no reload after set or clear.** The `set` and
  `clear` actions return the server's `TableExpirationView`. The forms use
  `use:enhance`, and the callback replaces that one row and calls
  `applyAction`, with no `invalidateAll`. A server refusal shows its problem
  against the rows already on the page. Browser validation (`required`,
  `min=1`) stops a locally invalid form before any call. Native posts still
  work without JavaScript. Pinned by the browser test
  `an administrator sets and clears a table horizon in Settings…`. It records
  every backend request except the hook's per-request session check. A set,
  a server-refused set (1300 months) and a clear each send exactly one
  `PUT`/`DELETE`, with no listing, directory, role or session-enumeration
  reload, and the row shows the result in place.
- **UIPERF-009-3, closed: one statement per write.** `put` and `clear` each
  lock the active registration in a `FOR UPDATE` CTE and write in the same
  statement. `clear` returns whether the registration exists. The handlers
  run the declaration check first. Only a refused write reads the
  registration (`get_registered`), and an unregistered name still reports
  `WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND` before any declaration refusal.
  Pinned by
  `pg_table_expiration::pg_tests::writes_check_the_registration_in_their_one_statement`
  (one statement for set, overwrite, clear and repeated clear; unregistered
  and other-tenant names change nothing) and
  `a_write_cannot_outlive_a_concurrent_deactivation` (a write racing an
  uncommitted deactivation that holds the row lock stores nothing). The
  server journeys cover the 404 precedence for an unregistered table with an
  invalid horizon.

Counts: HTTP requests are TASK-009 backend calls, excluding the hook's
session check and the unchanged shared layout reads. The "before" layout
reload on a native form post is noted separately. Statements are domain SQL,
plus the TenantConn binding, BEGIN and COMMIT/ROLLBACK in parentheses.
"Before" statement counts come from the audit's source-derived budget.
"After" counts are pinned by the sqlx statement-count tests. Latency is the
median of 5 runs against the in-process `WyrdTestServer` and repository
Postgres, at `ea8f60ea1` (before) and this fix (after). Same seed: one tenant
with 150 registered datasets plus its registered built-ins (153 expirable
rows). The measurement used a temporary uncommitted test.

| Page / interaction | HTTP requests before -> after | SQL statements before -> after | Sequential waves before -> after | Measured latency before -> after |
|---|---|---|---|---|
| Data expiration page load (listing GET) | 1 -> 1 (bounded page of 100) | 1 (4), unbounded, 153 rows -> 1 (4), at most 101 rows | 1 -> 1 | 6.78 ms -> 4.33 ms |
| Set horizon (successful submit) | 2 (PUT, then list GET), plus 5 layout/hook reads on the native reload -> 1 (PUT) | 3 (2 PUT + 1 list; 9 with tx) -> 1 (4 with tx) | 2 (mutation, then reload) -> 1 | 10.60 ms (PUT + list) -> 3.79 ms (PUT) |
| Clear horizon (successful submit) | 2 (DELETE, then list GET), plus layout reload -> 1 (DELETE) | 3 (9 with tx) -> 1 (4 with tx) | 2 -> 1 | 9.22 ms (DELETE + list) -> 3.12 ms (DELETE) |
| Server-refused set/clear | 1 mutation + 1 list GET -> 1 mutation | 1–2 + 1 list -> 1 (`get_registered` only on the refusal path; 0 on RBAC refusal) | 2 -> 1 | not measured separately |
| Locally invalid form | 0 mutation + 1 list GET (native render) -> 0 (browser validation) | 1 -> 0 | 1 -> 0 | not measured |

The PUT and DELETE routes alone measured 4.37 ms -> 3.79 ms and
5.25 ms -> 3.12 ms. This is the single-statement write without the
preliminary SELECT.

Commands run (all passed):

- `mise run fmt`; `cargo clippy --locked -p wyrd-spec -p vala-sql -p wyrd-server -p wyrd-cli -p wyrd-testing -p wyrd-sdk-ts --all-targets -- -D warnings`
- `mise run codegen:regen` (no generated diff: the list types are not in the generated TS set, and OpenAPI is derived at runtime)
- `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p vala-sql --test integration -E 'test(/pg_table_expiration::/) | test(/pg_scribe_batch_commits::/)'`: 16 passed
- `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E "test(/expiration::/)"'`: 3 passed
- `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo test --locked -p wyrd-cli --test cli -- --test-threads=1 expiration'`: 1 passed
- `(CARGO_BUILD_JOBS=4 mise run ts:build ::: ts:build:testing ::: build:server && mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'sets and clears a table horizon')`: 1 passed
- `mise run ui:check` (14 files, 168 tests), `mise run codegen:check`, `mise run check:tenant-isolation`, `mise run ts:format`, `mise run ts:lints`, `mise run ts:typecheck`: all exit 0

Not covered: a browser walk to a real second page needs more than 100
registered datasets. Server paging and cursor forwarding are pinned
separately instead (Rust, HTTP, CLI and browser tests above). The listing's
query plan was not pinned, because the planner picks sequential scans on
tiny test tables. Boundedness is pinned by the rows-per-page and
statement-count assertions.

### UI performance remediation r1 (review `review/uiperf-009-r1/`)

- **UIPERF-009-1: plan inspection, plus one SQL fix.** I ran
  `EXPLAIN (ANALYZE, BUFFERS)` against repository Postgres on the exact
  `list_expirable_page` text with production bindings: the server's three
  expirable built-ins, prefix `bifrost.datasets.`, `LIMIT 101`, under the
  tenant's `TenantConn` with forced RLS. The scratch test that ran it was not
  committed. The seed had two tenants. Each had 30,000 datasets (about 57%
  active, the rest deprecated or quarantined and interleaved by name), six
  built-in names (three retained), policies on about 20% of active rows, and
  `ANALYZE` run first.
  - **Inspected plan:** a Merge Left Join of `Index Only Scan using
    bifrost_tables_active_fqn_idx` (Index Cond `data_tenant_id = … AND
    fqn > $cursor`) and `Index Scan using table_expiration_policies_pkey`.
    The active-row partial index prunes inactive registrations. The cursor is
    an index seek. The eligibility `OR` is a residual filter on rows already
    in the walk: one built-in row was removed on the first page, none on the
    continuation. The other tenant is excluded by the index condition.
  - **Defect found:** on the continuation page (`cursor =
    bifrost.datasets.d015000`), the policy side of the merge join had only
    the tenant as its index condition. It walked every policy row from the
    start of the tenant up to the cursor: 1,736 rows, 45 buffers, 0.869 ms.
    That work grows with how far you have paged.
  - **Fix:** the join now also carries `p.fqn > $4`. This is equivalent,
    because `p.fqn = t.fqn` and `t.fqn > $4`.
  - **Re-inspected plan:** both scans seek from the cursor. First page:
    registrations 101 rows / 9 buffers, policies 21 rows / 3 buffers,
    0.209 ms. Continuation page: registrations 101 rows / 9 buffers, policies
    21 rows / 3 buffers, 0.202 ms, down from 1,736 policy rows / 45 buffers /
    0.869 ms. Each page now costs the same wherever the cursor sits.
  - No permanent assertion on the plan tree. The rows-per-page and
    one-statement pins stay as they are.
- **UIPERF-009-2: zero-request invalid input.** The browser journey now
  types an empty and then a zero horizon and clicks Set. Each records no
  backend request (`backend(...)` is `[]`, after a 250 ms settle). The row
  still shows "Kept" and the stored policy stays null. Per the coordinator,
  the no-JavaScript fallback journey is out of scope; it is not a
  performance item.
- **UIPERF-009-3: count pinned at the HTTP seam.**
  `wyrd-testing` server `expiration::expiration_listing_pages_through_every_table_once`
  installs a process-global capture before the server starts. The capture
  keeps only sqlx statements emitted inside a `bifrost.expiration.*` handler
  span, which leaves out authentication and background Forge work. It
  counts the statements that touch `vala.bifrost_tables` or
  `vala.table_expiration_policies`. That leaves out the tenant binding with
  `BEGIN` and the `COMMIT`/rollback. Audit staging is asynchronous and runs
  no SQL.
  - Authenticated set, overwrite, clear and repeated clear each run exactly
    one such statement, the locking `WITH t AS …` write. Each listing page
    runs exactly one.
  - Mutation check: putting `get_registered` back in front of the PUT
    handler's write made the test fail with two `bifrost.expiration.put`
    statements. The handler was then restored.
  - The SQL leaf tests (`writes_check_the_registration_in_their_one_statement`,
    the concurrency test) are kept.

Commands (all passed):

- `mise run fmt`; `mise exec -- cargo clippy --locked -p vala-sql -p wyrd-testing --all-targets -- -D warnings`; `mise run ui:check` (168 tests)
- `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E "test(/expiration::/)" && cargo nextest run --locked -p vala-sql --test integration -E "test(/pg_table_expiration::/)"'`: 3 and 5 passed
- `mise run build:server && mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'sets and clears a table horizon'`: 1 passed
