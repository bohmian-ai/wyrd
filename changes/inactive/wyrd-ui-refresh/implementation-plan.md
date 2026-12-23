# Wyrd UI refresh: orchestrator implementation plan

> Historical implementation plan for the original TASK-001–TASK-010 packet.
> Its nine-task sequence, automatic review instruction and minimum-query/packed
> read criteria are superseded for closeout execution. Do not schedule from this
> file. The approved closeout has exactly three sequential tasks; use
> [current design notes](design/notes.md) and [closeout standards](design/closeout.md).
> Existing task records remain evidence of prior work, not current instructions.


Status: proposed execution plan. Contract: [SPEC-wyrd-ui-refresh revision 3](spec.md),
approved by the maintainer on 2026-11-25 (revision 2 approved earlier that day);
the 2026-11-25 maintainer amendment adds TASK-009. Exactly nine implementation tasks.
This document schedules and coordinates those tasks; the spec alone defines
behavior and each task owns its acceptance/evidence entries.

The maintainer explicitly requests one worktree per implementer and independent
Codex `$wyrd-task-review` after implementation, with required remediation returned
to the implementer. This is the standing review instruction for execution of
this packet; do not ask permission again before each authorized task review.
Writing this plan does not launch implementation, create worktrees or authorize
Git commits/pushes. At execution launch establish caller authorization for local
worktree/branch/candidate-commit/integration operations once. Never infer permission
to push, publish, deploy or delete existing worktrees from task approval.

## Nine tasks and their actual dependencies

| Task | Complete outcome | Start | Inputs needed before full task review |
|---|---|---|---|
| [TASK-001](tasks/TASK-001-core-pages.md) | Home; exact Service, Model and Data overview pages and actions | Existing baseline | None |
| [TASK-002](tasks/TASK-002-observe.md) | Observe Overview, signal drill-downs, GenAI removal and Save as dashboard | Existing telemetry | TASK-003 dashboard creation for the copy journey |
| [TASK-003](tasks/TASK-003-saved-analytics.md) | Durable definitions/revisions/sharing, common execution, Service Charts and Observe Dashboards | Existing contracts/Oracle/view engine | TASK-001 Service host/exact selection |
| [TASK-004](tasks/TASK-004-usage.md) | Meter/recovery/shared object path, aggregate delivery/read clients and Usage UI | Existing Scribe/storage | TASK-009 for S05b physical-expiry proof only |
| [TASK-005](tasks/TASK-005-gateway.md) | Gateway metadata, pricing/pinned budgets, controls, quota presentation and Secrets-linked UI | Existing Gateway/Secrets | None |
| [TASK-006](tasks/TASK-006-platform-performance.md) | Safe native server traces, platform metrics/read APIs and Performance/trace UI | Existing tracing/auth/outbox | TASK-009 for S01b physical-expiry proof only |
| [TASK-007](tasks/TASK-007-query.md) | Query workbench, actual executed profiles/history, chart/query saving | Existing Oracle/query page | TASK-003 definitions/save APIs and Service population handoff; TASK-009 for S02b physical-expiry proof only |
| [TASK-008](tasks/TASK-008-rum.md) | Browser SDK/relay ingestion, source-map tooling, tenant analysis/explorer | Existing auth/storage/signals | TASK-003 shared analytics and TASK-004 event/source-artifact accounting; TASK-009 for S05a event physical-expiry proof only |
| [TASK-009](tasks/TASK-009-expiration.md) | Tenant-configured generic background table expiration: HTTP policy API, CLI, tenant-admin Settings panel and Forge integration | Existing catalog/Forge/SQL | None; consumers supply their own table wiring proof |

Each task includes the server, contract, migrations, generated/client projections,
UI and tests its outcome requires. Internal scenario ordering is not another
set of tasks. Do not split these nine into separate backend/frontend/foundation
work items without a new maintainer instruction. Review-produced remediation
records repair the original task; they are not additional feature tracks.

All nine may begin independent scenarios concurrently, subject to machine capacity
and shared-file ownership. Before a consumer's dependent scenario runs, integrate
the real producer output into the change branch and update that consumer worktree.
Publish contract changes early for coordination, but fixture contracts and an
unreviewed draft are not an integrated dependency or completion evidence.

The full-task review dependency graph is acyclic:

```mermaid
flowchart LR
  T1[001 Core pages] --> T3[003 Saved analytics]
  T3 --> T2[002 Observe]
  T3 --> T7[007 Query]
  T3 --> T8[008 RUM]
  T9[009 Expiration] --> T4[004 Usage]
  T9 --> T6[006 Platform]
  T9 --> T7
  T9 --> T8
  T9 --> C[Integrated closeout]
  T4 --> T8
  T4 --> C[Integrated closeout]
  T5[005 Gateway] --> C
  T6[006 Platform] --> C
  T2 --> C
  T7 --> C
  T8 --> C
```

An edge means the final consumer proof needs the producer's reviewed implementation;
it does not prohibit independent producer/consumer development. TASK-003 must not
wait for TASK-007's full workbench: it owns the minimal handoff support in the
existing Query page so its Service chart scope journey already works. TASK-007
then preserves/extends that behavior. TASK-002 owns the Overview copy action;
TASK-003 supplies the common create/copy capability and dashboard destination.
TASK-003 does not depend on TASK-002, preventing a review cycle. TASK-008 also
requires TASK-004 before full task review: event/source-artifact accounting proof
cannot be deferred to closeout. SDK, ingestion and source-map work may still start
independently; closeout rechecks the integrated seam after task PASS.

