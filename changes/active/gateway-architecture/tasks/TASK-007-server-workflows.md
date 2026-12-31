---
id: TASK-007
kind: implementation
status: review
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

## Execution record

Base is `1912fb7e62`. V1 to V10 ran at `dcd10d2335a5cfd85817175be4b37c38d6648a2e`. The
round 1 repair below has its own checks. Linux x86_64. `PG "<cmd>"` means
`mise exec -- scripts/postgres/with-test-postgres.sh -- bash -c "mise run db:migrate:all:inner && <cmd>"`.

| Id | Command | Result |
|---|---|---|
| V1 | `PG "cargo nextest run --locked -p wyrd-server-gateway --lib --no-tests=fail --no-fail-fast"` | 110 passed, 0 skipped |
| V2 | `PG "mise run test:gateway:native:inner"` | 26 passed: resilience 9, compatible 5, native 4, operations 4, usage 3, peer 1; the 2 Vault cases belong to `test:gateway:vault:inner` and are filtered out |
| V3 | `mise exec -- cargo clippy --locked -p wyrd-server-gateway --lib --tests -- -D warnings` | pass |
| V4 | `mise exec -- cargo clippy --locked -p wyrd-server --bin wyrd-server -- -D warnings` | pass |
| V5 | `mise exec -- cargo clippy --locked -p wyrd-testing --test gateway -- -D warnings` | pass |
| V6 | `mise run fmt:check`; `mise run lint:workspace:governance`; `mise run check:deps` | pass; OK (manifests=74, changed_rs=21, ceiling=2500); pass |
| V7 | `mise exec -- git diff --check 1912fb7e62 HEAD` | clean |
| V8 | `mise exec -- cargo nextest list --locked -p wyrd-server-gateway --lib --message-format json` on base and candidate | 110 cases each; see discovery |
| V9 | Temporary uncommitted probes, run on base and candidate at default features | byte-identical; see routes |
| V10 | `RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" mise exec -- cargo doc --locked -p wyrd-server-gateway --no-deps --document-private-items` | **fails** on five links, none in a moved file; see below |

No base test run was needed because the candidate had no failing case.

**V10 failure.** The links are `ingress.rs:124` and `:126`, `invocation.rs:8` and
`:1135`, and `snapshots.rs:221`, the same five the TASK-003 record names. This
change edits none of those files, and every link in the moved files resolves.

### Review repair, round 1

R1 ran on the content committed as, and R2 to R4 ran at,
`acaa180eb433e8f266a2205a50c4639e415d0d72`. From
`dcd10d2335` it changes only rustdoc and
`#[utoipa::path]` descriptions in `routes/inference.rs`, `routes/media.rs` and
`routes/batches.rs`.

| Id | Command | Result |
|---|---|---|
| R1 | The V9 OpenAPI probes, against the same base documents | byte-identical for `gateway_router`, `gateway_ingress_router` and served `/openapi.json`; probes removed |
| R2 | The V3 and V4 commands | pass, pass |
| R3 | `mise run fmt:check`; `mise run lint:workspace:governance`; `mise exec -- git diff --check 1912fb7e62 HEAD` | pass; OK (manifests=74, changed_rs=21, ceiling=2500); clean |
| R4 | The V10 command | fails on the same five links only |

The listed handlers and helpers, plus `form_body`, which spools on Tokio's
blocking pool, now document `# Cancellation` and `# Panics`. `utoipa` publishes
every doc paragraph after the first as the operation `description`, so each
public handler pins its existing text there and the new sections stay in
rustdoc only.

Reused from `dcd10d2335`, since no executable logic changed: V1, V2, V5,
`check:deps` in V6, V8 and the V9 route responses.

### Move integrity

A comparison of top-level items, ignoring whitespace, visibility and rewritten
module paths, accounts for every base item: routes 82 of 82, invocation 72 of
72, administration 39 of 39. The deliberate differences are the extended models
assertions, added rustdoc on the `SerializedLength` writer methods and
`JsonBody::Rejection`, and the now-private `SerializedLength` field. `lib.rs`,
`ingress.rs` and every manifest are unchanged, so public exports including
`usage_bound`, workspace lint inheritance and test targets are too.
`routes` re-exports each handler at its former path. The boxed
`invoke_openai` future is unchanged and V3 and V4 keep Clippy's
`large_futures` bound on the handlers. HTTP, SQL, Bifrost and wave counts are
unchanged because no handler body changed.

### Routes and OpenAPI (acceptance 1)

