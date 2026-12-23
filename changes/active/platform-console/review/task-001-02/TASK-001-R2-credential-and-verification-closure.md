```yaml
---
id: TASK-001-R2
kind: remediation
status: ready
spec: SPEC-platform-console
spec_revision: 4
original_task: TASK-001
previous_remediation: TASK-001-R1
review: task-001-02
repository: /Users/stevenforrester/Documents/GitHub/wyrd
branch: spike/platform-console
inventory_commit: 72a548213f7b9a7476c654f0959038dda77a04fe
original_base: 8b9714377d452a0429e68c11a2522d76be153441
prior_candidate: 4c3a7b885eedbb900c90d784e05ee2c71451c944
reviewed_candidate: 13fb3fb7563c12a897eab501f069a965aba0e079
requirements:
  - RT-2
  - RT-3
  - AC-1
  - PERF-2
  - DATA-1
findings:
  - FIND-001-4
  - FIND-001-11
  - FIND-001-12
---
```

# Close machine credential attribution and outstanding verification

A developer who replaces a machine credential must reach the workspace authorized by the replacement credential, including when opening a profile written before the transport cutover.

Complete the outstanding TypeScript verification and give the gateway regression checks a repeatable repository execution path.

## Inputs

- Approved `SPEC-platform-console`, revision 4.
- `changes/active/platform-console/tasks/TASK-001-transport-host.md`.
- `changes/active/platform-console/review/task-001-01/verdict.md`.
- `changes/active/platform-console/review/task-001-01/TASK-001-R1-transport-closure.md`.
- `changes/active/platform-console/review/task-001-02/verdict.md`.
- Reviewed candidate `13fb3fb7563c12a897eab501f069a965aba0e079`.

Keep the reviewed candidate immutable. Implement the correction and its evidence together in a new candidate.

## 1. Prevent unattributed machine bearer reuse

**Finding** · FIND-001-4

**Requirements** · RT-2, original TASK-001 §1, TASK-001-R1 §4, `architecture/wyrd-design.md:1014–1017`.

### Diagnosed gap

The prior disk writer persisted the access token and expiry beside the API key without recording the issuing origin or credential digest.

The current reader accepts an entry lacking both attributes. Replacing the configured key leaves the previous bearer eligible for successful discovery and use.

The existing refusal controls do not detect this case because the previous bearer can remain valid.

### Correction boundary

Reuse the existing machine credential reader, authentication owner, exchange path and atomic credential writer.

Inspect these owners together.

- `crates/shared/wyrd-client/src/credentials_file.rs:160–177`
- `crates/shared/wyrd-client/src/config.rs:149–180,222–245`
- `crates/shared/wyrd-client/src/auth.rs:878–887,1132–1139,1180–1249`
- `crates/shared/wyrd-client/src/transport/http.rs:1076,1174–1178`

Restore a cached machine bearer only when its issuing origin and credential digest establish attribution to the current configuration.

Treat missing attribution as a cache miss. Recover through the existing exchange using the current credential. Publish the resulting token, expiry, verified workspace, issuing origin and credential digest together through the existing atomic update.

Keep the existing behavior for an attributed entry missing only its route. A refused renewable bearer may perform one coordinated reactive exchange.

Preserve failed-discovery sharing, replacement failure propagation, human saved-login renewal and bare-bearer behavior.

Do not introduce another credential store, routing cache, token authority or server operation.

### Closure observations

Extend the existing `credentials_file` and `auth` tests using the current HTTP observation fixtures.

