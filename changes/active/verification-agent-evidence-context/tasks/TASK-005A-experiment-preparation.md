---
id: TASK-005A
kind: implementation
status: ready
spec: SPEC-verification-agent-evidence-context
spec_revision: 23
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-017]
depends_on: [TASK-004, TASK-005]
---

# Merge thorrester/wyrd-ui-react and complete Experiment remediation

This task has two required outputs: merge `thorrester/wyrd-ui-react` into the
Experiment change, and complete **all agreed Experiment remediation** on the
merged code. TASK-005A owns the merge operation, conflict resolution, necessary
integration repairs and verification. Do not ask the caller to supply an
already-merged baseline or leave the merge/remediation to TASK-006.

Use the named branch as the incoming React UI implementation. Record the source
branch SHA and destination base SHA used when executing the task; the locally
inspected source head during this planning update was
`d85c6793aa2f6fce7eef49bcbcec89abad25df8b`, not a requirement to ignore later
changes on that branch. Merge the branch rather than selectively copying UI
files to avoid integration. Resolve affected UI and non-UI conflicts while
preserving the incoming React host and the approved current Experiment behaviour.
The user names the source branch; ordinary task checkout/scheduling remains
execution-owned. This document edit does not itself perform the merge.

TASK-004/005 supply existing recording/publication/inspection implementations.
TASK-005A changes their affected owners, callers and tests together and delivers
a working React host plus remediated server/client/read contracts. TASK-006
builds the seven Experiment screens on that output; it does not own this merge
or a backlog of unfinished shared remediation. TASK-007 owns new shared context
behaviour and TASK-008 owns the connected review smoke, not remediation leftovers.

## Complete remediation scope

Carry forward the approved spec/design, without restoring rejected proposals:

- Apply every agreed schema/layout delta: PostgreSQL state/counter cleanup,
  Bifrost Run history and simplified hardware, metrics layout, artifacts and
  run_cards replacing associations, and removal of table_outputs/expected counts.
  Keep readable exact identities and artifact/hardware sequence/ordinal ties.
- Align existing encoders, query projections, query filters/cursors, public wire
  shapes, SDK exports/stubs/generated types, hosted tools and UI consumers.
  Remove role/context options/fields/filters while keeping Card logging helpers.
  Remove recording/include_pending completeness projections and count checks.
- Reuse and update the existing Bifrost client/projections only where needed.
  Preserve existing native table registration/schema/layout/Run stamping and
  append behaviour, including empty outputs. References live in artifacts;
  table contents remain in their Bifrost destination, without row-count tracking.
- Use existing upload/publication and shared storage readers. Artifact listings
  resolve file references through Bifrost storage.objects, native table entries
  through their recorded table reference, and registered Cards through run_cards.
  Fix affected shared read owners once; no PostgreSQL object/result fallback.
- Implement the agreed shared Rust Run parameter and uploaded-reference caches,
  ordinary resume restoration, unchanged-value no-op/local parameter conflict,
  existing retry identity and stop/drain/ACK-before-close. Delete the old server
  parameter-conflict enforcement with PostgreSQL state. Keep accepted visibility
  gaps and no global uniqueness/immutability guarantee.
- Adapt the merged React routes/loaders/actions, shared UI package, public SDK
  usage, existing preview/auth/query seams, test fixtures and runner wiring to
  these current contracts. Repair merge-caused integration failures here.
  Mark stale linked design clauses superseded where they would otherwise direct
  implementation back to withdrawn completeness, role/context or benchmark work.

This includes the necessary existing-consumer repairs and real-owner proof; it
is not schema declarations alone. It does not include implementing TASK-006's
new Experiment screens, TASK-007 compaction, TASK-008 smoke, or another framework,
upload, ingestion, coordination, query-performance or general update/delete
project. Existing Arrow cast work remains input rather than a port to repeat.

## Contract and approach

