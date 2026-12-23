---
id: TASK-013
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-07, REQ-08, REQ-09, REQ-12]
depends_on: [TASK-002]
---

# Share a bounded deployment across independent Rust SDK processes

Start with TASK-002's actual Rust SDK selection. Follow [the four-case pilot and lifecycle](../../../initiatives/test-gate-runtime/research/harness.md#first-rust-group) and the [approved exception](../../../../TESTING.md#tenant-isolation-for-rust-sdk-journeys). A process-local static dies with each nextest case. Use a short-lived test-only parent in `crates/wyrd/wyrd-testing` around the matching portion of `test:rust-sdk:journey`. Keep the existing Postgres wrapper, migrations, profile, exclusions and Cargo owner. No production endpoint, daemon or shared reset.

In `src/server.rs` reuse `WyrdTestServer::start_bound`, `seed_tenant` and `bootstrap_service_in_tenant` following `other_tenant_admin` in `sdks/wyrd-sdk-rust/tests/integration/support/mod.rs`. Separate client construction from `Deployment` controls. Only the parent owns the database, server and shutdown. Use the [private provisioning path](../../../initiatives/test-gate-runtime/research/harness.md#keeping-independent-rust-test-processes), with an owner-only temporary directory, bounded requests and waits. Issue only fresh client context. No caller-selected tenant, platform credential, reset or shutdown authority.

## Acceptance

1. **SDK author runs the support desk stories (REQ-07, REQ-12).** Use the four reviewed cases in `declare_and_pull.rs` with unchanged Card files. A direct run owns its deployment. The selected group uses one database and bound server with four separately reported processes and four real declarations. Check downloaded bytes, Agent and root, latest resolution and missing-name code, description presence and absence, replay identity and status. Intersect exact membership with current selection. Execute the independent complement even on ordinary failure. Compare the disjoint union to original case identities. No controls, direct SQL, global probes, pressure, cold-start or restart cases opt in.
2. **Two clients use identical Card names (REQ-08).** On each attempt, including retry after failure, seed a new tenant and issue `journey_admin` as a Service with the original admin grants. Use the real SDK and authentication. Compare distinct registered identities and verify a foreign sentinel is neither listed nor readable. Reorder, overlap and run alone. No peer may supply data, force visibility or make a replay appear to be first registration. Check keys stay out of arguments, logs, reports and persisted files. Require fresh state after failed attempts.
3. **Runner fails or cancels (REQ-09).** Exercise failed boot, unreachable provisioning, failed seed, ordinary case failure and cancellation with a child active. Fail affected setup without local fallback. Continue unrelated cases after an assertion failure. Separately stop the owner unexpectedly after provisioning while a real child is active. Observe the failed selection from the enclosing runner. Verify admission stops, children terminate and are reaped, and the listeners, private files and owned database are released. An orderly cancellation alone cannot prove this path. Observe combined test and cleanup failures. Check another invocation remains usable and a later invocation cannot reuse stale access.
4. **Maintainer decides group membership (REQ-07, REQ-08).** Compare identical selections including parent linking, discovery, provisioning, lost parallelism and teardown. Keep sharing only when isolation holds and the lane benefits. Evaluate the ten [further client candidates](../../../initiatives/test-gate-runtime/research/harness.md#how-far-the-rust-sdk-proposal-reaches) and the separate [four Experiment cases](../../../initiatives/test-gate-runtime/research/harness.md#following-the-helpers) on the same criteria. Preserve trial history, resume, refusal and cursor behavior, deadlines and every mirrored name. Keep held-out cases isolated. Report retained independent deployments and reasons.

Use `mise run test:rust-sdk:journey` and the focused standalone selection below. Use one of the four exact expressions at a time for individual runs. Record actual parent and complement commands during implementation. Also run `mise run fmt:check`, `mise run lints`, `mise run check:deps` and `mise run check:tenant-isolation`.

```sh
mise run build:server
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'set -e
mise run db:migrate:all:inner
cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all --no-tests=fail -E "test(=declare_and_pull::service_graph_declares_and_pulls) or test(=declare_and_pull::latest_version_resolves_to_the_declared_card) or test(=declare_and_pull::a_listed_service_names_its_description) or test(=declare_and_pull::declaring_the_graph_again_is_idempotent)"'
```