TASK-009 has no start/review predecessor. Its generic mechanism is proved through
existing catalog/Forge fixtures, without waiting for consumer task review.
TASK-004 S05b, TASK-006 S01b, TASK-007 S02b and TASK-008 S05a wait for its reviewed
output only for physical-expiry proof; their other scenarios remain independent.
This keeps TASK-004 → TASK-008 acyclic. Read-time visibility stays in TASK-006/007;
source-artifact cleanup stays with TASK-008's object inventory/storage owner.
Revision 3 is approved, so TASK-009 executes;
existing revision-2 execution identities/evidence are preserved. TASK-004/006/007/008
retain `spec_revision: 2` as their original execution base; their amended physical-
expiry scenarios additionally require TASK-009 output.

## Orchestrator responsibilities

1. Read the approved spec, finalized design, nine tasks and repository workflow.
   Confirm the spec revision and preserve all existing packet/mock/local changes.
   The current baseline is `24b19868e`, including PR #244. Fetching newer main or
   changing that baseline is a caller decision, not a requirement of this plan.
2. Before worktrees fork, put the complete approved packet and current mock into
   the shared change-branch snapshot using caller-authorized Git actions. This
   packet is currently local work; a branch made from an older commit will not
   automatically contain untracked design/spec/task files. Do not silently omit
   them, force-stage ignored files, discard edits or manufacture approval.
3. Create one task branch/worktree per implementer from that recorded change
   snapshot. Record task path, implementer, worktree, start/base commit, candidate
   commit, current status, dependencies and latest review/verdict in this document's
   execution record when execution starts. Do not invent task completion now.
4. Delegate each complete task with `$wyrd-implement`; add `$wyrd-ui` for UI work.
   Give its worktree, approved revision, exact task and ownership. State explicitly
   that other implementers are working and their changes must not be reverted.
5. Coordinate shared contract/file edits and real dependency updates below. Keep
   independent implementers active; do not launch a separate contract task or
   require the whole backend to finish before UI work.
6. When an implementer returns IMPLEMENTED and required producer outputs are
   integrated, establish an immutable candidate and invoke independent Codex
   task review. An implementation report alone does not authorize integration.
7. Send FIX_REQUIRED to the original implementer with the review's remediation
   record; collect its updated proof and run focused independent re-review.
8. Integrate passing candidates one at a time, check affected dependency closure,
   release waiting consumer scenarios and finish integrated proof. Do not expand
   behavior to satisfy a reviewer preference unsupported by the spec/authority.

Use task status `proposed → ready → in_progress → review → complete` per the
repository workflow. The caller/orchestrator marks tasks ready when assigning
execution against the approved contract and records completion only after PASS.
Do not create a new product readiness or approval process.

## Worktree and shared-file coordination

Worktrees isolate edits, not domain semantics, test services or build resources.
Each implementer owns its task's feature files. The orchestrator coordinates the
following collision points without creating further implementation tasks:

| Shared owner | Coordination |
|---|---|
| Card detail route | TASK-001 owns overview composition; TASK-003 integrates its Charts placement after the host lands. Do not replace each other's page. |
| Query route | TASK-003 first adds minimal structured Service-context handoff; TASK-007 consumes/preserves it when completing the workbench. Serialize edits to this route. |
| Observe layout | TASK-002 owns Overview/nav removal; TASK-003 owns dashboard destination; TASK-008 owns RUM destination. Integrate small navigation changes sequentially through existing layout. |
| Tenant Settings and platform shell | TASK-004 adds Usage, TASK-005 Gateway and TASK-006 platform Performance and TASK-009 the tenant-admin expiration panel to the merged shell owners. Never copy the mock shell into production. |
| Oracle and query protocol | TASK-003 owns Service population restrictions; TASK-007 owns executed profiling. Coordinate shared entry-point/codec changes before editing; compose both on the updated baseline. |
| ScribeOutbox/peer/catalog/boot | TASK-004 aggregate delivery, TASK-005 metadata, TASK-006 private diagnostics and TASK-007/TASK-008 recording reuse the same owners. Serialize overlapping hunks; no parallel pipeline or common-file overwrite. |
| Forge and expiration policy | TASK-009 owns the new generic expiration strategy, durable tenant/table policy, declaration validation and shared API/client contract. TASK-004/006/007/008 own their table eligibility/configuration inputs; coordinate catalog/boot/Forge/vala-sql roots before edits. No caller-specific expiry job or hot-path policy lookup. |
| SQL migrations | Allocate unique ordered migration identities before authoring; each task owns its migration. TASK-009 reserves `20261125009000`–`20261125009999` in the owning SQL trees. Never edit an applied migration or renumber a reviewed migration without rechecking affected setup. |
| Spec/auth/catalog/generated roots | Domain types live in their own modules; registration, permissions, generated exports/error catalogs and schema roots are integrated sequentially. Regenerate from canonical sources after integration, never hand-merge generated content. |
| Architecture and docs | Domain tasks own their relevant sections; serialize overlapping sections and keep one authoritative contract. The approved narrow SYSTEM_OWNER extension is explicit, not an inferred tenant-access exception. |
| Shared browser/test fixtures | Extend existing fixtures at their owner; avoid nine competing changes to the same support file. Reserve an integration window for shared harness updates. |

Before conflicting edits, the worker tells the orchestrator the shared file and
needed change. The orchestrator assigns the edit window/owner and communicates the
result to affected workers. This is a reversible implementation scheduling choice,
not an additional feature task. Do not require a patch-generation framework or
separate scaffolding package. Ordinary adjacent private files are not prohibited.