| Document | Paths | Operations | Schemas | Base against candidate |
|---|---|---|---|---|
| `gateway_router` | 20 | 31 | 84 | byte-identical |
| `gateway_ingress_router` | 20 | 22 | 155 | byte-identical |
| Served `/openapi.json` of `WyrdTestServer` | 284 | 349 | 1,125 | byte-identical |

Each router was also sent all seven HTTP methods on each of its paths. All 280
responses match in status, `allow`, content type and body. On `gateway_router`
45 answer as registered, the 31 operations plus 14 implied HEAD. The ingress
authentication layer answers 401 to every unauthenticated method, so for that
router the probe shows equal refusals only. Its registration evidence is the
OpenAPI document, which `routes!` builds from the same registration, and the V2
journeys.

### Models (acceptance 2)

`gateway_onboards_compatible_provider_at_runtime` now lists on one snapshot of
two allowlisted models and one deployment without an allowlist. Deployment and
open grants list both models, each single-model grant lists only its own model,
and the outsider lists none. A caller granted only the deployment without an
allowlist lists nothing. Returning every listed model to any caller fails the
single-model, unlisted and outsider cases.
`gateway_invocation_authorizes_each_model_and_accounts_attempts` still covers
audited denials and the skipped fallback before dispatch.

### Accounting and reads (acceptance 3)

Passed in V1, with unchanged bodies:

- `accounting::gateway_budgets_charge_actual_attempts_by_target_and_action`,
  which captures zero warm foreground SQL, reads included, after proving the
  capture sees a read
- `accounting::warm_governance_uses_local_reservations_without_database_waits`
  and `accounting::gateway_admission_shares_limits_and_budgets_once_synchronized`
  for competing refusal and release
- `accounting::gateway_ledger_settles_unknown_cost_at_reservation` for deadline
  calls with unknown usage
- `reads::gateway_views_and_section_writes_cost_fixed_statements` and
  `reads::gateway_credential_inventory_is_one_statement_and_keyless`

### Discovery (acceptance 4)

Every case keeps its name and gains only a workflow module. None is missing,
added or ignored. The regex `pg_[a-z_]*tests::` matches 70 cases on both sides,
including both `prepared` cases, and leaves the same other 40.

That regex is part of the `pg-servers` override in `.config/nextest.toml`. It
only caps those cases at eight at once so they do not exhaust Postgres
connections. It selects and excludes nothing. `test:wyrd` provisions Postgres
and runs `scripts/run-family-tests.sh`, which passes this crate no name filter,
so all 110 cases run there together. No `mise` task, script or workflow has a
fast run that skips `pg_*` cases by name, on base or candidate, so there is no
fast-run exclusion to demonstrate. What is verified is the unchanged 70 and 40
partition. A caller who wants the 40 without Postgres can still select them
with `not test(/pg_[a-z_]*tests::/)`.

| Base module | Candidate modules |
|---|---|
| `routes::usage_bound_tests` 3 | `routes::body::usage_bound_tests` 3 |
| `pg_invocation_tests` 43 | `accounting` 12, `admission` 4, `batches` 5, `capture` 9, `ingress` 2, `observability` 2, `resources` 9 |
| `pg_invocation_tests::prepared` 2 | unchanged 2 |
| `pg_administration_tests` 17 | `credentials` 5, `policies` 10, `reads` 2 |

Physical lines, counted with comments, blanks and tests. The largest is 1,387.

| File | Lines |
|---|---|
| `pg_administration_tests.rs` | 295 |
| `pg_administration_tests/credentials.rs` | 606 |
| `pg_administration_tests/policies.rs` | 1,173 |
| `pg_administration_tests/reads.rs` | 526 |
| `pg_invocation_tests.rs` | 323 |
| `pg_invocation_tests/accounting.rs` | 1,387 |
| `pg_invocation_tests/admission.rs` | 470 |
| `pg_invocation_tests/batches.rs` | 1,279 |
| `pg_invocation_tests/capture.rs` | 1,281 |
| `pg_invocation_tests/ingress.rs` | 1,256 |
| `pg_invocation_tests/observability.rs` | 871 |
| `pg_invocation_tests/observers.rs` | 128 |
| `pg_invocation_tests/prepared.rs` | 420 |
| `pg_invocation_tests/resources.rs` | 757 |
| `routes.rs` | 62 |
| `routes/administration.rs` | 1,167 |
| `routes/batches.rs` | 440 |
| `routes/body.rs` | 1,366 |
| `routes/inference.rs` | 338 |
| `routes/media.rs` | 495 |
| `routes/models.rs` | 55 |
| `routes/payloads.rs` | 140 |

Still open: selected CI execution and combined discovery with TASK-005 at
integrated review.
