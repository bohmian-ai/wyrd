# TASK-009 behavior review

Subject: base `0fcf7c6daae6c28d482b2894379af68d754213e8`, candidate
`e3fb240b8c18d4b3b57ec0656d9abf701f8060d0`, approved spec revision 4,
original task `changes/active/wyrd-ui-refresh/tasks/TASK-009-expiration.md`.
No prior review or integrated predecessor is assumed.

## Scope and authority

Reviewed REQ-031 independently of its scenario wording; the task's public
HTTP and CLI surfaces, generic declaration contract, authorization and audit
seams, generated contracts, and evidence currency. Forge lifecycle/SQL custody
and UI fidelity/query execution receive separate specialist review. Their
results are required before acceptance of those boundaries.

Authority read: root AGENTS.md; the revised task-review skill and TESTING.md,
implementation-execution.md and spec-driven-development.md from the designated
maintainer worktree; spec revision 4; implementation-plan.md decisions and
2026-11-25 hard rules; architecture/README.md; wyrd-design.md Bifrost and
Coordination clock; bifrost-design.md changed expiration owner sections;
wyrd-security-posture.md administration planes and Tenant and data isolation;
agent_docs index, Rust, errors, agent-surfaces and maintainer style; nested
sdks/wyrd-sdk-ts/AGENTS.md. Behavior and adequate proof govern this review;
historical RED order does not.

## Navigation

- `wyrd-spec/src/vala/expiration.rs`: horizon units/cutoffs, declaration
  validation, effective policy/default/minimum, typed policy views and requests.
- `wyrd-spec/src/vala/error.rs` and `auth/permission.rs`: derive-backed stable
  refusals and distinct table-expiration permission; shared builtin roles grant
  these through admin's existing wildcard only.
- `wyrd-server/src/bifrost/routes.rs` mounts `expiration.rs`; list/get/set/clear
  authorize through `audit::authorize`, obtain a tenant connection using the
  authenticated tenant, validate the definition owner's declaration, and use
  `vala-sql::queries::table_expiration` for policy state.
- `wyrd-server/src/audit/mod.rs` stages each permission decision on the existing
  Scribe outbox before proceeding; it does not await delivery or return a delivery
  result. `scribe_outbox.rs` delegates to the existing bounded Outbox owner.
- `wyrd-cli/src/expiration.rs` adds list/get/set/clear through the existing
  authenticated client's `request_json`; no SDK or MCP expiration facade is added.
- Public assertions: `wyrd-testing/tests/bifrost/server/expiration.rs`,
  `wyrd-cli/tests/expiration_journey.rs`, and the real Forge HTTP/query journey in
  `wyrd-testing/tests/bifrost/forge/partition_expiry.rs`.
- Generated permission/error projections remain in existing TypeScript and UI
  catalogs; the generator provides the new problem examples.

## Behavioral assessment for reconciliation

S01a: PASS within primary scope. The real server journey registers two tables,
publishes rows, writes a policy, asserts unchanged published files, restarts,
and compares the complete durable policy including update time. The other table
has neither stored nor effective policy. SQL RLS proof remains in specialist scope.

S01b: PASS within primary scope. The HTTP journey asserts exact status/code
pairs for retained tables, zero horizon, unknown unit, unauthorized writes and
clears, and cross-tenant reads/writes/clears. It reads the original stored policy
back and checks retained authorization decisions in each tenant's audit log.
The CLI journey uses the real bound server and shipped executable to set days,
set months, read back, refuse viewer changes/retained tables/unknown tables, and
clear. The typed declaration tests assert minimum/default/deployment semantics;
none of the consumer managed tables exists at this base, and their connected
binding proof is explicitly assigned to TASK-004/006/007/008. This does not create
a missing generic-owner implementation or demand a new managed consumer here.
The browser half remains subject to the UI specialist's review.

S02a and S02b: specialist reconciliation required. The task supplies real
Iceberg/SQL integration tests and a public-query journey, rather than a mock of
Forge; lifecycle eligibility, cutoff boundary, custody, policy revalidation and
recovery must be judged in the domain report.

S03a: PASS for the connected public-surface and concurrency proof reviewed here,
subject to the domain and UI results. The Forge journey calls the actual policy
HTTP route after both tenants publish old and recent data. It holds an admitted
append, completes the production maintenance pass, queries the surviving rows,
checks the other tenant, releases the append, then reads back its acknowledged
rows and the unchanged policy after an audited refusal. The browser and CLI
journeys separately reach the same actual server handlers and durable policy
row owner. This is sufficient seam composition: the spec requires the three
surfaces and their common server behavior, not one process combining all test
runners. No disconnected mock stands in for the policy producer or Forge consumer.

S03b: PASS for the shared declaration contract; domain reconciliation required
for quiet-table discovery, timer, turnover and late promotion. The declaration
unit assertions cover no-policy retention, calendar-month defaults/minimums,
longer policies and deployment authority without inventing consumer wiring.

## Evidence and execution limits

The task records focused tests and format/lint/codegen/boundary/UI verification
at merge `766ac1f47`. `git diff 766ac1f47 e3fb240b8` changes only the original
task's evidence Markdown; reviewed production and test source is unchanged.
Those records therefore describe this candidate's production behavior. Mutation
claims remain implementer evidence, not independently rerun results.

Independent exact four-test wyrd-spec nextest selection was attempted through
mise with CARGO_BUILD_JOBS=8 and the supplied warm target directory. First mise
could not write its trust state. Retrying with task-specific MISE_STATE_DIR under
`/tmp` and MISE_TRUSTED_CONFIG_PATHS reached Cargo, which could not open the warm
target's `debug/.cargo-build-lock` because it is read-only. No test executable
ran. No fresh build, source/test mutation or cache copy was attempted. This is
an execution limit, not a product finding.

The original task's audit-delivery-failure citation names audit_retention.rs,
whose assertions principally prove retained decisions. The unchanged delivery
owner also has failure/retry/isolation/loss tests in shared runtime outbox.rs,
and authorization has no delivery-result path by construction. This review
does not treat that imprecise citation as evidence that authorization can fail
because audit delivery failed, or require new production machinery for it.

## Proposed findings

No blocking finding proposed within this primary boundary. Final acceptance
requires the separate domain and UI reports and fresh validation of coverage,
including governing cutoff and recovery rules; this report is not the verdict.