For builds, use worktree-local output directories and keep separate checkouts of
Node/native outputs. If multiple worktrees share a Cargo target or artifact directory,
serialize all Cargo-backed commands against it as TESTING.md requires. Separate
outputs can run concurrently only within available RAM/CPU/disk. Serialize any
repository service lifecycle commands that would stop/reset another worker's
Postgres/identity/storage fixtures; preserve isolated per-test databases. Do not
run nine broad gate jobs or synthetic load generators on the same host.

## Implementer invocation

Give each implementer this instruction with concrete paths and identities:

> Work only in `<task-worktree>` on `<task-branch>` using `$wyrd-implement`
> (and `$wyrd-ui` for UI). Implement `changes/active/wyrd-ui-refresh/tasks/<task>.md`
> against its approved SPEC-wyrd-ui-refresh revision. Apply the maintainer hard
> rules below (mock fidelity; UI Bifrost query audit) to every page and route you
> add or touch. You own this task's complete
> capability and its evidence. Other implementers are working in separate worktrees;
> do not revert their changes. Follow the orchestrator's shared-file ownership and
> real dependency handoffs. Implement in cohesive increments under the current
> `$wyrd-implement`, covering every scenario, and update their evidence in place.
> Bug fixes start from a failing regression test where practical. Reuse current owners. Return IMPLEMENTED with immutable
> diff/candidate reference, proof and limits; do not review yourself or
> launch reviewers. On a supplied validated remediation, fix it in this worktree
> with `$wyrd-implement`, preserving previously satisfied behavior.

An implementer can finish independent scenarios before its producer lands. It
continues useful in-scope work while awaiting that input, but cannot mark the
consumer journey implemented based on mocks. A real external blocker or material
contract ambiguity is reported precisely under the existing workflow, not hidden
as a disabled UI or an invented additional task.

## Codex task review and remediation loop

The maintainer has explicitly requested these task reviews as part of execution.
The orchestrator, not the implementer, invokes the repository's `$wyrd-task-review`
with a fresh Codex review context. Do not substitute the implementer’s self-check
or a single unvalidated reviewer summary for that skill.

Supply the reviewer:

- Repository/task review worktree and original task path and applicable approved spec revision.
- Exact task base and candidate commits, actual cumulative diff and scenario evidence.
- Integrated predecessor identities and any prior review/finding/remediation paths.
- Applicable authority and scoped owners; no requested verdict.
- The maintainer hard rules below as review criteria. An unjustified mock difference
  is a finding. For every UI route that reads Bifrost, the reviewer independently
  counts the actual queries per page load and interaction from the load functions and
  BFF routes. It reports fan-out, repeated reads, missing tenant/time pruning
  predicates, aggregation outside SQL, inexact aggregates or a missing query-count
  regression test.

Use an immutable review checkout/detached worktree where practical; the task source
must not change during review. Reports/remediation files go under a new packet
`review/<review-name>/` directory, not into production source. No implementation
edits in the reviewer checkout. Preserve task branch/base refs for cumulative
inspection and make review-produced reports available to the original implementer.

The Codex review coordinator follows `$wyrd-task-review`'s required independent
behavior discovery, boundary specialists where applicable and fresh validation.
It is not a single agent simulating its own validator. Sensitive usage recovery,
platform isolation, sharing and RUM ingestion require the relevant boundary scope;
selection and omission reasons belong in the verdict as the skill requires.

- **PASS:** retain the verdict/candidate identity and queue integration. This is
  task completion; source changes after PASS invalidate its applicability.
- **FIX_REQUIRED:** send the verdict and review-produced `<task>-R<n>` record to
  the original implementer. It fixes code and/or evidence, records closure in the
  existing scenarios, returns a new immutable candidate, and receives focused
  independent re-review. Keep the original cumulative base and prior candidate
  available; validate new findings independently. Do not use `$wyrd-plan` to turn
  each finding into another implementation track.
- **SPEC_REVISION_REQUIRED:** stop affected behavior and return the exact material
  question to the maintainer. Continue unrelated tasks; no silent reinterpretation.
- **BLOCKED:** resolve the named missing subject, authority, reviewer or access
  while preserving work. Routine local setup failures are implementation recovery.

After two unsuccessful remediation reviews, report the unresolved cause and
convergence options under the review skill before attempting another redesign.
Do not auto-pass or endlessly restart a full audit. Review assesses required behavioral proof,
not per-scenario TDD order; records never invent historical RED.
No worker or reviewer may weaken assertions, ignore tests or add policy scope to
force acceptance.

## Integration and combined proof

Merge passing task candidates into the change branch sequentially using the caller's
authorized Git workflow. Bring integrated producer outputs into waiting worktrees
before their dependent acceptance scenario and full-task review. Record the new
base/correspondence if branch ancestry changes; never present a stale verdict as
proof of modified code. If integration conflict resolution changes behavior,
return affected changes for focused implementation proof and independent review.
Even a clean merge needs affected seam checks; it is not whole-change acceptance.

Keep each task's original base-to-candidate range navigable. Do not squash away the
source/evidence needed for immutable review or overwrite a previous review attempt.
The orchestrator records integrated commit/verdict references without duplicating
the task's acceptance scenarios or creating a second requirements ledger.

At integration, exercise actual connections:

- TASK-001 Service selection → TASK-003 chart population → TASK-007 Open in Query,
  save and executed profile; no implicit scope widening.
- TASK-002 Overview → TASK-003 persisted dashboard copy; shared definitions and
  viewer authorization also serve TASK-008 charts.
