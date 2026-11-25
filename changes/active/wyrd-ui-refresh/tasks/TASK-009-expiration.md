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

Evidence: pending implementation.

### S01b — Eligibility, bounds and authority

Maps: REQ-031.

With expirable and non-expirable tables and the declared usage minimum, submit unsupported-table and below-minimum horizons through HTTP, the CLI and the admin UI panel. Assert exact stable errors, unchanged policy/data, and audited refusals for a principal without tenant-admin authority and for cross-tenant attempts. Confirm tenant callers cannot alter deployment-owned policies; audit delivery failure is logged/counted without changing the authorization result.

Proof owner/tier: Real server HTTP and CLI journeys, a production browser journey for the panel's refusal states, plus SQL RLS and permission/audit owner seams;

RED target: missing declared eligibility/bounds or ineffective tenant/admin enforcement;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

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
  TDD: written with the prune function, not before it (process violation).
  Mutation check: forcing the prune to open every manifest fails the test.

### S02b — Protected roots and reclamation

Maps: REQ-031.

With an expired eligible partition, an existing pinned reader, unpromoted Scribe files and an unresolved Forge attempt, run expiration and snapshot/cleanup passes. Live-snapshot removal respects publication custody; protected objects remain readable until their existing reader/custody roots permit removal. Settle/recover through real owners and run maintenance again: snapshot expiry and cleanup reclaim only proven unreferenced objects and settle file-list state. Retry/takeover preserves the known effect and never deletes a newly retained input; policy changes are revalidated before destructive commit.

Proof owner/tier: Forge/Scribe/SQL recovery integration plus real Forge reader journey;

RED target: expiration bypassing existing roots/fences or failing to hand off safely to existing cleanup;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03a — Tenant admin expiration journey with concurrent ingest

Maps: REQ-031.

Using the real registered-table API, create two tenants with older and newer partitions. Tenant A admin sets its table horizon in the tenant Settings expiration panel (real browser against the BFF/server), and the CLI reads back and changes the same policy over HTTP. Trigger the production Forge maintenance path while deterministic fixtures hold an admitted concurrent append/query. Assert only A’s older partitions leave the current table, the accepted append survives and ACKs without waiting for expiration, queries keep their existing admission path, and tenant B is untouched. An unauthorized principal then attempts the same policy change: exact refusal is audited and the stored policy stays unchanged. Audit delivery uses the existing nonblocking outbox.

Proof owner/tier: Connected browser panel/HTTP/CLI → WyrdTestServer + repository Postgres/storage → Forge → authorized query journey (production browser test owner via `mise run test:identity:ui`); source-based hot-path wait audit;

RED target: disconnected policy/Forge flow, tenant leakage or a new foreground dependency on expiration;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03b — Background discovery and consumer configuration

Maps: REQ-031.

With no fresh writes, exercise the normal maintenance timer, leader turnover and later Scribe promotion against an eligible table. Assert policy remains durable and subsequent passes discover newly eligible published files. Exercise declared consumer policies through the shared owner: absent RUM policy retains; usage applies the explicit 13-calendar-month default/minimum and accepts longer history; deployment-owned trace/profile policies are not tenant-writable. Keep read-time visibility assertions in TASK-006/007. Actual consumer-table wiring proof is recorded in those tasks’ dependent scenarios after TASK-009 lands.

Proof owner/tier: Forge scheduling/SQL integration using existing registered tables; connected consumer proof in TASK-004 S05b, TASK-006 S01b, TASK-007 S02b and TASK-008 S05a;

RED target: caller-specific dispatch, a hidden tenant horizon or expiration discovery requiring foreground writes;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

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

Return IMPLEMENTED with evidence and behavioral/TDD status to the orchestrator;
that is not task PASS. The orchestrator invokes independent Codex `$wyrd-task-review`
on an immutable candidate. On FIX_REQUIRED, the original implementer uses
`$wyrd-implement` with the review-produced remediation and updates evidence in place.
Do not self-review, merge, push, spawn a reviewer or rewrite approved behavior.
A material ambiguity returns SPEC_REVISION_REQUIRED with the exact missing decision;
private mechanics remain implementation-owned.
