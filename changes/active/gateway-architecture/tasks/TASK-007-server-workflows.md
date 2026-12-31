---
id: TASK-007
kind: implementation
status: in_progress
spec: SPEC-gateway-architecture
spec_revision: 3
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-006, REQ-007, REQ-008]
depends_on: [TASK-003]
---

# Separate gateway route registration and server workflows

In wyrd-server-gateway keep gateway_router registration distinct from
administration, model listing, inference, media and batch handlers in
routes.rs. Move tests with their workflows in pg_invocation_tests.rs and
pg_administration_tests.rs. Reuse the existing pg_invocation_tests/
directory and fixtures. Direct handler tests consume the route module,
so move those references and compare discovery in the same merge.
Preserve public exports, bounds and the existing test targets.

TASK-003 supplies the prepared invocation cases. This split needs no
new provider code. Coordinate any shared invocation test edits with
[TASK-005](TASK-005-provider-bindings.md#revision-3-delivery-and-verification).
Apply its shared verification, fixture and parity rules. Cap all resulting
Rust files at 2,500 physical lines. Clippy thresholds are 7 arguments and
complexity 25 where enabled. No changes to wire contracts, authorization,
storage, queries, accounting or deployment behavior.

## Acceptance

1. **REQ-001/007/008 · Local router and build.** Compare registered
   method/path pairs and generated public OpenAPI operations and schemas
   on base and candidate under equivalent features. Check the assembled
   router and exports, including usage_bound. A compiling handler does
   not prove registration. Run affected route bounds and native ingress
   library cases and focused gateway HTTP journeys for moved families.
   Verify response bytes, status, error fields and invalid-input refusal
   before dispatch. Preserve the outer OpenAI handler future size bound.
2. **REQ-001/002/004 · Local Postgres invocation.** Reuse the models
   handler assertions on one snapshot. Compare exact addresses for callers
   with different permitted subsets so returning every listed model to
   any authorized caller fails. Preserve the empty outsider result and
   verify an omitted allowlist enumerates nothing. Reuse existing
   CallPlan evidence for restricted operations. Denials must
   audit each permission check without reserving capacity or reaching
   any upstream. Preserve fallback checks.
3. **REQ-003/006 · Local Postgres accounting and reads.** Reuse
   gateway_budgets_charge_actual_attempts_by_target_and_action with
   StatementCapture across warm admission and settlement. Require zero
   foreground SQL including reads. Preserve the held-limit competing
   refusal and release, unknown deadline usage and one reservation charge.
   Run gateway_views_and_section_writes_cost_fixed_statements across its
   history sizes and gateway_credential_inventory_is_one_statement_and_keyless.
   Retain bounded-read and index assertions. Compare changed handler paths
   for unchanged HTTP, SQL, Bifrost and sequential wave counts. Reuse
   unchanged background-writer, audit and settlement evidence.
4. **REQ-007/008 · Local discovery and selected CI.** Map base to candidate
   nextest cases and lane membership for routes and both Postgres suites.
   Keep pg_* cases selected in the database lane and excluded from fast
   runs, including prepared deployment cases. Preserve assertion strength
   and pressure. Missing or newly skipped cases fail. Count comments,
   blanks and tests in every retained, renamed and new file from the
   three splits. Check workspace lint inheritance. Credit confirmed
   candidate CI execution of remaining moved cases. Recheck combined
   discovery at integrated review after overlapping edits.