- TASK-004 accounts accepted Gateway/RUM/source-artifact data once, excludes its
  own output and TASK-006 private diagnostics, and preserves append ACK behavior.
- TASK-005 policy display reads enforcement-owner state while usage/cost analytics
  remain eventually visible; TASK-006 fleet views use closed existing registries.
- TASK-008 browser trace correlation remains tenant-authorized; TASK-006 platform
  navigation has no path into tenant Observe, Query or RUM data.
- TASK-009 policy API → Forge expiration → existing snapshot/object cleanup;
  TASK-004 usage, TASK-006 private traces, TASK-007 query profiles and TASK-008
  RUM consume declared eligibility and the correct tenant/deployment policy.
  Prove their actual stored files leave live snapshots only when eligible while
  concurrent ingest and query retain their existing paths; visibility windows,
  usage accounting custody and other tenants remain protected.

These seams instantiate existing spec obligations; they add no feature contract.
They supplement completed task proof, not defer TASK-008 accounting beyond its review.
The final candidate must retain all nine task verdicts and proof tied to its
integrated contents, including corrected mock comparisons for approved pages.

## Verification runners and evidence discipline

Each task lists its owning lanes and tests its own scenarios. Read the actual
mise task and harness before selecting focused commands. All commands run through
mise. Use repository-managed Postgres/emulators/identity setup, never production
credentials or a replacement fixture framework. Existing root/nested AGENTS and
TESTING.md determine feature sets, tier boundaries and SDK parity.

- UI type/component checks: `mise run ui:check` (it does not run real-browser
  integration files by default).
- Production browser test owner: `wyrd-ui/src/lib/ui-pages.integration.test.ts`
  and its existing related integration modules, selected with
  `WYRD_UI_INTEGRATION=1` by the server identity UI harness. The canonical
  environment-owning lane is `mise run test:identity:ui`; inspect its
  `test:identity:ui:inner`/`:suite` and Rust `identity_ui_e2e.rs` wrapper for focused
  invocation and required build/services. Do not substitute fixture-only Vitest
  component tests for these actual BFF/server browser journeys.
- Bifrost functional owners: `mise run test:bifrost:journey:scribe`,
  `:oracle`, `:observe`, `:server`, and the shipped SDK/MCP lanes as applicable.
- Gateway connected consumers: `mise run test:gateway:journey` uses local provider
  mocks and existing actual administration/inference surfaces.
- Durable SQL and storage seams: `mise run test:sql`,
  `mise run test:storage:e2e`, with the owning existing emulator lane when touched.
- Contract/projection checks: `mise run codegen:check`; applicable
  `check:tenant-isolation`, `check:deps`, `check:storage:drift`; Python authored
  stubs and TS N-API exports/typechecking under their package guidance.
- Rust/codegen/build commands sharing artifacts run sequentially. New test names
  are implementation-owned: after adding a test, confirm its actual selector and
  record the exact command before RED. Do not copy illustrative selectors into
  task evidence or claim unselected tests ran.

At whole-change closeout run the required broad aggregate `mise run gate` once
for the integrated cross-cutting candidate rather than also rerunning all its
component lanes as a checklist. Run any required proof not in that aggregate,
including actual page-specific visual comparisons, separately. No new benchmarks,
live-provider credentials or production-geometry qualification are required by
this packet. A red required check is fixed under the existing failure-routing
rules; scope drift returns to the approved-contract workflow.

Final immutable `$wyrd-change-review` remains a separate maintainer-requested
step after integrated implementation. This runbook's standing review instruction
covers per-task review/remediation; do not automatically complete/delete the active
packet or invoke final change review. Return the integrated outcome and evidence
to the maintainer for that instruction. Keep all packets and mocks intact.

## Enterprise handoff

There are nine OSS tasks; TASK-009 is generic expiration, not an enterprise feature task. Approved SaaS
billing mock/policy ownership remains in wyrd-enterprise. TASK-004 exports the
stable core consumption/freshness/cutoff contract; preserve the enterprise mock
and packets and hand that contract to the enterprise owner. Do not implement SaaS
caps, commercial plan terms, payment integration or fork-sync machinery in OSS.
Any enterprise execution uses its own approved packet/repo under its maintainer's
instructions; this runbook does not silently claim those offerings implemented.

## Agreed planning corrections — 2026-11-25

Exactly eight tasks and approved spec revision 2 are preserved. TASK-008 full review
requires TASK-003 and TASK-004. Query-history scenarios explicitly exercise creator
or history authority AND current source permissions. Bundled acceptance entries
are divided into smaller ordered cycles inside the same tasks. These changes
correct scheduling/proof without adding product requirements.

## Maintainer amendment — 2026-11-25

Revision 3 (approved 2026-11-25) adds REQ-031 and TASK-009 for generic background expiration. This
supersedes the earlier eight-task count and the execution decision that no new
expiry owner was in scope. Customer retention policy is configured by tenant
admins; deployment-owned system policy stays deployment-configured. Forge owns
physical table expiry; existing snapshot/GC safeguards and TASK-006/007 read-time
windows remain. TASK-009 is assigned to impl-009.
The original eight execution rows and historical decisions below are retained.

## Execution record

Launched 2026-11-25. Caller authorized local branches, worktrees, candidate
commits and sequential local merges into `change/wyrd-ui-refresh`; no push.
Change snapshot `e262ec5d7` (baseline `24b19868e` + committed packet). All eight
implementers run concurrently with worktree-local Cargo targets. Migration
version ranges are allocated per task (wyrd-sql and vala-sql).