| Case | Required observation |
|---|---|
| Unchanged attributed grant | Reopen a fresh client. The first request reaches the intended scoped product operation without discovery or exchange. |
| Legacy profile, replaced key | Seed the old disk shape with a fresh bearer for A. Replace only the configured key with B. Keep A's bearer accepted by the fixture. The first credential operation exchanges B. No request sends A's bearer. The product request uses B's verified workspace and bearer. |
| Legacy profile, replaced origin | Open the unattributed profile against a different configured origin. The previous bearer is never transmitted to that origin. The current credential establishes the replacement grant through the existing exchange path. |
| Legacy profile, unchanged credential | A recoverable old profile completes through the existing exchange and is rewritten with complete grant attribution. A subsequent client reuses the attributed grant. |
| Failed replacement | Refuse the current key's exchange. The caller receives the failure, no product request runs and the earlier bearer is never used as fallback. |
| Concurrent attributed route recovery | Restore an entry with matching origin and key digest but no route. Refuse its locally fresh bearer. Concurrent callers share one successful reactive exchange and receive the expected product result. |
| Refused reactive replacement | The replacement failure reaches waiting callers and no product operation runs. |
| Discovery outage | A noncredential discovery failure performs no unnecessary reactive exchange. |
| Bare bearer | A refused nonrenewable bearer cannot trigger machine exchange. |

The accepted old bearer must be an independently observable control. A fixture that automatically refuses every historical token cannot distinguish the defect.

Retain and extend these existing cases where applicable.

```text
disk_cache_writes_token_beside_its_api_key
replaced_key_never_inherits_the_cached_grant
previous_revision_origin_cache_without_key_digest_reexchanges_on_same_origin
refused_restored_token_reexchanges_once
refused_replacement_issues_no_product_request
discovery_outage_does_not_reexchange
refused_bare_bearer_does_not_exchange
concurrent_failed_discovery_is_shared_then_retried
```

Use the existing focused client lane.

```bash
mise exec -- cargo nextest run --locked -p wyrd-client --lib \
  -E 'test(/credentials_file::/) | test(/auth::tests::/)'
```

Record the exact new test selectors and results. Repeat the affected shared-client SDK journeys after rebuilding their bindings.

No additional hot-path server wait is authorized.

## 2. Complete the TypeScript verification dependency

**Finding** · FIND-001-11

**Requirements** · `acceptance.md:358`, TASK-001-R1 §11, `changes/implementation-execution.md:195–203`.

### Diagnosed gap

The previous `ts:typecheck` invocation failed during the private testing-addon build because the host exhausted disk space.

The subsequent compiler checks used existing declarations. The private testing addon depends on changed Rust owners and generates a declaration consumed by TypeScript integration support.

### Correction boundary

Use the existing tasks in `mise.toml:1708–1712,1742–1746`.

Run the complete owning task on the corrected candidate with sufficient disk capacity.

```bash
mise run ts:typecheck
```

The required dependency sequence includes both native builds.

```bash
mise run ts:build
mise run ts:build:testing
```

An equivalent execution may split the commands when the execution record establishes that both builds completed and all four compiler checks consumed their newly generated outputs.

Do not hand-edit generated declarations or substitute the public N-API projection check for testing-addon generation.

### Closure observations

- The public SDK binding builds successfully.
- The private testing binding builds successfully and generates `testing/native.d.cts`.
- The SDK TypeScript check succeeds.
- The browser TypeScript check succeeds.
- The support-desk application TypeScript check succeeds.
- The examples TypeScript check succeeds.
- Record the tested revision and actual command outcomes.

No production TypeScript change is required unless the completed verification exposes a defect.

## 3. Register the gateway regression journeys

**Finding** · FIND-001-12

**Requirements** · RT-3, AC-1, TASK-001-R1 §7, root test integrity rules and `TESTING.md:249–265`.

### Diagnosed gap

`pg_router_smoke::gateway_stream_disconnect_releases_its_query` is ignored by the default family runner. Neither this test nor the application gateway probe has an explicit repository-managed external journey lane.

The prior manual runs establish current behavior. Future repository verification cannot select these checks through an existing owning lane.

### Correction boundary

Reuse the existing gateway transport script, Caddy fixture, PostgreSQL wrapper, server test harness and stream-disconnect observation helper.

Inspect these owners.

- `mise.toml`
- `TESTING.md:249–265`
- `scripts/server/test-sdk-transport.py`
- `scripts/postgres/with-test-postgres.sh`
- `scripts/run-family-tests.sh`
- `crates/wyrd/wyrd-server/tests/integration/pg_router_smoke.rs:2779–2910`