Contract: [approved revision 23](../spec.md), the agreed
[replacement design](../design/tasks-006-008-proposal.md#shared-preparation) and
[retained schemas](../spec.md#schema-appendix-agreed-tracking-history).
The maintainer approved the spec and removed role/context from Run reads,
filters and Card helper options. Keep the helpers and run_cards fields; add no
replacement association store. The named React branch merge is explicitly part
of this task. Narrow architecture clauses are aligned.

Update the existing table declarations, recording/query owners, contracts and
SDK projections together. Remove role/context options, filters and read fields
from the shared contracts and all shipped projections, retaining Card helpers. `experiments.artifacts` holds file/plot and native
table references; actual table rows remain in their Bifrost destinations.
`experiments.run_cards` holds registered Card references. Remove the superseded
associations schema, expected counts, Run table_outputs storage and other fields
identified by the retained schema design. Keep the Run history and its existing
metadata-change emission. Retain artifacts.record_ordinal and the existing
sequence/ordinal current-snapshot and history ordering. Use forward migrations only for the approved existing
PostgreSQL schema cleanup; changed Bifrost built-ins follow the creation-only
rebuild policy, without automatic warehouse deletion or backfill.

Reuse `wyrd_client::Bifrost` for existing acknowledged writes, queries and table
operations. Change only missing client exposure needed by the agreed consumers,
with thin Rust/Python/TypeScript projections. Where a method already works,
verify and reuse it instead of creating a substitute. Keep existing Experiment
routes and ordinary Artifact upload/publication/authorization behavior. Record
file references from that existing upload result; add no Run-owned upload route,
namespace, session type or protocol. General row update/delete is excluded.

The acknowledgement is the existing Scribe ACK with its existing meaning and
accepted gap. No Experiment read-after-write barrier or polling wrapper is added.
Remember uploaded logical paths/references on the shared Rust client Run, check
before repeating an upload, and use existing reads to populate that state on
sequential resume. Unchanged repeated files reuse their existing reference;
changed files retain the existing snapshot-publication behavior. This avoids
ordinary accidental duplicates without promising uniqueness across clients,
crashes or temporarily incomplete reads. Preserve existing batch retry identity.

Keep existing client stop/drain/ACK ordering before close; drain failure must
remain visible. No new Experiment-specific PostgreSQL logic, locks, ledger,
receipt query, coverage cache, Oracle protocol or completion marker is allowed.
Existing lifecycle, authorization, typed input validation and tenant safeguards
remain. Delete PostgreSQL state and the old server parameter-conflict check.
Implement parameter-value checks once on the shared Rust Run handle: remember
accepted typed values; identical repeats succeed without enqueueing; changed
values fail locally before enqueueing using the existing parameter-conflict
error. Validate plural calls atomically against cached and within-call values;
refusal/admission failure does not partially change cache or queue. Preserve
closed/failed-writer error behaviour. Python/TypeScript project this same owner.

Seed the parameter cache from existing Run read/resume results before logging,
reusing already returned values; no per-parameter network lookup. Restore upload
references through their existing reads too. Keep failed reads explicit and the
accepted resume visibility gap. Direct HTTP/MCP/raw writes have no new server
cross-record parameter guard. No allow-change option, global guarantee or new
PostgreSQL logic is added. Existing parameter read shapes remain unchanged;
exploratory latest/all-values read-shape proposals are not adopted.

Primary owners: `crates/vala/vala-bifrost-redux/src/tables/experiments.rs`,
`crates/wyrd/wyrd-server/src/components/experiments/`,
`crates/shared/wyrd-client/src/experiments/` and `src/bifrost/`, and the
existing `wyrd-spec`, SQL migration and SDK projection owners they consume.
TASK-005's shared inspection/resource owners consume the revised references;
TASK-006 and TASK-008 consume this task's verified data baseline. TASK-007 can
start on its existing shared loop inputs independently.

## Acceptance scenarios and implementation evidence

Append actual assertion locations, integrated refs, exact focused commands,
results and limitations here. Reuse unchanged passing predecessor proof. Do not
manufacture RED results or a second evidence ledger.

1. **Merge the React branch and verify the integrated application**
   (REQ-001–009, REQ-017; explicit maintainer instruction).
   Merge `thorrester/wyrd-ui-react` into the Experiment task/change checkout.
   Record both input SHAs and resolve all merge conflicts, including shared
   server/client/contracts, manifests, generated outputs and test tooling where
   affected. Verify the incoming React host and shared package build against the
   remediated SDK/server. Exercise existing authenticated page/data loading,
   an existing Bifrost-backed view and existing file preview/download through
   the merged production host and real backend. Assert actual values/content
   and existing tenant/resource refusals; a build or successful merge alone
   cannot pass. Use retained React integration/identity fixtures and affected
   owner tests. No parallel Svelte production app or new ingestion route is
   introduced. The new Experiment pages remain TASK-006's proof.
2. **Write and read the agreed schema** (REQ-005–009).
   Through the real public recording SDK and WyrdTestServer, record parameters,
   repeated metric samples, hardware and registered Card references, a plot/file
   and a typed native table, including an empty native output. Complete delivery
   using the existing lifecycle and test-harness visibility controls. Existing
   tracking reads and Bifrost queries return the recorded values and artifact
   references for the exact Run; file references resolve to the uploaded bytes,
   and table references resolve to actual rows filtered to that Run. Verify the
   declared columns/layouts and matching query projections, without expected-row
   count certification or PostgreSQL result fallback. Tier 1 public SDK → real
   server/storage/Bifrost → SDK, plus owner schema/query integration assertions. Through each public SDK, record
   a typed parameter, repeat it unchanged (no extra enqueue/write), and attempt a
   changed value (existing conflict error before enqueue). Reject a conflicting
   plural call without partial queue/cache effects; a queue refusal must not
   remember unqueued values. After sequential resume with visible readback,
   identical repeats succeed and changes fail locally. Inspect request capture
   to prove refused values were not sent and no per-log server lookup was added.
   Normal raw recording keeps field/type validation without a replacement server
   value-conflict guard. These checks do not certify visibility of missing resume
   data or uniqueness across clients. Attach two prepublished snapshots
   at one path in reverse publication order in one batch; the last attachment
   is current and history pagination preserves both using sequence/ordinal.
3. **Avoid ordinary repeated uploads and preserve close ordering** (REQ-001,
   REQ-002, REQ-004–006). Publish a file, repeat the unchanged upload on that Run,
   and resume sequentially after the reference is visible. The client uses its
   remembered/restored reference instead of uploading the unchanged file again.
   Changed content uses the existing publication semantics. Existing same-batch
   retries retain identity. Exercise a recording-delivery failure before end:
   close cannot report successful completion while its existing drain fails.
   Healthy close drains before end and does not wait for analytical visibility.
   Tier 1 SDK lifecycle journey and focused client/transport failure tests. Do
   not add cross-client uniqueness or crash-recovery guarantees.
4. **Preserve public boundaries** (REQ-001–009; root AGENTS.md).
   Exercise changed client/recording shapes through the Rust, Python and
   TypeScript public SDKs, including actual language lifetime/error handling.
   Verify Card helpers and reads retain exact Card identity without role/context
   options/filters/fields or new columns. Changed HTTP/MCP tracking operations
   retain their existing journey coverage;
   no new convenience surface is inferred. A second tenant cannot read another
   tenant's references/content, and existing denied-resource paths still refuse
   access. Tier 1 actual surface journeys, with existing fixtures and permissions.

## Verification owners and runners

Extend the existing owners rather than adding a second harness:
`crates/wyrd/wyrd-testing/tests/bifrost/server/experiment_tracking.rs`,
`sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs`,
`sdks/wyrd-sdk-python/tests/integration/test_experiment_tracking.py`, and
`sdks/wyrd-sdk-ts/wyrd/tests/integration/experiment-tracking.test.ts`.
Existing lifecycle runners are `mise run test:bifrost:journey:server`,
`mise run test:rust-sdk:journey`, `mise run py:test:integration` and
`mise run ts:test:integration`. Use focused affected selections inside their
managed environments and record actual selectors after tests are selected or
added; this list does not mandate all full lanes. Use existing SQL fixture tests
for changed migration/query behavior and `test:bifrost:journey:sdk` only if its
client seam changes. No test names or new runnable selectors are assumed here.

Run affected format/lint/type checks, `codegen:check` for changed generated
contracts, `ts:napi:check` for changed native exports, and boundary/tenant checks
when their owners change. Preserve authored Python stubs. No benchmark, paid
provider run, additional framework migration beyond the named React merge,
or unrelated Arrow cast reimplementation.

## React merge verification

Read the incoming/merged `wyrd-ui` skill and its testing guide; they describe
React 19/React Router v7 under `app/` and the React `packages/ui` owner. Preserve
that branch's UI host rather than applying the outgoing Svelte source layout.
Use `mise run ui:check` for the merged host/package checks and tests. Verify the
production bundle using the existing package build, through
`mise exec -C crates/wyrd/wyrd-server/wyrd-ui -- pnpm build`.

Incoming integration owners include `app/lib/server/auth/production-auth.integration.test.ts`,
`app/lib/server/auth/onboarding.integration.test.ts`,
`app/lib/server/usage.integration.test.ts`, `app/lib/board.integration.test.ts`
and `packages/ui/src/lib/mcp.integration.test.ts`. Select the affected owners;
this list is not a requirement to rerun unrelated suites. The merged
`wyrd-ui` testing guide identifies `test:identity:ui` and
`test:identity:journey:suite` for affected authenticated host paths; inspect their
merged mise definitions and use managed Postgres/identity/browser setup. Extend
retained production-host fixtures for the integration seam above where needed.
Record actual focused selectors after selecting/adding tests. Do not claim
`ui:check` alone runs the real-server/browser integration proof, and do not
require deleted Svelte `src/lib/ui-pages.integration.test.ts` to survive the merge.

Done means the named branch is merged, all scope above is implemented and
verified, and downstream tasks receive the same integrated candidate. No merge,
shared schema/client/reader correction or affected baseline UI repair is deferred
to TASK-006. Record any remaining failure honestly rather than declaring this
task complete with a remediation follow-up list.
