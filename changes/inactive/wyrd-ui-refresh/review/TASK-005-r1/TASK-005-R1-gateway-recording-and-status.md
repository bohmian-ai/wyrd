---
id: TASK-005-R1
kind: remediation
status: ready
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
parent_task: TASK-005
remediates: [FIND-TASK-005-1, FIND-TASK-005-2, FIND-TASK-005-3, FIND-TASK-005-4, FIND-TASK-005-5, FIND-TASK-005-6, FIND-TASK-005-7, FIND-TASK-005-8]
---

# Complete Gateway recording and enforcement-state investigation

## Subject and outcome

Original task: changes/active/wyrd-ui-refresh/tasks/TASK-005-gateway.md.
Reviewed base: 48fe50d431d1e78d5e7087601c461951716e9538.
Reviewed candidate: 6799e991c91c12fe5e509debd7c5b9ce0f671e55.
Approved behavior: specification revision 4, REQ-001, REQ-017, REQ-018,
REQ-019 and REQ-030. Diagnoses and exact source references are retained once
in findings-validation.md. This task closes those findings without changing
the approved product contract.

After correction, authenticated unhealthy-policy refusals remain visible in
call metadata, and administrators can inspect recording health and budget
enforcement state without being told unavailable deployment inputs are healthy.
The required saturation and scoped execution proof must also be complete.

## Correction boundaries

| Finding | Diagnosed gap and existing owner | Required correction and preserved behavior |
|---|---|---|
| FIND-TASK-005-1 | GatewayInvocation::record_refusal excludes every ServiceUnavailable, including a warm snapshot's unhealthy quota/budget refusal. | At the existing invocation/refusal owner, distinguish authenticated enforcement refusal from pre-admission unavailability and stage the required metadata. Keep the same 503, no provider dispatch, no quota charge, no payload, and unreserved nonblocking recording. Do not make recording reload a cold snapshot. |
| FIND-TASK-005-2 | Overview never consumes the existing status recording view. | Project the existing GatewayStatusView recording facts into Gateway investigation with replica scope and honest unknown/unavailable states. Show freshness and loss health; do not infer durability or freshness from analytical counts. |
| FIND-TASK-005-3 | Controls discards budget remaining allowance, applicable reset and refusal code. | Present the existing enforcement-owner fields with its stored limit/consumption, approximation and freshness. Keep unsaved editor values distinct from active enforcement. The accepted Limits layout remains exempt from the additional consumption/remaining/reset columns. |
| FIND-TASK-005-4 | Deployments treats failed credential/status reads as Admitting calls and tells an active-key cooling deployment to obtain an active key. | Preserve independent unavailable input states and distinguish credential refusal from replica-local cooldown in the existing row/detail presentation. Keep Secrets identity, links and credential lifecycle with their owner; add no new health calculation. |
| FIND-TASK-005-5 | Outbox shedding and recorder unit tests do not prove successful Gateway execution carries actual recording rejection into public tenant health. | Supply connected focused proof using existing Gateway/outbox/server fixtures and public status. Production changes are required only if the proof exposes a defect. Do not add a queue or production control solely for the test. |
| FIND-TASK-005-6 | The new catalog SQL integration test returns success before PgFixture when its environment variable is absent. | Remove the successful early-return guard and use the repository fixture's setup failure behavior. Keep its persistence, revision and operator/tenant assertions. |
| FIND-TASK-005-7 | Named-test evidence uses broad selections and required final scoped projection/boundary results are not recorded. | Attach existing candidate-equivalent exact-focused results, or run and record the missing exact selections and applicable scoped checks. Preserve the useful recorded batch passes and their historical identities. No historical RED or production change is needed. |
| FIND-TASK-005-8 | Two new Default methods lack the repository-required rustdoc. | Document GatewayRecorder::default in recorder.rs and GatewayPriceCatalogConfig::default in config.rs, describing their actual defaults. No behavior or test churn is needed. |

Reuse GatewayInvocation, CallCapture, GatewayRecorder, ScribeOutbox,
GatewayAdministration::status, the existing Gateway BFF/components, PgFixture,
and the current journey runners. Consumers are gateway.calls readers, status
clients and the administrator's production browser pages. Do not introduce a
second store, queue, credential workflow, enforcement owner or API.

## Observable closure scenarios