| Task | Implementer | Worktree | Branch | Base | Candidate | Status | Migration range | Review |
|---|---|---|---|---|---|---|---|---|
| TASK-001 | impl-001 | `../wyrd-ui-refresh-TASK-001` | `task/wyrd-ui-refresh/TASK-001` | `e262ec5d7` | — | in_progress | `20261125001000`–`20261125001999` | — |
| TASK-002 | impl-002 | `../wyrd-ui-refresh-TASK-002` | `task/wyrd-ui-refresh/TASK-002` | `e262ec5d7` | — | in_progress | `20261125002000`–`20261125002999` | — |
| TASK-003 | impl-003 | `../wyrd-ui-refresh-TASK-003` | `task/wyrd-ui-refresh/TASK-003` | `e262ec5d7` | — | in_progress | `20261125003000`–`20261125003999` | — |
| TASK-004 | impl-004 | `../wyrd-ui-refresh-TASK-004` | `task/wyrd-ui-refresh/TASK-004` | `e262ec5d7` | — | in_progress | `20261125004000`–`20261125004999` | — |
| TASK-005 | impl-005 | `../wyrd-ui-refresh-TASK-005` | `task/wyrd-ui-refresh/TASK-005` | `e262ec5d7` | — | in_progress | `20261125005000`–`20261125005999` | — |
| TASK-006 | impl-006 | `../wyrd-ui-refresh-TASK-006` | `task/wyrd-ui-refresh/TASK-006` | `e262ec5d7` | — | in_progress | `20261125006000`–`20261125006999` | — |
| TASK-007 | impl-007 | `../wyrd-ui-refresh-TASK-007` | `task/wyrd-ui-refresh/TASK-007` | `e262ec5d7` | — | in_progress | `20261125007000`–`20261125007999` | — |
| TASK-008 | impl-008 | `../wyrd-ui-refresh-TASK-008` | `task/wyrd-ui-refresh/TASK-008` | `e262ec5d7` | — | in_progress | `20261125008000`–`20261125008999` | — |
| TASK-009 | impl-009 | `../wyrd-ui-refresh-TASK-009` | `task/wyrd-ui-refresh/TASK-009` | `52851447b` | — | in_progress | `20261125009000`–`20261125009999` | — |

### Orchestrator decisions