Provide an explicit repository-managed external-service journey that makes the required gateway checks executable with their real dependencies.

Use the existing external-service lane conventions. Preserve ordinary credential-free and external-service-free family execution where applicable.

The lane must establish the required Caddy dependency, invoke the application transport proof and select the streaming regression with the required PostgreSQL environment.

A missing prerequisite must produce a visible failure. Do not silently skip the required observations or treat an unavailable gateway as a successful result.

Document the owning command in the existing testing reference.

Reuse the current application transport entry point under its required environment.

```bash
mise exec -- scripts/server/test-sdk-transport.py gateway
```

Retain the real streaming selection under the repository-managed PostgreSQL lifecycle.

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
  mise run db:migrate:all:inner &&
  cargo nextest run --locked -p wyrd-server --test integration \
    --run-ignored=all \
    -E "test(=pg_router_smoke::public_stream_disconnect_releases_its_query) | test(=pg_router_smoke::gateway_stream_disconnect_releases_its_query)"
'
```

Equivalent wrapper and task decomposition remain open. Do not create a second implementation of the gateway checks.

### Closure observations

1. Invoke the registered repository command from the documented setup.
2. Establish that the actual gateway streaming test is selected and executed.
3. Preserve the existing direct streaming control.
4. Verify authenticated SDK application traffic through the selected public HTTPS gateway without an alternate gRPC destination.
5. Preserve the HTTP/2 negotiation, terminal gRPC trailer, trusted encrypted upstream, untrusted upstream refusal and loopback controls.
6. Observe independently expected appended values and query results for Rust, Python and TypeScript.
7. Observe a nonempty progressive response before completion, client disconnect and backend query and memory release matching the drained control.
8. Demonstrate visible failure when the required gateway dependency is unavailable.

Record the exact owning command, dependency setup, selected cases and results.

No production ingress change is required unless the registered proof exposes a defect.

## 4. Preserved behavior and non-goals

Carry forward the validated closure of FIND-001-1, FIND-001-2, FIND-001-3, FIND-001-5, FIND-001-6, FIND-001-7, FIND-001-8, FIND-001-9 and FIND-001-10.

Preserve the following guarantees.

- Verified tenant grants, single-use rollback and human saved-login renewal.
- Explicit tenant conflict rejection before native data acceptance.
- Shared authenticated discovery and failure handling.
- Existing endpoint precedence and HTTPS derivation.
- Private response policy and public resource behavior.
- Operator-only directory access and lazy route binding.
- Existing warm verification and Oracle budgets.
- Existing Scribe staging, append acknowledgement and authorization guarantees.
- Exact publication downloads and existing refusal controls.
- Native TLS rotation, peer separation and graceful shutdown.

Do not add migrations, compatibility routes, new credential authorities, permission redesign, browser replacement or deployment-image work.

Do not add a benchmark or broad integrated change-review aggregate.

## 5. Verification and handoff

Run the narrowest affected checks, including format, applicable Rust lints, focused credential tests, rebuilt affected SDK journeys, complete TypeScript verification and the registered gateway journey.

Repeat existing checks whose source or dependencies changed. Carry forward unaffected evidence with its original revision and scope.

Record the following in the original task's implementation evidence.

- New immutable candidate identity and relationship to `13fb3fb7563c12a897eab501f069a965aba0e079`.
- Each retained finding, corrected owner and observable closure.
- Exact focused selectors, environment wrappers, results and tested revision.
- Successful native testing-addon generation and all TypeScript compiler results.
- Gateway lane registration and execution evidence.
- Added or moved waits, if any, and their governing allowance.
- Remaining failures and their demonstrated scope.

The next independent remediation review must inspect the correction range from `13fb3fb7563c12a897eab501f069a965aba0e079`, retaining the cumulative original range for context.

Require closure of `FIND-001-4`, `FIND-001-11` and `FIND-001-12` before TASK-001 passes.