1. **Unhealthy-policy refusal remains observable** — FIND-TASK-005-1;
   REQ-017/018, original S01b/S04b. With a warm tenant snapshot and a covering
   configured policy, make shared usage unusable through the existing fixture
   path and invoke an authenticated call. Assert its existing stable 503,
   unchanged provider-dispatch/quota behavior, and one refused metadata row
   with zero attempts and no payload. Keep recovery assertions. Use a focused
   real server/SDK-to-Bifrost journey; deterministic internal usage setup may
   be asserted at the existing server seam.
2. **Recording investigation uses owner facts** — FIND-TASK-005-2;
   REQ-017/018, original S01c/S04a/S05b. Open the production Gateway UI and
   observe known recording freshness/loss from status, explicit absent values
   and a failed status read. Assert replica scope and no invented zero/healthy
   state. Use focused component assertions for unavailable variants and a
   real production-BFF browser journey for the delivered status projection.
3. **Budget investigation remains distinct from its draft** —
   FIND-TASK-005-3; REQ-018, original S04b. Configure an applicable daily or
   monthly budget, consume it, then inspect Controls. Assert active limit,
   consumption, remaining, reset, refusal reason, freshness and approximation
   against status; unknown fields remain unknown. Editing the amount without
   saving must not change the displayed enforcement facts. Cover the real
   server-to-browser path and keep the accepted Limits layout.
4. **Deployment state explains the actual condition** — FIND-TASK-005-4;
   REQ-001/018, original S04a/S05b. Keep the deployment list available while
   credential or status reads fail; it must not become green Admitting calls.
   With an active credential and provider cooldown, display replica-local
   cooldown and fallback behavior without claiming the key is inactive.
   Use focused partial-response component tests and a real browser status
   projection assertion through existing provider fixtures.
5. **Recording saturation preserves success and exposes loss** —
   FIND-TASK-005-5; REQ-017, original S01c. Make actual metadata staging reject
   a capture-disabled call through the existing bounded-outbox fixture. Assert
   the successful provider result, no recording-capacity wait, and the correct
   tenant's dropped count/reason/time through status; another tenant's health
   remains separate. Reuse a focused server/SDK journey and deterministic
   seam setup. Generic outbox and manually updated recorder tests alone do
   not close this scenario.
6. **Required proof cannot silently pass or remain unrecorded** —
   FIND-TASK-005-6/7/8; REQ-030 and applicable repository gates. Run the exact
   catalog SQL test under managed Postgres after removing its skip; without
   configuration the fixture reports setup failure. Record exact-focused
   results for named original and added tests and the affected final checks.
   Source inspection confirms the two method docs. No runtime test is needed
   merely to prove rustdoc was added.

## Verification and evidence

Use the narrowest existing runner for each scenario. Confirm actual test names
and record exact selectors after adding or extending assertions; do not invent
test names in advance. Related nextest cases may share one invocation joined
with exact test expressions.

- Gateway runtime/seam: wyrd-server library pg_invocation_tests and the
  existing gateway usage tests, with repository Postgres where required.
- Connected Gateway/public status: wyrd-ai integration target,
  gateway_inference modules, against WyrdTestServer and repository Postgres.
- Browser: wyrd-ui src/lib/ui-pages.integration.test.ts against the built
  production BFF and real server; component cases in gateway.test.ts. Use
  the existing package vitest runner and exact test selections.
- Catalog persistence: wyrd-sql integration target, exact selection
  test(=pg_gateway_prices::pg_tests::catalog_revisions_are_deduplicated_pinned_and_operator_only).
- Rust commands run through mise; Postgres-backed commands run through
  scripts/postgres/with-test-postgres.sh with the existing migration setup.
  Cargo runs are sequential. Reuse the task's warm artifacts where writable
  and available; build native artifacts only when relevant inputs changed.
- Run ui:check for UI changes, relevant Rust formatting/lints and the affected
  required generated-contract and tenant-isolation checks. Record actual
  successful results or precise limits. Reuse unchanged valid results.
- Recount the changed UI loads/interactions and update the existing
  query-count test for any necessary status read; no extra Bifrost read is
  needed merely to display status. Preserve time/tenant pruning, concurrent
  independent reads and exact aggregates.
- Compare changed presentation with the approved mock in both modes and
  narrow/desktop layouts. The explicit spec requirements above justify their
  necessary additions; preserve every other accepted midpoint ruling and
  the accepted 280px select cap.

Do not run broad integrated journey suites, the aggregate gate, benchmarks or
synthetic host load for this remediation. The Bifrost list-column WHERE
pushdown defect, expiration, Change Requests, invoice durability and new
strict cross-replica quotas remain outside this task. Preserve the accepted
count(*) FILTER workaround. Return implementation and evidence to the caller;
review does not authorize merging, committing or pushing.