- 2026-11-25, TASK-008 S05a: no Bifrost row/partition expiry owner exists; Forge
  expires only snapshots and orphans. Per REQ-028 ("existing policies… do not invent
  a hidden RUM default") and bifrost-design ("without an established retention
  horizon, retain"), `bifrost.rum.events` follows the existing Bifrost retention.
  Artifact expiry uses object storage/inventory. No new expiry owner is in scope;
  the limit is recorded in evidence. TASK-004/006/007 were told to raise any
  physical-expiry mechanism with the orchestrator before building one.
- 2026-11-25, TASK-004→TASK-008 seam: `usage_source` matches BifrostNamespace
  exhaustively. Whichever of 004/008 integrates second adds
  `BifrostNamespace::Rum => UsageSource::OtherManaged`.
- 2026-11-25, maintainer: API-key sign-in returns 500 "role … is corrupt" for a
  hyphenated role name seeded by `scopedApiKey`. Workarounds are rejected; TASK-002
  fixes the root cause at the shared auth owner, test-first. The fix is either
  read-side acceptance or a stable create-time refusal, as the authority decides.

### Maintainer hard rules — 2026-11-25

These are implementation and review rules for every task in this packet. Implementers
apply them (see Implementer invocation), and each Codex task review checks them
(see Codex task review). They are packet rules, not repository skill changes:

1. **The mock is the source of truth for implemented UIs.** Production pages are held
   against `design/mock/`. Mock elements are not dropped or simplified for convenience.
   Shared components are extended to match. A deviation needs a contradicting spec or
   security rule cited in evidence. Reviews treat an unjustified mock gap as a finding.
2. **Every UI route is audited for correctness and speed, whether it reads Bifrost,
   the Card registry or any other server query.** Wyrd and its UI are a high-throughput
   system, and no implementation is approved until the UI is optimized. Bounded
   per-row fan-outs are defects too. Each task enumerates the per-page-load and
   per-interaction requests and SQL statements of every route it adds or touches. It removes N+1 and duplicate queries, combines same-table/range reads,
   runs independent reads concurrently, and proves partition-pruning predicates and
   exact aggregates. Queries follow the conventional standard and use Bifrost's built-in
   columns where they apply. It adds a query-count regression test and records a
   page → queries table in evidence. At integration the orchestrator audits the
   remaining UI Bifrost routes that no task touched.
- 2026-11-25, maintainer: the mock has no expiration page. TASK-009 builds one tenant
  admin Settings page, "Data expiration", in the existing Secrets list pattern: a row
  per expirable table with policy, effective horizon and inline set/clear. This ruling
  is its reference in place of a mock. TASK-009 Forge selection reads the live
  Iceberg snapshot's manifests, pruned by manifest-list partition summaries. It does
  not read vala.file_list, because rewrite outputs have no file_list rows.
- 2026-11-25, maintainer, TASK-004 Usage: the page shows the spec's 8 server sources in
  the mock's layout; the UI never regroups them into the mock's 4 groups. The Retained
  storage card shows "Stored, compressed" from a server-owned measure. "Accepted data
  it holds" and "Compression" show "Not measured". Stored bytes come from the live
  Iceberg snapshot's data files plus the tenant object inventory, never from summing
  vala.file_list.
- 2026-11-25, TASK-007: requested query profiles are recorded by the Oracle through a
  `QueryProfileRecorder` on `OracleBuildConfig`, at the terminal settle and on
  pre-stream failures, so timeouts before the first batch still reach history.
  Integration with TASK-003 checks the shared seams in oracle/mod.rs and query_stream.rs.
- 2026-11-25, maintainer, TASK-002 Overview: the Service description line is shown as
  the mock does. `CardSummary` gains `description: Option<String>`, projected from
  `ServiceSpec.description` for Service Cards only and None for every other kind. It is
  filled in the same list read and carried through every SDK and wyrd-design.md.
- 2026-11-25, maintainer, mock deviations (standing rule): implementations follow the
  mock. A deviation is allowed only where the mock shows data the server does not
  surface or have, or where the spec forbids the element. Accepted for TASK-001: no
  "NEEDS ATTENTION" header pill (REQ-003); no artifact Download link and no "space"
  metadata row; no Model "verified by" for Service-bound Verifiers (the Drift section
  names them); p95 not threshold-coloured; the Drift note reads "last 30d".
- 2026-11-25, maintainer: Change Requests no longer exist in Wyrd. Remove the Service
  page's Change Requests section; it is not built as an empty state.
- 2026-11-25, maintainer: spec revision 4 removes Change Requests (REQ-002 action and
  New Change Request button, REQ-003 Service section, verification table). TASK-001
  drops S01c and the Change Request links in S02b; its implementer edits the task file
  on its branch.
- 2026-11-25, maintainer: the revised `$wyrd-spec`, `$wyrd-plan`, `$wyrd-implement` and
  `$wyrd-task-review` skills (and TESTING.md, changes/implementation-execution.md,
  changes/spec-driven-development.md) govern the remaining work. Scenarios define
  coverage, not execution order. Increments are cohesive, and native artifacts are
  built once and reused. Review judges behavioral proof, not a per-scenario TDD
  verdict. Earlier "strictly test-first" notes in this plan are superseded.
- 2026-11-25, maintainer: spec revision 4 approval confirmed. Process for TASK-002–009:
  (1) each implementer sends a midpoint check-in before finishing a page or route: its
  page → queries plan and its list of mock differences; (2) before invoking Codex, the
  orchestrator checks that every spec-named surface (HTTP, CLI, each SDK, MCP where
  shipped, UI) exists, that changed Rust items have rustdoc and `# Errors`, that
  candidate-bound records of the scoped checks exist, that the query-count regression
  test exists and that mock differences are listed with rulings, and returns gaps to
  the implementer without review; (3) no rule changes reach in-flight tasks unless the
  maintainer asks.
- 2026-11-25, maintainer rulings on midpoint check-ins:
  - TASK-006: the Performance page's metrics read is one batched POST
    /telemetry/metrics/query per load (one authorization, one audit, server-side
    fan-out); no per-panel route. Its listed differences that are server data gaps or
    REQ-020 requirements are accepted.
  - TASK-005: the Limits card follows the mock, with no consumed/remaining/reset
    columns. The other listed differences are accepted. p50/p95 must be exact.
  - TASK-007: describe_table marks all seven managed envelope columns, and the UI
    groups them from that answer. The other listed differences are accepted. The
    RecordTable authored-SQL treatment is accepted, and TASK-004 keeps its semantic
    assertions.
  - TASK-009: no stats strip and inline row controls, per the expiration page ruling.
- 2026-11-25, TASK-001 r2 (FIND-TASK-001-17): showing the binding cadence on the Model Drift
  section needs one Card read per owning Service. The maintainer's original ruling, the
  "last 30d" note, is restored; the cadence is not shown.
- 2026-11-25, maintainer, TASK-004 FIND-8: the Usage chart keeps adaptive units
  (bytes/kB/MB/GB chosen from the data's range) in place of the mock's fixed GB axis.
- 2026-11-25, maintainer, TASK-004 FIND-3: rejected. Usage reads sum hourly deltas from
  `bifrost.system.usage_hourly` and report the projection time, backlog and provisional
  status that REQ-016 names. The read does not inspect unpublished Scribe staging: late
  deltas update their original hour, as REQ-016 allows, and settlement happens at period
  close, not at read time.
- 2026-11-25, maintainer, TASK-003 Service Charts tab:
  - Built-in, custom-metrics and ServiceSpec.charts panels run through one new
    POST /analytics/dashboards/execute (inline, unsaved definition; one auth, one audit),
    on HTTP, Rust, Python, TypeScript, MCP and CLI, with journeys.
  - Visualization::Timeseries gains an optional `mark: line|bar` (bars stack by series),
    rendered by the shared Chart. The drift threshold line is omitted (not surfaced).
  - The tokens legend shows the cost total from the same grouped read when all rows share
    one currency, and omits it otherwise.
  - Accepted: population note uses the real dimensions; the "Saved to <family>" section
    (REQ-010); no sql_file chip; edit Shape checks from structural validation plus one
    preview; Save registers the next version through Card declaration.
- 2026-11-25, orchestrator (pending maintainer review), TASK-007 S02b: query_profiles physical
  expiry uses the configured `bifrost.oracle.query_profile_retention_days` horizon (default 7),
  threaded into Forge as one config value, so physical expiry never undercuts the read window.
- 2026-11-25, maintainer: proportionality rule for implementation and review. This change is
  a UI. Rulings and fixes follow the conventional industry standard for the feature (usage
  dashboards, query consoles, chart panels, admin settings). Findings that demand machinery
  beyond that standard (new coordination protocols, extra durable state, exactly-once
  guarantees past the existing idempotency window, generic frameworks for one caller) are
  rejected, and introducing such machinery is itself a finding. Applied now:
  - TASK-004 FIND-1a (completed-upload replay after receipt cleanup): rejected. Idempotency
    holds within the existing receipt window, as is conventional; the out-of-window replay is a
    documented limit, with no new column or migration. FIND-1b's DISTINCT inside the existing
    grouped sum stays (no new machinery).
  - TASK-006 r1 FIND-TASK-006-5 (connected proof evaluating real emitted measurements):
    rejected. Conventional practice for a metrics UI is adapter tests over the rendered queries
    plus fixture-backed transport/UI journeys, which exist; a real PromQL evaluation harness is
    beyond the standard. FIND-1..4 and 6..9 stand, each fixed at its existing owner with the
    smallest change (FIND-3: the range peak comes from one max_over_time read in the existing
    batch).
  - TASK-003 r1 (SPEC_REVISION_REQUIRED on Service population): no spec revision. REQ-010 and
    the finalized design already settle it: a row belongs when `workload_card_uid` is the
    selected release OR `subject_card_uid` is one of its directly declared exact components.
    The candidate's workload-first precedence and its new bifrost-design.md sentence are
    reverted to that union, one predicate per scan.
  - TASK-003 r1 findings: FIND-1..9, 11, 12, 14 and 16 stand at their existing owners.
    FIND-10 (cost total outside SQL) is rejected: summing the buckets the chart already
    fetched is exact and conventional, and needs no extra SQL. FIND-13 is narrowed to the
    query-count assertions; the in-flight supersession proof is rejected. FIND-15 is narrowed
    to precise stubs for the shapes this task added, with no fixture framework.
- 2026-11-25: TASK-001 PASS at r3 (4b9e73423), integrated as ab1e5339c. TASK-003 and
  TASK-002 are released against it.
- 2026-11-26: TASK-008 has no approved RUM mock (`design/observe-rum-dashboards.md`
  says so). Orchestrator decision, pending maintainer review: the Browser page is judged
  against the existing approved idioms (crumbs, pagehead, tabs, `.seg` range, tables,
  Drawer, EmptyState) and the spec. The Browser tab is added to Observe, and a RUM 404
  shows the generic not-found problem.
- 2026-11-26: TASK-008 r1 dispositions (orchestrator, under the proportionality rule):
  FIND-1, 2, 3, 6 and 8 are accepted as written. FIND-4 is accepted and narrowed: the fix
  is conventional bounded offload, meaning CPU-bound map decoding and resolution run on
  the blocking pool (`spawn_blocking`) behind a small fixed concurrency limit at the RUM
  owner, with no queue, cache or new coordination. FIND-5 is narrowed: identify and
  document the real configured cleanup owner for source artifacts. If it is in-repo,
  prove one connected cleanup. If it is bucket lifecycle, which is external, the
  configuration guidance plus FIND-3's missing-artifact proof closes it, and no
  real-storage lifecycle seam is required. FIND-7 is narrowed to precise authored
  TypedDicts checked by `py:typecheck`, matching TASK-003 FIND-15.

- 2026-11-26, maintainer: keep the Usage report's retained physical storage ("stored now", REQ-016) for now. It is computed per read from the Iceberg catalog pointers and snapshot manifests, as TASK-004's remediation left it. That is separate from the ingestion and object-completion meter in `usage_hourly`. Computing it at snapshot commit instead, or dropping it along with the backlog note, stays open for a later decision.
- 2026-11-26, maintainer: after every task's UI performance remediation is integrated, Codex diagnosticians review the change's SQL and Bifrost queries before closeout. Each review asks three things: (1) is each query optimized, (2) does it reuse existing Bifrost conventions and built-in columns where they apply, and (3) is the data the UI shows correct against its source records. Correctness outranks latency: a fast page with wrong figures is a failure.
- 2026-11-26, maintainer, TASK-005 Gateway pricing: price versions are immutable, append-only history. A price change is a new version with a new effective time; the in-force price is the latest active version effective at or before now. Retiring only archives (the `active` column); no write ever rewrites an existing version's content or effective time, and a re-sent version with different content is refused, not overwritten.
- 2026-11-26, maintainer, Gateway caching: caches keep Postgres off ~99% of calls. A hit is served from memory and a LISTEN/NOTIFY listener keeps the cache current; a miss forces one read-through lookup, shared by concurrent misses, and fills the cache. A cache miss never errors a valid request. Gateway metadata caching reuses or extends the tenant `GatewaySnapshots`.
- 2026-11-26, maintainer, Gateway storage: Postgres holds metadata only and never records calls; per-call data, including cost, lives in Bifrost. Shared quota counters (per-server window and concurrency aggregates) are coordination metadata and stay in Postgres; per-call budget reservation rows are replaced by per-server spend totals per budget period. Batch rows keep only the provider fields the server reads.
- 2026-11-26, maintainer: TASK-010 remediates the Gateway diagnosis (review/gateway-diagnosis): N3, N4, N5, F4, F2, N1a-c, N2, F5 and F7 projection. F6 (price-version immutability) stays with TASK-005's remediation.
- 2026-11-26, maintainer: TASK-010 review needs no benchmark run; AGENTS.md requires an explicit maintainer request for benchmarks and none is made. The hot-path wait audit and StatementCapture evidence still apply.
- 2026-11-26, maintainer, Verifier labels: Verifier result rows in Bifrost carry `verifier_ref` (kind, name, version) beside `verifier_card_uid`, written by the result writer. A Card uid names one immutable version, so the ref never goes stale. Pages that list Verifier results read the name from the row in the same read; no registry lookup for Verifier labels. Nothing has shipped, so the column is added in place with no migration or backfill, and the label lookup logic it replaces is deleted. UIPERF-VERIFY owns it; it closes UIPERF-UNOWNED-11, the Verify label part of UIPERF-UNOWNED-16 and FIND-UIPERF-UNOWNED-2.
- 2026-11-26, maintainer, Card inbound references (approves `review/diag-card-inbound/proposal.md`): a Card read (HTTP by-ref and by-UID, MCP `cards.get`, every SDK and CLI get) returns the Card and its outbound relationships only. `Relationships.inbound` and `inbound_refs` are removed from the envelope, and the unbounded inbound SELECT is deleted. Reverse references come only from the paged `cards.related`. The `omit_inbound` flag, its raw HTTP path and its docs are deleted. The Data detail page finds baseline Verifiers by paging `cards.related` filtered to Verifiers, runs the existing drift read per page, and keeps the newest 30 raw rows overall. `cards.lookup` previews (`include_inbound`, 50 max, `more_inbound`) and the delete-time inbound check stay. No new table, count, cache or flag; no migration (nothing has shipped). UIPERF-UNOWNED owns it; it closes FIND-UIPERF-UNOWNED-1.
- 2026-11-26, maintainer, surfaces for UIPERF reads: a server read added or changed to make a UI page fast ships on HTTP and the UI only, unless the spec names another surface (AGENTS.md: each capability's approved spec names its surfaces). No SDK, CLI or MCP projection is required for them. This closes FIND-UIPERF-PRINCIPALS-3, including the CLI `--secret-only` item.
- 2026-11-26, maintainer, PR review-set history: withdrawn. Review-set history lives in Bifrost, so it is not read from the PostgreSQL queue. A revised ruling is pending.
- 2026-11-26, maintainer, platform workspace directory (FIND-UIPERF-PRINCIPALS-2 item 2): the keyset query is already the standard shape. The first page costs 4.0 ms at 21,000 workspaces, and the continuation uses `tenants_live_newest_first` (0.49 ms). No query or policy change is required, and the finding closes without one.
- 2026-11-26, maintainer, Card read by reference (option A): `SELECT_BY_REF` in `queries/cards/get.rs` matches live Cards only, `status NOT IN ('deleted','failed','expired')`, the same predicate as `cards_identity_unique` and as `cards.lookup` and `cards.related`. This applies to `get_card_by_ref` and `find_card_by_ref`, including declaration's existing-Card check. A failed or expired Card returns 404 by reference, stays readable by UID, and doesn't block a redeclare of its version. Proof: an EXPLAIN on 20,000 Cards shows `cards_identity_unique` access without a Seq Scan, with the `space` column accounted for. UIPERF-UNOWNED owns it.
- 2026-11-26, maintainer, inbound related pages (UIPERF-UNOWNED): `wyrd.card_relationships` stores the source Card's `source_kind`, `source_name` and `source_version` beside its UID, set by the one writer in `queries/cards/relationships.rs` and backfilled by migration. Add an index on (tenant, target, source kind, name, version, UID). Inbound `cards.related` pages, and the UsedBy, Relationships and Data Verifier reads, become one index range with LIMIT 51, with the `kinds` filter inside the range and the redundant DISTINCT removed. A Card UID's kind, name and version never change, so the copy cannot go stale. This supersedes "no new field" in the Card inbound ruling for this table only. Proof: EXPLAIN at 1,121 and 10,000 edges with the same rows read and no sort.
- 2026-11-26, maintainer, storage intake attribution (fixes `card_reconciler_recovers_after_storage_retry`): an intake inventory row is recorded under the principals of the user who started the upload, whichever path completes it (the reconciler or the late completion request). The two writes are then identical, and Scribe absorbs the second as a replay. Scribe's conflict rules are unchanged. Accountability stays in the audit log.
- 2026-11-26, maintainer, PR review generations (approves `changes/active/verification-workflow-ui/review/diag-pr-verification/proposal-r2.md`; closes UIPERF-UNOWNED-5 and -11): a new Bifrost table `bifrost.github.pull_request_reviews`, owned by the GitHub component, holds one row per admitted PR review generation. Its real columns are host, repository_id, pr_number, head_sha, generation, observed_at, the Repository policy ref, request_key and delivery_id, plus typed frozen members (execution id, exact verifier_ref, admission disposition and refusal). Layout: daily partitions on observed_at, sorted by host, repository_id, pr_number, then observed_at DESC, with PR Bloom columns. `GithubConnections::hand_off` writes it once, as a fenced first-wins frame acknowledged before member inputs are staged. Verification tables carry no PR bookkeeping; `execution_inputs` keeps only the source pins the extractor consumes. The PR page is one Bifrost query (latest generation with ORDER BY ... LIMIT, joined by execution id to events, results and outputs) plus at most one bounded pinned-generation query; links carry observed_at and generation. Deleted: the UI JSON predicates, REVIEW_SET_ROWS, JS grouping, the separate member read and the 200-Verifier Card list. `architecture/bifrost-design.md:503-511` and `architecture/wyrd-design.md:2895-2901` are rewritten to match. Statement counts are measured at 10 and 10,000 generations, with EXPLAIN ANALYZE on a large multi-day table. If Oracle's ignored LIMIT and unordered scan fail the no-full-scan requirement, the bounded ordered-scan/TopK work is part of this change, as the proposal states. This lands on the change branch after the verification-workflow-ui merge (done).
