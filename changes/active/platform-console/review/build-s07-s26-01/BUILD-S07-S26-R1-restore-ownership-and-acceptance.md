# BUILD-S07-S26-R1 — Restore ownership, runtime guarantees and build acceptance

## 1. Assignment

**Change:** `platform-console`  
**Approved specification:** `SPEC-platform-console`, revision 5  
**Original assignment:** `HANDOFF.md`, Bridge to TASK-004, step 4  
**Implementation authority:** `design/rust-build-cycle-plan.md`, S07–S26  
**Remediation round:** R1  
**Required verdict:** Independent `PASS`  
**Finding IDs:** `FIND-BUILD-01` through `FIND-BUILD-15`

Restore one implementation of each extracted responsibility, preserve every displaced behavioral assertion, eliminate request-state copying introduced by extraction, prove focused compilation isolation and complete the mandatory S26 acceptance evidence.

After completion, a maintainer must be able to establish which owner handles each request, which work executes on the request path, which assertions survived migration, which packages each focused build selects and whether the corrected candidate satisfies every S26 requirement.

TASK-004 remains on hold throughout remediation.

## 2. Immutable review subject

| Property | Reviewed value |
|---|---|
| Repository | `/home/thorrester/orca/workspaces/wyrd/platform-con` |
| Branch | `spike/platform-console` |
| Candidate kind | `WORKING_TREE` |
| Base HEAD | `e427f487912fec5125877587f2aa3bda987eb900` |
| Tracked diff SHA-256 | `9c645afa1977a32658800ae909ed7bc6237c61690f40b2560e7c6b24a462c81d` |
| Untracked manifest SHA-256 | `d276601c422cbe0a34a7a3feb5d9146a8df017bd7fc3e280d175085c3e45c3d1` |
| Combined SHA-256 | `751f9a40a71d553948a3c72d12da53613f00b0282baaea4a954a2f3c2a70cf7e` |
| Tracked inventory | 274 deletions, 117 modifications |
| Untracked inventory | 391 files |

Verify the input before implementation.

```bash
mise exec -- git branch --show-current
mise exec -- git rev-parse HEAD

mise exec -- bash -c '
{
  git diff HEAD
  git ls-files --others --exclude-standard -z |
    LC_ALL=C sort -z |
    xargs -0 sha256sum
} | sha256sum'
```

Preserve an immutable copy of the reviewed input outside the review directory before editing. The subsequent reviewer needs both the R1 delta and the cumulative base-to-candidate comparison. Do not rely on a checksum alone to reconstruct the original uncommitted contents.

Record the corrected candidate separately using the same fingerprint procedure. Distinguish the full working-tree fingerprint from any source-only fingerprint used to attach subsequently appended evidence.

### Excluded existing work

Preserve these paths byte-for-byte.

```text
architecture/bifrost-design.md
architecture/wyrd-design.md
architecture/wyrd-security-posture.md
architecture/operations/deployment-and-release.md
architecture/operations/reliability-and-recovery.md
architecture/operations/runbooks.md
changes/active/platform-console/design/rust-build-cycle-plan.md
changes/active/verification-engine/
changes/active/platform-console/review/task-003b-06/verdict.md
```

They participate in the supplied full-tree fingerprint. Their presence does not authorize modification.

Do not modify historical review records, accepted implementation records from prior tasks, generated artifacts by hand, applied migrations or sibling fork repositories.

## 3. Governing requirements

Read the applicable sections before changing their owners.

| Authority | Governs |
|---|---|
| `AGENTS.md` and applicable nested instructions | Repository boundaries, commands, testing, documentation and Git |
| `changes/spec-driven-development.md`, review and remediation | Cumulative candidate and closure |
| `changes/implementation-execution.md` | Implementation evidence and equivalent verification |
| `changes/active/platform-console/spec.md`, revision 5 | Approved behavior, READ-1, READ-2, DATA-1 and browser transfers |
| `changes/active/platform-console/HANDOFF.md` | Sequence and TASK-004 hold |
| `changes/active/platform-console/design/rust-build-cycle-plan.md` §§1.2, 5.3–5.6, S07–S26, §§10–14 | Package boundaries, proof and acceptance |
| `architecture/wyrd-design.md#recording-and-eventual-consistency` | Asynchronous recording and custody |
| `architecture/bifrost-design.md#durability-and-visibility` | Append durability and visibility |
| `architecture/wyrd-security-posture.md#authorization-and-policy` | Current authority, grant checks, tenant separation and attribution |
| `agent_docs/rust.md`, `agent_docs/errors.md`, `agent_docs/maintainer-style.md` | Rust ownership, errors, visibility and documentation |
| `TESTING.md` | Test tiers and capability lanes |

The following abbreviations identify current paths throughout this task.

| Abbreviation | Path |
|---|---|
| `P` | `changes/active/platform-console/design/rust-build-cycle-plan.md` |
| `A` | `changes/active/platform-console/acceptance.md` |
| `E` | `changes/active/platform-console/design/rust-build-cycle-evidence.md` |
| `Root` | `crates/wyrd/wyrd-server/src/` |
| `Foundation` | `crates/wyrd/wyrd-server-foundation/src/` |
| `Codec` | `crates/wyrd/wyrd-server-otlp-codec/src/` |
| `Outbox` | `crates/wyrd/wyrd-server-outbox/src/` |
| `Bifrost` | `crates/wyrd/wyrd-server-bifrost/src/` |
| `Auth` | `crates/wyrd/wyrd-server-auth/src/` |
| `HTTP` | `crates/wyrd/wyrd-server-http/src/` |
| `GitHub` | `crates/wyrd/wyrd-server-github/src/` |
| `Registry` | `crates/wyrd/wyrd-server-registry/src/` |
| `Analytics` | `crates/wyrd/wyrd-server-analytics/src/` |
| `Gateway` | `crates/wyrd/wyrd-server-gateway/src/` |
| `Verification` | `crates/wyrd/wyrd-server-verification/src/` |
| `Platform` | `crates/wyrd/wyrd-server-platform/src/` |
| `MCP` | `crates/wyrd/wyrd-server-mcp/src/` |
| `Testing` | `crates/wyrd/wyrd-testing/` |
| `Storage engine` | `crates/vala/bifrost-storage/src/` |
| `Oracle engine` | `crates/vala/bifrost-oracle/src/` |

Line references identify the reviewed input. Follow the named symbols as corrections move them.

## 4. Scope and execution rules

1. Run every command through `mise`. Inspect the owning task before introducing a command.
2. Use CodeGraph before source searches in the indexed repository.
3. Run one Cargo graph at a time per target directory. Preserve the repository target-directory configuration.
4. Work from an immutable input copy when the operation requires comparative source edits.
5. Do not use `cargo nextest list`. Use actual nextest execution and selected Cargo test executables for inventory.
6. Preserve every existing required assertion, test name, trigger, feature family and external prerequisite. No new ignored cases, silent skips, weakened assertions or suppression attributes.
7. Keep one authoritative implementation for each responsibility. Remove superseded implementations and forwarding paths in the same correction.
8. Preserve existing public wire contracts, error identities, authorization decisions, deployment behavior, SDK features, persisted formats and durability guarantees.
9. Add zero request-path PostgreSQL, Scribe, object-storage or Vault waits. Add no blocking operations to request execution.
10. Do not broaden production dependencies to accommodate test code.
11. Do not add a migration, new server-tier package, compatibility package, additional production feature family or parallel service.
12. Do not run performance benchmarks. S09's existing feature-specific functional assertions remain required.
13. Do not commit, push, publish, deploy or begin TASK-004.

A required change to an approved package direction or public contract invokes P §10.3. Stop and report the conflicting decision before implementing that deviation.

For unexpected failures, capture the actual trace and failing operation. Follow the implementation workflow's diagnostic requirements. A compilation failure, missing fixture or unavailable service cannot establish a behavioral regression.

## 5. Reconciled findings and closure ownership

| Finding | Classification | Disposition | Correction |
|---|---|---|---|
| FIND-BUILD-01 | High · INCORRECT | Confirmed | §7 |
| FIND-BUILD-02 | High · REGRESSION | Confirmed | §7 |
| FIND-BUILD-03 | High · REGRESSION | Confirmed, expanded | §8 |
| FIND-BUILD-04 | High · REGRESSION | Confirmed | §9 |
| FIND-BUILD-05 | High · VIOLATION | Confirmed | §10 |
| FIND-BUILD-06 | Medium · DRIFT | Confirmed, shared helper scope clarified | §§7, 11 |
| FIND-BUILD-07 | Medium · INCORRECT | Confirmed | §12 |
| FIND-BUILD-08 | High · INCORRECT | Confirmed | §13 |
| FIND-BUILD-09 | High · INCORRECT | Confirmed | §14 |
| FIND-BUILD-10 | Medium · VIOLATION | Confirmed | §15 |
| FIND-BUILD-11 | Medium · INCORRECT | Confirmed | §16 |
| FIND-BUILD-12 | High · EVIDENCE_GAP | Confirmed | §17 |
| FIND-BUILD-13 | High · EVIDENCE_GAP | Confirmed | §18 |
| FIND-BUILD-14 | Blocking · EVIDENCE_GAP | Confirmed | §19 |
| FIND-BUILD-15 | High · EVIDENCE_GAP | Confirmed | §20 |

Evidence gaps require valid execution evidence. They authorize production changes only where execution exposes a concrete defect.

## 6. Dependency-ordered implementation

Execute in this order.

| Order | Work | Exit before continuing |
|---|---|---|
| 1 | Preserve input, establish baseline test and feature inventory | Exact starting identity, reproducible baseline and exclusion inventory |
| 2 | Consolidate authorized queries, denial, stream faults and shared query helpers | One execution path, correct audit and working fault cases |
| 3 | Restore shared root and authentication ownership | One shared root allocation, one shared authentication bundle, working fixtures |
| 4 | Restore Gateway and Outbox regression coverage | Five recovered PG cases and exact diagnostic attribution |
| 5 | Remove PostgreSQL from focused OTLP compilation | Both dependency causes removed, projection and ingress parity retained |
| 6 | Remove remaining forwarding paths | All consumers import their actual owners |
| 7 | Correct dependency, tenant and CI selection enforcement | Positive and negative controls distinguish forbidden and permitted cases |
| 8 | Repair active acceptance and proposed-task selectors | Exact executable mappings and no displaced active target |
| 9 | Complete bounded rustdoc corrections and owner evidence | Changed APIs documented and owner map reconciled |
| 10 | Freeze corrected source and execute §§10.1–10.2 checks | Actual artifact, feature and warm-edit evidence |
| 11 | Execute §11 controls and mandatory S26 gates | All affected functional and supported-host proof |
| 12 | Record disk evidence, corrected lineage and handoff | Every S26 row resolved |
| 13 | Return the cumulative candidate for independent review | TASK-004 remains on hold |

Run focused regression controls when their owners become usable. Repeat affected controls after subsequent dependency, fixture or state changes.

Do not postpone discovery of an invalid owner boundary until the integrated build.

## 7. Restore authorized query ownership

**Findings:** FIND-BUILD-01, FIND-BUILD-02, FIND-BUILD-06  
**Authority:** P §5.4, S13, S15, S16, S19, S20, §11.

### 7.1 Diagnosed failure

`Bifrost/query.rs:162–282` and `Analytics/query/scheduled.rs:30–207` implement overlapping authorized execution.

The Bifrost path records the literal `vala:query` on Oracle object denial. The correct typed permission renders `bifrost_query:read`.

The Bifrost runner also constructs its query-fault field as `None`. The existing controller reaches Analytics through root state and never reaches Registry's new runner.

As a result, equivalent authorized reads can produce different denial records, and Registry's incomplete-stream journeys have lost their real trigger.

The duplicated responsibilities include the identical namespace conversion in `Analytics/bifrost/convert.rs:12–17`, the Bifrost implementation in `query.rs:55–60`, and the test-only `ClaimedQueryFault` projection of `ArmedQueryStreamFault`.

### 7.2 Single authorized execution implementation

Keep `Bifrost/query.rs::AuthorizedQueryRunner` as the owner of already-authorized execution.

Retain its constructor inputs.

```rust
pub fn new(
    bifrost: Arc<Bifrost>,
    context: AuthorizedQueryContext,
    cancellation: CancellationToken,
) -> Self
```

The runner owns exactly these runtime inputs. Remove its optional controller field and `with_fault_controller`.

Retain `run` and `run_with`. Preserve the existing batch callback contract and `ScheduledQueryOutcome`.

Move the common cancellable-open and settlement sequence into the Bifrost owner. Expose the cross-package operation needed by authenticated scheduled execution with these inputs.

```rust
pub async fn open_and_settle<F, B>(
    &self,
    requested_deadline_ms: Option<i64>,
    open: Pin<&mut F>,
    on_batch: B,
) -> Result<ScheduledQueryOutcome, WyrdError>
where
    F: Future<Output = Result<OracleQueryStream, WyrdError>>,
    B: FnMut(RecordBatch) -> Result<(), WyrdError>
```

Use `std::future::Future`, `std::pin::Pin` and the existing `RunningQueryControls::open_cancellable` contract. Pin the opening future at the caller. Do not box it or construct another runtime.

The sequence is mandatory.

1. Resolve the existing query controls.
2. Preserve the request deadline before moving the request.
3. Open using the same authorized tenant, request ID, cancellation token and deadline.
4. Preserve real owner cancellation during opening.
5. Apply the test-only stream fault once at the existing settlement boundary.
6. Consume using the existing decoder, batch callback and terminal validator.
7. Require a valid terminal followed by clean EOF.
8. Cancel and settle through the existing owner on refusal, premature EOF, decode failure, timeout or cancellation.
9. Preserve the original typed error and completion accounting.

Keep `settle_query_stream`, `consume_to_terminal`, `terminal_error`, `arrow_decode_error`, `deadline_instant` and `query_profile_recorder` in Bifrost. Restrict visibility to the narrowest level their remaining callers require.

### 7.3 Single object-denial implementation

Move the common authorized SQL dispatch and Oracle object-denial handling into a Bifrost-owned operation over the existing `Bifrost`, `AuthorizedQueryContext` and `BifrostQueryRequest`.

Both the already-authorized runner and Analytics' admitted SQL dispatch call this operation.

Retain `Bifrost::query_sql` as the existing Gate entry. Do not create a second Gate or Oracle dispatch implementation.

On `BifrostError::QueryForbidden` only, use the authorized context and `Outbox::audit_event_from_fields` to stage one denied decision.

Preserve all fields.

| Field | Required value |
|---|---|
| Tenant | Authorized context's data tenant |
| Request ID | Authorized context's request ID |
| Permission | Existing typed `Permission::bifrost_query_read()` identity |
| Operation | `vala.query.sync` |
| Resource | `vala.query` |
| Outcome | `AuditOutcome::Denied` |
| Principal | Context principal and kind |
| Credential | Context principal credential ID |
| Delegation | Existing delegation chain |
| Executor | Existing `executed_by` attribution |
| Read subject | Preserve `served_subject` in the Oracle context |

Use `delegated_attribution` and the existing executor projection. Preserve the original denied error without replacing its code or exposing SQL, table identity or credentials.

Keep the synchronous staging call on the process Scribe outbox. Do not await audit retention.

Do not stage another denial in Analytics after Bifrost has handled it.

Keep `Analytics/query/service.rs::QueryAuthority` responsible for public capability checks, lifecycle decisions and other genuine nonstream permission decisions, including predicate and profile operations.

Preserve the existing ordering of capability admission, live stream-authority admission, `EdgeTimer` handoff, scoped population, Gate dispatch and subsequent authority revalidation. Preserve HTTP short-stream coalescing and its fallback trace identity.

### 7.4 Remove the duplicate Analytics runner branch

In `Analytics/query/scheduled.rs`:

- Remove `ScheduledQueryCaller::new`.
- Remove the optional-caller representation.
- Keep `ScheduledQueryCaller::authenticated` for authenticated callers.
- Retain a concrete verified `Caller`, `AnalyticsState` and the bound Bifrost runner.
- Derive the Oracle context from the verified caller through the existing `oracle_context`.
- Delegate the admitted opening future from `service::stream_query` to `AuthorizedQueryRunner::open_and_settle`.
- Delete the duplicated direct `query_sql` branch, constructed temporary `Caller`, duplicated denial method and private test-only terminal-consumption wrapper.
- Remove the transitional `ScheduledQueryOutcome` reexport.

Migrate every already-authorized caller to `wyrd_server_bifrost::AuthorizedQueryRunner`.

| Owner | Files |
|---|---|
| Analytics | `rum/service.rs`, `usage/service.rs`, `query/service.rs` |
| Registry | `storage/inventory.rs`, `experiments/history.rs` |
| Platform | `platform/telemetry/traces.rs` |
| Verification | `inputs.rs`, `control/service.rs`, `control/service/inspection.rs`, `runner.rs`, `groups.rs`, `drift.rs` |
| Testing | `src/server.rs`, `src/verification.rs` |
| Testing journeys | `tests/server_verification/{pg_durable_verifier_work,pg_verification_groups,pg_hosted_compaction}.rs`, `tests/server_transport/pg_grpc_ingest_smoke.rs`, `tests/bifrost/server/{owner_inspection,query,verification_runtime}.rs` |

Pass `Arc::clone(&state.bifrost)` from the existing domain owner. Preserve the caller's existing context and cancellation token.

Keep `Verification/hosted/traces.rs` on the authenticated entry. It must continue through public admission.

Move the tests `scheduled_terminal_requires_clean_eof` and `scheduled_sink_folds_batches_and_refusal_ends_the_stream` and their test-local builders into `Bifrost/query.rs` under `mod tests`. Exercise the actual Bifrost consumer directly.

### 7.5 Bind the fault controller once

In `Bifrost/state.rs`, make each test-enabled Bifrost instance own one default `QueryStreamFaultController`.

Use the existing guard.

```rust
#[cfg(any(test, feature = "test-support"))]
```

Initialize it in `Bifrost::assembled`, `test_shell`, `test_shell_with_catalog` and `test_shell_with_query_dispatch`.

Expose the guarded borrowed accessor.

```rust
pub fn query_stream_fault(&self) -> &QueryStreamFaultController
```

Use this single controller for all existing test behaviors.

- Scheduled result truncation and stalls.
- HTTP early claim and deferred settlement.
- Bounded collection.
- Passive query resource-probe capture.
- Query profile retention override.

Remove the displaced controller storage, constructor parameters and forwarding from:

```text
Root/state.rs::TestHooks
Root/state.rs::AppState::assembled
Analytics/state.rs::AnalyticsStateInner
Analytics/state.rs::test_support::shell_state
Verification/domain_state.rs
Testing/src/server.rs
```

In `Testing/src/server.rs`, route the existing failure, stall, capture and profile-retention methods through the bound server's Bifrost controller.

In `Analytics/query/{service,collect}.rs`, preserve the distinct claim points. The HTTP path must claim before coalescing a ready stream. The scheduled path must apply exactly once after opening. A passive observer must remain passive.

Replace `Analytics/query/service.rs::ClaimedQueryFault` with `wyrd_server_bifrost::state::ArmedQueryStreamFault`. Remove the field-for-field reconstruction. Preserve the atomic `claim_with_state` operation.

Arm Analytics unit tests through their actual shell's Bifrost owner.

No test-control field, selection branch, locking operation or fault helper may enter a shipped server build.

### 7.6 Consolidate table-absence and namespace handling

Use `wyrd_server_bifrost::TABLE_NOT_FOUND` directly in:

```text
Platform/platform/telemetry/traces.rs
Verification/hosted/traces.rs
Verification/inputs.rs
Verification/groups.rs
```

Delete both `SPANS_NOT_CREATED` constants and the intermediate Verification reexport.

Preserve existing outcomes.

- Platform returns its existing empty diagnostic result for a genuinely absent table.
- Hosted verification preserves its existing not-yet-landed outcome.
- Experiment history preserves absence separately from degraded visibility.
- Other execution, authorization and visibility errors continue to propagate.

Delete `Analytics/bifrost/convert.rs` and its module declaration after moving both tests intact into `Bifrost/query.rs::tests`.

```text
bifrost_tables_namespace_parse_rejects_unknown
nested_field_description_preserves_identity_and_metadata
```

Import `wyrd_server_bifrost::namespace_from_wire` directly in Analytics `bifrost/service.rs`, `bifrost/expiration.rs` and `query/service.rs`.

Remove the Analytics service reexport of `arrow_decode_error` and `terminal_error`. Import those functions from Bifrost in `query/collect.rs` and any remaining consumers.

### 7.7 Required regression controls

Extend `Testing/tests/bifrost/server/query.rs::prove_object_scoped_role_matrix`, exercised through `tenant_scoped_roles_reach_only_their_granted_bifrost_tables`.

Use the real registered logs and spans UIDs. Build an authorized context restricted to the logs UID using the existing table scope, `PermissionSet`, `AuthorizedQueryContext::try_new`, typed read permission and `AuthMethod::Internal`. Preserve an independently known principal, credential, delegation chain and executor.

Run the real allowed logs query and denied traces query. Do not use the unrestricted `scheduled_context` unchanged.

For the denied query:

- No batch reaches the callback.
- The error is `WYRD_VALA_403_QUERY_FORBIDDEN`.
- The operation produces exactly one denied permission record for its request ID.
- The record carries `bifrost_query:read` and the independently supplied attribution.
- No successful read decision is recorded for that denied operation.
- No restricted table name, SQL text or credential is disclosed in the client error.

Use `await_audit_retained`, `retained_audit_records` and the existing audit inspection helpers after the operation. Select by request identity without filtering away incorrect permission or outcome values.

Exercise the scoped public query through its existing authenticated route as the corresponding admission control.

Exercise Registry's existing `ObjectInventory::reading_with` using a resolved SYSTEM authority that lacks the registered objects-table grant. Execute the real inventory read and inspect its denied record. Preserve the successful inventory control with the matching grant.

For experiment and Platform reads, exercise the real consumer using its existing authorized runner and a context missing the required table grant at the owner test boundary. Retain the real Oracle planning decision and caller-specific error mapping. Do not inject a fabricated `QueryForbidden` response or bypass admission.

Run:

```bash
mise run dev:test -- wyrd-server-bifrost \
  'test(=query::tests::scheduled_terminal_requires_clean_eof)'

mise run dev:test -- wyrd-server-bifrost \
  'test(=query::tests::scheduled_sink_folds_batches_and_refusal_ends_the_stream)'

mise run dev:test -- wyrd-server-bifrost \
  'test(=query::tests::bifrost_tables_namespace_parse_rejects_unknown)'

mise run dev:test -- wyrd-server-bifrost \
  'test(=query::tests::nested_field_description_preserves_identity_and_metadata)'

mise run dev:test -- wyrd-server-analytics \
  'test(=query::service::tests::revalidated_http_handles_probeless_streams_and_defers_faulted_settling)'

mise run dev:test -- wyrd-server-analytics \
  'test(=query::service::tests::delegated_dispatch_rejects_actor_or_credential_change_and_allows_unrelated_update)'

mise run dev:journey -- server_registry \
  'test(=pg_card_declaration_route::card_reads_use_the_inventory_and_its_reads_are_scoped)'

mise run dev:journey -- server_registry \
  'test(=pg_experiment_tracking::a_failed_or_degraded_query_answers_nothing_complete)'
```

The inventory test must observe the armed schema EOF, HTTP 502, `WYRD_VALA_502_QUERY_STREAM_INCOMPLETE`, followed by the successful `prompt.txt` answer.

The experiment test must observe the schema failure, interrupted batch, refused complete answer, existing degraded visibility 503 and exact recovered Run and search results.

Execute the ignored query journeys using the PostgreSQL runner in §18.

Mutation controls must distinguish:

| Broken implementation | Required failure |
|---|---|
| Restore `vala:query` | Exact retained permission mismatch |
| Remove denial staging | Missing retained decision |
| Stage a second denial | Decision cardinality mismatch |
| Drop executor or delegation | Attribution mismatch |
| Disconnect the controller | Armed Registry failure returns success |
| Consume the controller twice | Subsequent fault or unaffected read fails |
| Accept EOF after schema or batch | Incomplete-stream or terminal assertion fails |
| Broaden missing-table handling | Nonabsence error becomes empty or not-yet-landed |
| Remove public revalidation | Revoked actor or credential receives protected output |

## 8. Restore cheap composed state and authentication extraction

**Finding:** FIND-BUILD-03  
**Authority:** P §5.5, S14, S21, §11 and `agent_docs/rust.md`.

### 8.1 Confirmed scope

`Root/state.rs:96–113` contains eight cloneable handles. Seven domain states are already single-Arc newtypes.

`Auth/state.rs:29–126` stores `ServerAuth` by value inside `AuthHandles`. `ServerAuth` has 15 fields. Seven lack an explicit Arc wrapper.

```text
human_connections
platform_login
social_sign_in
application_mail
token_exchange_settings
trusted_ingress
public_origin
```

`TrustedIngress` owns configured proxy data. `public_origin` is an owned URL.

All seven state projections reconstruct authentication handles and clone `ServerAuth`.

| Projection | File |
|---|---|
| AppState | `Root/state.rs` |
| AnalyticsState | `Analytics/state.rs` |
| GatewayState | `Gateway/state.rs` |
| GithubState | `GitHub/state.rs` |
| PlatformState | `Platform/state.rs` |
| RegistryState | `Registry/state.rs` |
| VerificationState | `Verification/domain_state.rs` |

The five affected extractors are `PublicOrigin`, `RequestSource`, `HttpPrincipal`, `HttpCaller` and `HttpPlatformCaller`. Four directly extract handles. `HttpCaller` delegates to `HttpPrincipal`.

The five middleware entry points in `HTTP/middleware/authenticate.rs` are:

```text
require_authenticated
require_tenant_authenticated
require_bifrost_authenticated
require_otlp_authenticated
require_tenant_route
```

These are affected entry points. They do not all execute on every request.

### 8.2 Compose one shared authentication bundle

In `Auth/state.rs`, replace the by-value bundle with an Arc-backed owner.

```rust
#[derive(Clone)]
pub struct AuthHandles(Arc<AuthHandlesInner>);

struct AuthHandlesInner {
    postgres: Arc<ServerPostgres>,
    auth: ServerAuth,
    outbox: Arc<ScribeOutbox>,
}
```

Keep the constructor's three existing arguments. Make it non-const and allocate the inner value once.

Implement `Deref<Target = ServerAuth>` for immutable access. Provide borrowed `postgres()` and `outbox()` accessors returning references to the existing Arc handles. Keep `token_grants` and `browser_sessions` on `AuthHandles`.

Update Authentication and HTTP consumers to use the immutable owner and borrowed handles. Remove direct dependence on the previous public bundle fields.

Change `ServerAuth.public_origin` to `Arc<url::Url>` and `HTTP/extract.rs::PublicOrigin` to carry that Arc. Construct it once from the validated origin. Borrow the URL at its consumers.

Update:

```text
Auth/state.rs::ServerAuth::default
Root/boot/mod.rs
Platform/auth/browser.rs
Platform/admin/identity.rs::origin
Auth/test_support.rs
HTTP/extract.rs
HTTP/middleware/authenticate.rs
Auth/platform.rs
```

Retain the existing URL validation, exact-origin comparisons and redirect behavior.

Do not add a borrowed request lifetime to retained domain state.

### 8.3 Bind the bundle at composition

Change `AppStateInner.auth` and all six authentication-consuming domain-inner `auth` fields to `AuthHandles`.

Complete the existing `ServerAuth` assembly, including human-login attachment and all configured services, before constructing `AuthHandles`.

Construct the bundle once from that assembled owner, the process PostgreSQL handle and the exact Bifrost Scribe outbox. Clone only the shared bundle into domain states.

Every `FromRef` implementation returns the already-bound handle.

```rust
state.auth.clone()
```

This clone must increment one Arc reference. It must never clone `ServerAuth`.

In `Root/http/router.rs`, extract the shared bundle once for authentication middleware composition. Pass its clones into `from_fn_with_state` for the existing authentication and tenant-routing layers.

Keep the existing route grouping, audience distinctions, request-ID placement, public routes, tenant-key checks and default-deny behavior.

Do not change the unrelated boot configuration type in `Root/boot/auth.rs`.

### 8.4 Restore one-Arc root cloning

In `Root/state.rs`, retain the existing `AppStateInner` owner record and introduce one private composed allocation containing that record and the seven domain states.

```rust
#[derive(Clone)]
pub struct AppState(Arc<ComposedState>);
```

`ComposedState` owns:

```text
AppStateInner
RegistryState
AnalyticsState
GatewayState
VerificationState
GithubState
PlatformState
McpState
```

Store `AppStateInner` by value inside this allocation. Remove the separate Arc around that record.

Keep `Deref<Target = AppStateInner>`. Return references to stored states from existing getters. Remove `const` from getters whose access now passes through Arc dereferencing.

Preserve:

- Single `bind_object_inventory` at composition.
- Single construction of each domain state.
- Existing service, resource, credential and cache identity.
- Boot ownership of initialization and shutdown.
- Existing non-clone Scribe coordination and Forge compaction lifetimes.

In `into_owners_for_test`, consume the single Arc through `Arc::into_inner`, preserve the named unshared-state invariant, drop the sibling states and return the existing `AppStateInner`.

A live root clone must still prevent taking exclusive ownership.

### 8.5 Correct fixture construction

Update the existing owner constructors in:

```text
Root/test_support.rs
Root/app/server.rs
Auth/test_support.rs
Analytics/state.rs
Gateway/state.rs
Registry/state.rs
Platform/state.rs
Verification/domain_state.rs
```

Build the final PostgreSQL and outbox handles before publishing the authentication bundle.

When an existing test intentionally changes authentication, provide a guarded Auth-owned `auth_mut_for_test(&mut self) -> &mut ServerAuth` using `Arc::make_mut` on the inner fixture representation. Keep it under `cfg(any(test, feature = "test-support"))`.

Do not expose mutable production authentication.

Update deliberate mutations in:

```text
HTTP/middleware/authenticate.rs
Gateway/pg_administration_tests.rs
Gateway/pg_invocation_tests.rs
Platform/admin/routes.rs
Platform/admin/identity.rs
Platform/auth/callback.rs
Platform/auth/browser.rs
Platform/auth/jwt_bearer.rs
Testing/tests/server_transport/pg_router_smoke.rs
```

Where fixture setup replaces a PostgreSQL handle or Scribe outbox, construct the final bundle from the replacement before sharing it.

In particular, preserve recording-shell consistency in Analytics, Gateway, Platform and Verification. Both Platform's nested Gateway state and Verification's nested Registry, Analytics and Gateway states must reference the correct process-wide handles.

The test that deliberately removes the token verifier may clone the underlying `ServerAuth` during fixture construction. No live extractor may use that operation.

### 8.6 Check principal extensions first

In `HTTP/extract.rs::HttpPrincipal::from_request_parts`, inspect the verified principal extension before invoking `AuthHandles::from_ref`.

On a hit, return the stored principal with its original tenant, delegation and request identity.

On a miss, obtain the shared handles once, verify the bearer through the existing verifier and authorize using the existing authority cache and PostgreSQL owner.

Keep `HttpCaller` delegated through `HttpPrincipal`. Preserve the independent request-ID extraction.

`RequestSource` borrows the trusted ingress configuration. `PublicOrigin` clones only the shared URL Arc. `HttpPlatformCaller` retains platform-session verification.

### 8.7 Required proof

Extend the existing HTTP extension-hit test with a test-local `FromRef` implementation counting handle extraction.

Use a real `test_auth_handles()` bundle.

- A preverified principal returns the expected identity with zero handle extractions.
- A valid bearer without the extension uses the verifier and performs one handle extraction.
- Invalid and missing credentials retain existing rejection codes.
- `HttpCaller` preserves the stored principal and request ID.
- A configured trusted proxy and configured public URL preserve their current behavior.

In root state tests, construct one composed shell and verify pointer identity of the borrowed underlying `ServerAuth` through all seven projections. Check public-origin Arc identity, shared PostgreSQL identity and outbox identity. Verify root clone identity and the unshared-owner extraction invariant.

Run:

```bash
mise run dev:test -- wyrd-server-http \
  'test(/^extract::tests::/)'

mise run dev:test -- wyrd-server-http \
  'test(/^middleware::authenticate::tests::/)'

mise run dev:test -- wyrd-server-auth \
  'test(/^source::tests::/)'

mise run dev:journey -- server_transport \
  'test(=pg_router_smoke::request_with_real_jwt_passes_extractor)'

mise run dev:journey -- server_transport \
  'test(=pg_router_smoke::request_with_missing_header_returns_401_unauthenticated)'

mise run dev:journey -- server_transport \
  'test(=pg_router_smoke::v1_request_without_verifier_configured_returns_503)'

mise run dev:journey -- server_transport \
  'test(=pg_router_smoke::production_profile_requires_a_token_verifier_on_a_serving_target)'

mise run dev:journey -- server_platform \
  'test(=pg_browser_sessions::browser_session_requests_enforce_origin_and_bearer_precedence)'

mise run dev:journey -- server_verification \
  'test(=pg_verification_routes::direct_execution_judges_inline_without_enqueueing)'
```

Verify the added root state test through its exact new name.

Mutation controls:

- Move handle extraction above the extension lookup. The zero-extraction assertion must fail.
- Deep-copy `ServerAuth` in one projection. Pointer identity must fail.
- Rebind one fixture to its original outbox after recording setup. The actual recording assertion must fail.
- Replace the shared root with separately cloned domain fields. The root representation and clone audit must reject the change.

## 9. Recover displaced Gateway and Outbox assertions

**Finding:** FIND-BUILD-04  
**Authority:** P S09, S12, S17, S19–S21, §§11, 14 and repository testing rules.

### 9.1 Baseline

The reference source is:

```text
HEAD:crates/wyrd/wyrd-server/src/components/gateway/pg_invocation_tests.rs
```

Read the original bodies before relocating them.

```bash
mise exec -- git show \
  HEAD:crates/wyrd/wyrd-server/src/components/gateway/pg_invocation_tests.rs
```

The five missing cases are exactly:

| Original line | Test | Destination |
|---|---|---|
| 826 | `gateway_managed_credentials_resolve_per_tenant_across_restart_and_rotation` | Platform |
| 1002 | `a_maintenance_pass_refreshes_the_gateway_that_ran_it` | Platform |
| 7829 | `gateway_agent_calls_start_only_on_a_compatible_adapter` | Verification |
| 7956 | `lane_wait_spends_the_agent_call_budget` | Verification |
| 8578 | `critical_pressure_cancels_the_execution_a_model_call_belongs_to` | Verification |

Preserve the original test names, assertions, fixture triggers and failure observations.

### 9.2 Shared Gateway test support

Add `Gateway/pg_gateway_support.rs` and declare it in Gateway `lib.rs` under the existing test-support guard.

```rust
#[cfg(any(test, feature = "test-support"))]
pub mod pg_gateway_support;
```

This module owns shared test-only Gateway fixture mechanics. It must depend only on Gateway's existing normal and test-support capabilities.

Move the shared portions of `Gateway/pg_invocation_tests.rs`:

```text
Step
Scripted
Held
RecordingKeys
serving
principal
invoker
model
open_access
model_access
amount
usage
completed
failed
request
configure
capture_metadata
warm
served
reloaded
persist
settle_gateway_tasks
drain_gateway
```

Move the shared `caller`, `admin` and `audit_decisions` helpers from `Gateway/pg_administration_tests.rs`.

Keep helpers used solely inside Gateway's PG modules private or `pub(crate)`. Expose only the guarded functions, constructors and observations actually needed by Platform and Verification. Keep `PgFixture` construction in the consuming test modules.

Factor the common Gateway construction currently inside `replica` and `managed_replica` into one guarded Gateway fixture constructor accepting the supplied provider dispatch and optional KMS. Reuse the current `GatewayEngine`, credential resolver, deployment health and offline test price catalog.

Keep `managed_replica` where its existing Gateway callers still require it.

Extend the existing `GatewaySnapshots::listening` guard in `Gateway/snapshots.rs:735` to `cfg(any(test, feature = "test-support"))`.

The expired-bound assertion requires `CallFailure.dispatched` and `CallFailure.settled`, which are `pub(crate)`. Preserve those visibilities. Put the existing assertion in a guarded Gateway support function taking `&CallFailure`. Pass the real returned failure from the Verification test.

Do not add reverse Gateway dependencies on Platform or Verification. Both consuming packages already enable Gateway's test-support feature through their dev dependencies.

### 9.3 Platform-owned maintenance cases

Add `Platform/pg_gateway_tests.rs`, registered as a private `#[cfg(test)] mod pg_gateway_tests` in Platform `lib.rs`.

Move the two original tests and `assert_pass_serves` from the original Gateway source ranges 813–1043.

Move these displaced helpers from the current Gateway module to the Platform test module:

```text
managed_envelope
replace_managed_envelope
configure_managed
invoke_managed
assert_refused
```

Reuse:

- `crate::platform::stored_secrets::StoredSecretMaintenance`.
- Its existing `run` and `pub(crate) run_serving`.
- `PlatformState::gateway_state()`.
- Platform `state::test_support` fixture construction and `seeded_kms`.
- `wyrd_dev_fixtures::kms::TransitFixture`.
- The guarded shared Gateway fixture mechanics.

Adapt Platform's existing `test_owners` and `build_owners` fixture construction to accept the selected Gateway and authentication configuration before publication.

Each replica must use fresh runtime handles over the same fixture database. Construct one shared PostgreSQL owner, one Bifrost owner, one authentication bundle and one corresponding Gateway state per replica.

Start the existing refresh listener and wait for its readiness before changing configuration.

Preserve all original observations:

1. Different tenants using the same credential name dispatch with their own credential.
2. An envelope copied between tenants fails closed.
3. Missing or incorrect wrapping material refuses dispatch without leaking the secret.
4. Restart reopens the correct stored credential.
5. Rotation and retained-key recovery preserve the original tenant binding.
6. Rewrapping preserves the original successful and failed counts, including the original `(2, 0)` observation.
7. The maintenance case uses the delayed Transit fixture with the original 300 ms delay.
8. Routine and recovery passes preserve their `(1, 0)` observations.
9. The exact serving replica that performed maintenance observes its replacement snapshot before return.
10. A subsequent call uses the refreshed credential without another remote preparation operation.

Do not substitute direct database inspection for the actual provider credential observed at dispatch.

### 9.4 Verification-owned agent and pressure cases

Add `Verification/pg_gateway_tests.rs`, registered as a private `#[cfg(test)] mod pg_gateway_tests` in Verification `lib.rs`.

Move the original adapter, lane and pressure cases, including the local `chat` construction and the full original assertion sequences from source ranges 7818–8188 and 8568–8640.

Use:

```text
crate::ServerWyrdGatewayCaller
crate::hosted::blocks::as_one_operation
crate::hosted::blocks::cancellable
wyrd_server_gateway::GatewayInvocation
VerificationState::gateway_state
Verification/domain_state.rs::test_support::test_state_with_scribe
```

Extend the existing Verification test-state construction to accept the selected fixture's PostgreSQL handles, Gateway, recording Scribe and process resources.

Install the recording outbox before cloning Bifrost into any domain state.

The Verification state and Gateway state must use the same workload ledger and cancellation ownership. For the pressure case, preserve the original resource configuration of four CPU lanes and the two 512 MiB memory limits. The existing unrestricted Verification test shell would mask this trigger.

Retain the original behaviors.

**Adapter compatibility**

- Submit the real agent call against the incompatible adapter.
- Refuse before provider dispatch.
- Submit the compatible call through the same agent adapter.
- Preserve actual observed provider selection, accounting and decision assertions.

**Lane deadline**

- Hold the lane's only permit.
- Submit the actual admitted agent call with its original finite budget.
- Observe timeout while queued, with no dispatch.
- Exercise cancellation while waiting and verify prompt resolution.
- Release the permit and prove subsequent usable capacity.
- Exercise the hanging provider and eventual timeout.
- Preserve the independent successful reply.
- Run the expired `GatewayInvocation::bounded(...).run(...)` case.
- Preserve the actual failure fields, capture cardinality and refusal state.
- Preserve separate timed-out and cancelled outcomes, decision counts and permit recovery.

**Execution-level pressure**

- Hold the real provider dispatch.
- Run the invocation as a nested `Workload::Verification` operation.
- Confirm positive Verification bytes and zero independent Gateway bytes.
- Drive the existing workload commitment control through its original critical samples.
- Observe execution cancellation with the original `EngineError::Busy` reason.
- Confirm release of Verification's resources.

Do not generate synthetic host load.

Remove the displaced adapter documentation preceding the unrelated remaining Gateway test.

### 9.5 Restore diagnostic attribution

In `Outbox/scribe_outbox.rs::unit_tests::diagnostics_are_bounded_independently_of_tenant_spans`, retain the existing outage, bounding, unattached-drop and recovery controls.

For the successful recording leg, use `crate::recording::RecordingScribe::default()`.

Inspect `received()` after settlement.

Require exactly one frame with:

```text
tenant = DataTenantId::SYSTEM_OWNER
table = bifrost.traces.spans
rows = 1
pairs = [Attribution::unresolved()]
```

Retain the existing scripted fixture only where its distinct scripted behavior is still exercised.

An incorrect actor, principal, tenant, table, row count or additional frame must fail this test.

### 9.6 Execute restored cases

```bash
mise run dev:test -- wyrd-server-outbox \
  'test(=scribe_outbox::unit_tests::diagnostics_are_bounded_independently_of_tenant_spans)'

mise run dev:test -- wyrd-server-outbox \
  'test(=scribe_outbox::unit_tests::cancelled_encoding_retains_delivery_capacity)'
```

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -euo pipefail
mise run db:migrate:all:inner
failed=0

for case_name in \
  gateway_managed_credentials_resolve_per_tenant_across_restart_and_rotation \
  a_maintenance_pass_refreshes_the_gateway_that_ran_it
do
  mise run dev:test -- wyrd-server-platform \
    "test(=pg_gateway_tests::${case_name})" || failed=1
done

for case_name in \
  gateway_agent_calls_start_only_on_a_compatible_adapter \
  lane_wait_spends_the_agent_call_budget \
  critical_pressure_cancels_the_execution_a_model_call_belongs_to
do
  mise run dev:test -- wyrd-server-verification \
    "test(=pg_gateway_tests::${case_name})" || failed=1
done

exit "$failed"
'
```

Record five individual selected passes.

Repeat the affected original Gateway administration and invocation tests after relocating their shared fixtures.

### 9.7 Inventory controls

Compare the Rust test-declaration multiset across baseline and corrected `crates/` and `sdks/`, including extracted and untracked source.

Account for relocated cases by their test names and destination modules. Preserve ignored attributes and reasons. Compare assertion bodies for displaced cases.

The pre-remediation differences are exactly five missing tests, zero newly ignored tests and the missing diagnostic attribution assertion.

Retain these independently reconciled cases:

```bash
mise run dev:test -- wyrd-client \
  'test(=bifrost::grpc::tests::attempt_error_classifies_busy_vs_permanent_capacity_statuses)'

mise run dev:journey -- server_transport \
  'test(=client_grpc_tls::https_endpoint_trusts_the_platform_roots)'
```

The TLS journey must still execute its real child process, use the corrected exact child selector and confirm one passing child case.

Preserve busy retryability and permanent rejection of both oversized payload and WAL-disk-full statuses.

Do not duplicate those preserved tests.

## 10. Isolate OTLP parsing from PostgreSQL

**Finding:** FIND-BUILD-05  
**Authority:** P S11, §5.4, §§10.1, 10.3.

### 10.1 Diagnosed dependency paths

`crates/wyrd/wyrd-server-otlp-codec/Cargo.toml` currently reaches PostgreSQL through two independent paths.

1. `bifrost-oracle` reaches the SQL-backed engine graph.
2. The development `workspace-hack` dependency enables PostgreSQL features independently.

Direct substitution of `bifrost-storage` retains SQL dependencies.

The parser requires pure borrowed OTLP input representations, input limits, canonical projection widths and two decode error shapes. Storage-specific projection, Gate and catalog behavior remain in their existing owners.

### 10.2 Move pure wire input representations once

The existing shared dependency `wyrd-tonic/server` already owns the OTLP generated message surface.

Under its existing server-gated `otlp` module in `crates/wyrd/wyrd-tonic/src/lib.rs`, declare:

```text
crates/wyrd/wyrd-tonic/src/otlp/input.rs
crates/wyrd/wyrd-tonic/src/otlp/traces_input.rs
crates/wyrd/wyrd-tonic/src/otlp/logs_input.rs
```

Move the pure representations and their implementations from `Storage engine/tables/signal.rs:65–361`:

```text
PoolRange
PooledValue
PooledEntry
AttributePool
AttributeList
ResourceInput
ScopeInput
Attributes
Attribute
ValueRef
Values
```

Move the borrowed view implementations from:

```text
Storage engine/tables/traces/input.rs
Storage engine/tables/logs/input.rs
```

Preserve their lifetime parameters, borrowed slices, pooled indexing, `Cow` ownership and generated-message conversions.

Keep `ENTITY_REF_*`, `VariantFailure`, Variant encoding, schema fields, Arrow projection, promotion and table behavior in Storage.

Remove the former input module declarations and forwarding exports. Update storage projection consumers, Oracle `gate/{mod,attribution}.rs`, the codec modules and root OTLP ingress to import the shared representations directly.

Do not introduce a new dependency direction. Both Storage and the codec already consume `wyrd-tonic/server`.

Keep these views absent from the default client-only tonic feature family.

### 10.3 Supply canonical preflight values from ingress

Generalize the existing `JsonOutputWidths` representation into one codec-owned `DecodeBudget` shared by protobuf and JSON preflight.

It carries:

```rust
pub struct DecodeBudget {
    pub request_bytes: usize,
    pub expanded_bytes: usize,
    pub value_depth: usize,
    pub row: usize,
    pub event: usize,
    pub link: usize,
    pub exemplar: usize,
}
```

Use an immutable, copyable representation. Remove the duplicate width holder and its codec-local `for_root` construction.

In `Root/http/otlp.rs`, make the existing `OtlpSignal` visible within the root crate and implement:

```rust
pub(crate) fn budget(self, limits: OtlpWireLimits) -> DecodeBudget
```

Use the actual Gate limits and canonical width owners.

| Signal | Width source |
|---|---|
| Traces | `SpanOutputWidths::new()` |
| Logs | `log_row_output_bytes()` |
| Metrics | `MetricOutputWidths::new()` |

Use `limits.request_bytes`, `limits.expanded_bytes()` and `limits.value_depth`. Set only inapplicable nested widths to zero.

Keep time-partition enforcement in its existing engine owner.

Use this same conversion at every HTTP and gRPC preflight site.

Update all nine codec source files where applicable:

```text
otlp_decode.rs
otlp_decode_pool.rs
otlp_decode_tests.rs
otlp_json.rs
otlp_logs_decode.rs
otlp_logs_json.rs
otlp_metrics_decode.rs
otlp_metrics_json.rs
otlp_trace_json.rs
```

Preserve preflight before reservation, reservation before materialization, ownership of decode memory, fixed-capacity construction, fallback decoding and Gate preparation.

Do not reproduce canonical Arrow width calculations or production limit constants inside the codec.

### 10.4 Preserve typed failures

Define a codec-local, `thiserror`-derived `DecodeError` containing only the actual parser failures.

```rust
Decode(String)
PayloadTooLarge { bytes: u64, limit: u64 }
```

Use the existing workspace `thiserror` dependency.

This internal parser error is converted at the existing server ingress boundary. It does not define an additional externally exposed problem identity.

Implement one exhaustive `pub(crate)` conversion function in `Root/http/otlp.rs` from `DecodeError` to `bifrost_oracle::gate::IngestError`.

Move the original detail string and preserve both byte-count fields exactly.

Use this same function in `Root/grpc/otlp.rs` and HTTP ingress before the existing `ingest_status` and `ingest_error_to_response` conversions.

Retain `IngestError::to_wyrd_error(table_hint)` as the public-error owner. Malformed requests retain the appropriate signal table and original detail. Oversized requests retain the existing payload-too-large identity and limit.

No string matching, generic validation fallback or second protocol error catalog is permitted.

### 10.5 Projection and parser fixtures

Keep pure scanner, capacity, depth, overflow, merge, fallback and wire-format tests in the codec.

Preserve the existing small-limit controls. A 4096-byte request ceiling and its 16384-byte expanded ceiling remain explicit test inputs. The generous control must increase both relevant ceilings so the original independent rejection observations remain meaningful.

Keep one shared set of test builders.

Move the shared rich trace/log builders, edge and compact inputs, attribute builders, capacity measurements and byte-enumeration loops needed across the projection boundary into `Codec/projection_fixtures.rs`.

Expose the projection fixture entry points only through a codec `test-support = []` feature activated by the root's dev dependency.

```toml
[dev-dependencies]
wyrd-server-otlp-codec = { workspace = true, features = ["test-support"] }
```

Retain the root's normal feature-free dependency.

Register the fixture module under `cfg(any(test, feature = "test-support"))`. Keep the pure reusable builders crate-visible. Gate cross-crate projection fixture entry points under `test-support`.

The fixture entry points receive the supplied `DecodeBudget` and a callback borrowing both generated and borrowed inputs. They retain the actual private decoder calls and original capacity assertion.

Move these two projection tests into `Root/http/otlp.rs::tests`.

```text
borrowed_trace_decode_projects_like_generated_decode
borrowed_log_decode_projects_like_generated_decode
```

Use real Gate defaults through the root's budget conversion. Preserve:

- Every original input and malformed or unusual representation.
- Actual successful borrowed decoding.
- Generated decoding of the same input.
- The complete capacity comparison.
- All original projected batches and outcomes.
- Rejection counts and messages.
- `span_card_uids` and `log_card_uids` equality.

No Oracle or Storage dependency may enter the codec's production or test graph to support these tests.

### 10.6 Correct Hakari ownership

In `.config/hakari.toml`, add only `wyrd-server-otlp-codec` to the existing `[traversal-excludes].workspace-members`. Retain all existing SDK exclusions.

Remove the codec's `bifrost-oracle` dependency and generated development `workspace-hack` membership through the owning Hakari mechanism.

```bash
mise exec -- cargo hakari manage-deps -p wyrd-server-otlp-codec --yes
mise exec -- cargo hakari generate
mise run check:workspace-hack
mise run check:deps
```

Update the lockfile through Cargo as required by the manifest changes. Preserve all six pinned local Git sources and revisions.

The generated workspace-hack manifest must be regenerated. Do not manually delete individual generated SQLx entries.

### 10.7 Required proof

```bash
mise run dev:check -- wyrd-server-otlp-codec
mise run dev:lint -- wyrd-server-otlp-codec
mise run dev:test -- wyrd-server-otlp-codec 'all()'

mise run dev:test -- wyrd-server \
  'test(=http::otlp::tests::borrowed_trace_decode_projects_like_generated_decode)'

mise run dev:test -- wyrd-server \
  'test(=http::otlp::tests::borrowed_log_decode_projects_like_generated_decode)'

mise run dev:test -- wyrd-server \
  'test(/^http::otlp::tests::/)'

mise run dev:journey -- server_transport \
  'test(=pg_grpc_ingest_smoke::otlp_unauthenticated_precedes_decode)'

mise run test:bifrost:journey:otlp
```

Inspect the actual codec test build as specified in §17.

Reject any selected artifact for:

```text
wyrd-sql
vala-sql
sqlx
sqlx-postgres
bifrost-oracle
bifrost-storage
wyrd-server
wyrd-testing
wyrd-capacity
wyrd-server-gateway
wyrd-server-verification
```

The tonic server's transport dependencies do not authorize server router composition.

Confirm the ignored OTLP negative journey `negative::pg_tests::projected_fan_out_above_expanded_ceiling_is_refused_before_ack` actually executes.

Mutation controls:

- Remove the real projected row width. Fan-out accounting must fail.
- Accept a four-row expansion exceeding the original ceiling. Refusal assertions must fail.
- Force borrowed decoding to fall back for a supported input. The borrowed projection control must fail.
- Change a malformed error's signal table or details. Protocol mapping assertions must fail.
- Reintroduce either PostgreSQL dependency path independently. Focused artifact isolation must fail.

## 11. Complete the owner cutover

**Finding:** FIND-BUILD-06  
**Authority:** P §§5.3–5.4, S21, §14.

### 11.1 Root forwarding paths

Remove the displaced public forwarding declarations after migrating all users.

| Current forwarding location | Direct owner |
|---|---|
| `Root/state.rs:29–32` | `wyrd_server_foundation` |
| `Root/state.rs:34–43` | `wyrd_server_bifrost` |
| `Root/boot/mod.rs:8` | `wyrd_server_bifrost::data_root` |
| `Root/boot/mod.rs:400` | `wyrd_server_bifrost::compose_bifrost` |
| `Root/config.rs:26` | `wyrd_server_foundation` |
| `Root/config.rs:27–29` | `wyrd_server_gateway` |
| `Root/config.rs:31–38` | `wyrd_server_bifrost::config` |
| `Root/config.rs:39` | `wyrd_server_foundation::PEER_SERVER_NAME` |
| `Root/config.rs:704` | `wyrd_server_github::GithubAppSettings` |
| `Root/config.rs:1100` | `wyrd_server_auth::cookies` |
| `Root/http/mod.rs:9–12` | `wyrd_server_http` |
| `Root/lib.rs` forwarded `ServerTarget`, `ServeMode` | `wyrd_server_foundation` |

Use private imports where the root itself consumes those types.

Retain root-owned lifecycle and composition surfaces, including `AppState`, `AppStateInner`, `TestHooks`, `validate_production_settings`, `WyrdServer`, `BootedServer`, `BootExit`, `BoundServer`, `WyrdServerConfig`, `build_router`, startup, worker supervision and root SPA functionality.

Update `Root/main.rs`, `app/`, `boot/`, `config.rs`, `state.rs`, `http/`, `grpc/` and test support to import extracted owners directly.

### 11.2 Domain forwarding paths

Remove the displaced Analytics `usage::projector` export. Import `ScribeUsageEmitter` from `wyrd_server_outbox` in the existing consumers, including `Testing/tests/bifrost/forge/partition_expiry.rs`.

In `Platform/auth/mod.rs`, delete the compatibility `source` module and unrelated forwarding exports. Migrate callers to `wyrd_server_http`, `wyrd_server_auth::cookies` and the existing authentication owner as appropriate.

Apply the same ownership rule to displaced cross-owner reexports in:

```text
Auth/audit.rs
Analytics/query/service.rs
Analytics/query/scheduled.rs
Gateway/capture.rs
Gateway/invocation.rs
Registry/cards/routes.rs
Registry/storage/inventory.rs
Platform/auth/oauth.rs
Platform/platform/builtins.rs
Platform/platform/telemetry/mod.rs
Verification/authority.rs
Verification/results.rs
Verification/state.rs
Verification/inputs.rs
```

Use the actual owning crate for shared captured records, gateway context, audit construction, idempotency extraction, checkpoints, result payloads, diagnostic metrics and SYSTEM authority.

Retain legitimate exports of a package's own capabilities and designated tier interfaces. Do not replace a removed forwarding path with another unrelated package's reexport.

In particular, do not create a direct MCP-to-Outbox dependency when resolving imports.

### 11.3 External consumers and lifecycle test

Update Testing's direct consumers, including:

```text
src/server.rs
src/bifrost/cluster.rs
src/github.rs
src/server_journeys/github_pr.rs
tests/server_transport/pg_router_smoke.rs
tests/server_transport/pg_grpc_ingest_smoke.rs
tests/server_transport/pg_merge_http_protected.rs
tests/server_platform/
tests/server_registry/
tests/server_verification/
tests/bifrost/
tests/gateway/
```

Use the existing manifest dependencies for Foundation, Bifrost and the domain owners.

Preserve root-owned APIs such as `wyrd_server::http::spa`, the CLI's SPA extraction test and the boot worker entry points.

In `Root/app/mod.rs::tests::forge_runtime_lives_until_worker_supervision_drains`, update the test harness's ownership assertion to the actual Bifrost-owned `ForgeCompactionRuntime` field.

Retain all ordering assertions, including the awaited serving frame, unique release site and Forge release before Scribe coordination release.

```bash
mise run dev:test -- wyrd-server \
  'test(=app::tests::forge_runtime_lives_until_worker_supervision_drains)'

mise run dev:test -- wyrd-server \
  'test(=app::tests::process_role_composition_has_one_forge_owner)'
```

Complete a production and test-support reference audit. No active consumer may depend on a removed path.

## 12. Repair dependency and tenant enforcement

**Finding:** FIND-BUILD-07  
**Authority:** P §§5.3, 12.2, 14 and tenant isolation rules.

### 12.1 Dependency checker

Modify `scripts/checks/deps.sh`.

Remove `wyrd-server-outbox` from the direct `wyrd-server-mcp` allowance only.

Retain the legitimate transitive Outbox allowance through the permitted domain owners.

Extend the existing `deny` checks to cover all shipped SDK families using the same anchored server-package exclusion.

```bash
deny 'wyrd-server(-.*)?' -p wyrd-ai
deny 'wyrd-server(-.*)?' -p wyrd-sdk-ts
deny 'wyrd-server(-.*)?' -p wyrd-sdk-python --features python
```

Preserve the existing default Python, CLI, MCP, client, Rust parity, fixture, capacity, cloud and database exclusions.

Keep Rust `testing`, Python `testing`, benchmark and other explicitly nonproduction families separate from production checks.

Validate the actual direct graph against P §5.3. Keep the independent transitive checks.

### 12.2 Tenant scanner

Modify `scripts/check_tenant_isolation.py`.

Extend `SQL_CAPABILITY_DIRS` to include:

```text
crates/wyrd/wyrd-server-http/src/
```

The current `rust_files` uses `rglob("*.rs")`. Adding an individual filename to that directory tuple would silently miss it.

Reuse `check_sql_capability_signatures` and `RAW_POOL_PATTERN`. Retain the existing `production_source` handling and comment stripping.

Keep the sole general server-pool composition exception at `wyrd-server-foundation/src/postgres.rs`.

Preserve the strict Auth, Platform authentication, boot and Outbox checks.

### 12.3 Negative controls

Run the existing checks.

```bash
mise run check:deps
mise run check:tenant-isolation
mise run check:workspace-hack
```

Exercise prohibited graph mutations in disposable source copies. Restore exact input bytes after each control.

| Mutation | Required result |
|---|---|
| Direct MCP normal dependency on Outbox | Direct-edge rejection naming both owners |
| Existing MCP dependency through a permitted owner | Remains accepted |
| Rust SDK production dependency on an extracted server owner | Production exclusion rejects it |
| TypeScript SDK production dependency on an extracted server owner | Production exclusion rejects it |
| Python `python`-only dependency on an extracted server owner | Production exclusion rejects the actual Python family |
| HTTP extractor production field or argument containing `PgPool` | Strict capability rejection |
| HTTP extractor production `.app_pool()` or `.vala_pool()` | Strict capability rejection |
| Equivalent forbidden raw-pool control in Auth | Remains rejected |
| Existing Foundation composition owner | Remains accepted |

Use the real checker functions and real resolved graph for dependency mutations. Update the disposable lockfile through Cargo as needed so a stale-lock error cannot count as successful detection.

For scanner mutations, execute the existing scanner against the altered production source. The rejection must come from the strict capability rule without requiring tenant SQL text.

## 13. Restore storage-emulator selection

**Finding:** FIND-BUILD-08  
**Authority:** P S07, S09, §§12.2, 14.

### 13.1 CI routing

In `.github/scripts/select-ci.py`, extend the existing `STORAGE` expression to recognize the exact relocated journey path in addition to its existing inputs.

```text
crates/wyrd/wyrd-testing/tests/server_registry/storage_e2e.rs
```

Reuse `sel.flag("storage", ...)` and the existing `test:storage:matrix` job routing.

Do not classify every `wyrd-testing` change as a storage change.

Extend `.github/scripts/tests/test-detect-changes.sh` using its existing `check_selection` helper.

The isolated relocated path must produce:

```text
full_gate=false
storage=true
ci_lanes~test:storage:matrix
```

Retain the existing server, client-storage, Bifrost-only, mixed-change and embedded-SPA controls.

### 13.2 Local selection

In `mise.toml`, update `test:storage:e2e:inner`.

Add the exact case to the local storage group.

```text
storage_e2e::exhausted_object_capacity_refuses_new_storage_and_finishes_accepted_uploads
```

Keep the explicit `wyrd-testing`, `--features storage-emulator`, `--test server_registry` and serial provider execution.

Preserve the original provider environment values and multipart thresholds.

Require the following distribution.

| Provider | Selected cases |
|---|---:|
| Local | 4 |
| RustFS S3 | 1 |
| GCS emulator | 3 |
| Azurite | 2 |
| Total | 10 |

Preserve the separate StorageHandle CRUD target and all four configured backends.

### 13.3 Execution

```bash
mise run check:ci-selection
mise run test:storage:handle:emulators
mise run test:storage:matrix
```

Run with functioning Docker services and repository PostgreSQL. Keep the shared server worker and SPA prerequisites available.

The capacity case must prove that exhausted capacity refuses new work while accepted uploads finish.

Record the ten HTTP cases and four handle cases individually.

A compile-only cloud workflow does not establish execution. Preserve existing authorized real-cloud CI behavior without expanding its credential requirements.

## 14. Repair active acceptance commands and proposed tasks

**Finding:** FIND-BUILD-09  
**Authority:** P S09, §§12–14 and `HANDOFF.md`.

### 14.1 Canonical command mapping

Modify `A` and the proposed TASK-004–011 references that consume the displaced paths.

Preserve historical commands and results as historical evidence. Supply current executable equivalents for every active reference.

Use this target mapping.

| Key | Cargo selection |
|---|---|
| T | `-p wyrd-testing --test server_transport` |
| P | `-p wyrd-testing --test server_platform` |
| R | `-p wyrd-testing --test server_registry` |
| V | `-p wyrd-testing --test server_verification` |
| G | `-p wyrd-server-gateway --lib` |
| S | `-p wyrd-testing --test scribe -P journey` |
| H | `-p wyrd-testing --test server -P journey` |

The letters in this table identify target selections. The acceptance suite named R remains the existing suite.

For each frozen acceptance line below, preserve the existing `test(=...)` case literal. Strip only the removed `components::gateway::` prefix from Gateway cases.

| Suite | Target | Reviewed A lines | Count |
|---|---|---|---:|
| E | T | 145–146 | 2 |
| E | P | 147–149, 152–154 | 6 |
| E | R | 150–151, 155–159 | 7 |
| E | V | 160–161 | 2 |
| S | S | 162–163 | 2 |
| X | T | 193–194, 199 | 3 |
| X | P | 195–198, 220–228 | 13 |
| X | R | 200–202, 205–208, 217–219, 229–230 | 12 |
| X | V | 203–204, 209–216 | 10 |
| X | S | 231–237 | 7 |
| Y | G | 239–242 | 4 |
| Y | P | 243, 245–246 | 3 |
| Y | R | 244 | 1 |
| Y | S | 247–248 | 2 |
| R | P | 265–268, 277–280, 282, 284 | 10 |
| R | T | 269–270 | 2 |
| R | R | 271–273, 275, 281, 283 | 6 |
| R | V | 274, 276 | 2 |
| R | H | 285 | 1 |
| R | G | 286–290 | 5 |
| R | S | 291–296 | 6 |

The resulting current inventories are E 17, S 2, X 45, Y 10 and R 32.

Write the actual regrouped executable commands into the acceptance map. This table identifies their exact source literals and destinations. Do not leave line-number instructions as the active command map.

Use `--no-tests=fail`, `--no-fail-fast`, `--run-ignored=all` where the selection includes ignored cases and `--test-threads=1` for the serial controls.

Run independent groups even when an earlier group fails. Preserve a nonzero final status.

Compare executed names against the intended set. A nonempty OR expression alone cannot establish coverage.

### 14.2 Correct E and the dashboard omissions

The two dashboard cases belong to Registry.

```bash
mise run dev:journey -- server_registry \
  'test(=pg_analytics::dashboard_panels_run_independently_as_the_viewer)'

mise run dev:journey -- server_registry \
  'test(=pg_analytics::dashboard_pins_cost_constant_statements_whatever_the_panel_count)'
```

All 17 E cases must run against their assigned binary.

The two Scribe cases remain separately selected.

### 14.3 Correct the remaining direct references

At A:54, replace delegation to the obsolete TASK-001 command with the current identity lifecycle and actual platform cases.

```bash
mise run test:identity:journey
```

Confirm execution of:

```text
identity_e2e::console_grant_and_refresh_workspace
identity_e2e::tenant_callback_refusal_journey
identity_e2e::tenant_human_login_journey
identity_e2e::revoking_a_human_kills_the_session_refresh_authority
```

At A:62, use the retained deep-link control and the current Board launcher.

```bash
mise run dev:journey -- server_transport \
  'test(=pg_router_smoke::console_deep_link)'

WYRD_UI_BOARD_FILTER='^Workspace shell keeps' mise run test:board:ui
```

Do not use the focused Board filter for final active-suite evidence.

At A:335 and A:509, retain the direct Usage and Experiment proofs in `server_platform`.

```bash
mise run build:server

WYRD_REQUIRE_SPA=1 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -euo pipefail
mise run db:migrate:all:inner
failed=0

for case_name in \
  identity_ui_e2e::usage_ui_journey \
  pg_experiment_ui_e2e::experiment_ui_journey
do
  cargo nextest run --locked -p wyrd-testing \
    --test server_platform --run-ignored=all \
    --no-tests=fail --test-threads=1 \
    -E "test(=${case_name})" || failed=1
done

exit "$failed"
'
```

These remain direct server proofs until the owning browser tasks restore their browser assertions. The presence of an integration environment variable does not establish Chromium execution.

At A:350, use:

```text
wyrd-server-gateway --lib
pg_administration_tests::gateway_views_and_section_writes_cost_fixed_statements
pg_invocation_tests::gateway_invocation_authorizes_each_model_and_accounts_attempts

wyrd-testing --test server_platform
pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals
```

Retain the 51-model paging assertion.

### 14.4 Proposed task references

Update these files under `changes/active/platform-console/tasks/`.

| File | Required correction |
|---|---|
| `TASK-004-investigation.md` | Replace Verification `src/http` references with `src/control/{routes.rs,service.rs}` and `src/control/service/{inspection,evidence,approvals,feedback}.rs` |
| `TASK-005-declaration-cutover.md` | Reference Registry `pg_card_declaration_route::{console_schedule_belongs_to_binding,console_retired_declarations,console_supported_declarations}` and Verification `pg_operator_delivery::next_attempt_on_another_replica_uses_the_rotated_credential` |
| `TASK-006-registry-experiments.md` | Retain Registry and experiment ownership, point direct Experiment proof to `server_platform` and keep the separate browser transfer |
| `TASK-007-verification-workflows.md` | Use Verification `src/{github_pull_requests,github_delivery}.rs` and Testing `src/github.rs::GithubAppMock` |
| `TASK-008-administration-gateway.md` | Use Gateway `pg_invocation_tests::console_ordinary_capture_saturation` and the corrected Gateway command mapping |
| `TASK-009-usage-capacity.md` | Use Outbox `src/usage.rs::ScribeUsageEmitter`, Analytics `src/usage/{service,routes}.rs`, the current Scribe selectors and Platform `pg_principal_roles::console_overview_owner_costs` |
| `TASK-010-hosted-lifecycle.md` | Retain verified hosted owner paths and replace any displaced active suite reference |
| `TASK-011-onboarding-release.md` | Preserve current release ownership and replace any displaced active suite reference |

Preserve separate Scribe controls for `staged_summaries_survive_restart_and_an_ambiguous_publication_once` and `console_ambiguous_publication`.

Do not implement the behavior assigned to those proposed tasks. Historical expected failures for future work must remain explicitly distinguishable from missing test selection and extraction regressions.

## 15. Repair changed-item documentation

**Finding:** FIND-BUILD-10  
**Authority:** `AGENTS.md` Rust documentation requirements and `agent_docs/rust.md`.

Correct the following documented gaps.

| File and symbol | Required documentation |
|---|---|
| `Outbox/records.rs::AckCallback` | Attach only the one-shot callback description to the alias |
| `Outbox/records.rs::QueuedHandoff` | Restore the existing producer reservation, acknowledgement and terminal-loss documentation to the struct |
| `Registry/cards/reconciler.rs::run_once` | Document operator claim failure and the boundary between propagated claim errors and handled per-claim failures |
| `Registry/cards/service.rs::record_reconciliation_failure` | Document tenant connection, Card UID parsing, durable write and commit errors |
| `Registry/cards/service.rs::reschedule_reconciliation_claim` | Document tenant connection, Card UID parsing, retry persistence and commit errors |
| `Registry/storage/routes.rs::extract_idempotency_key` | Document optional absence, invalid UTF-8 and invalid supplied key rejection |
| `Testing/src/server.rs::built_wyrd_server_bin` | Separate executable lookup intent and missing-binary panic contract |
| `Testing/src/server.rs::reserve_loopback_addr` | Restore the complete port-reservation description and original bind, claim-directory and lookup failure contract |
| `Platform/state.rs::test_support::build_owners` | Document shared fixture ownership and the default Gateway construction invariant |
| `Platform/state.rs::test_support::record_scribe` | Document exclusive owner extraction, unique Bifrost mutation and restored Gateway linkage |
| `Platform/state.rs::test_support::attach_recording_scribe` | Document returned recorder and inherited exclusive-state preconditions |

Inspect all newly introduced or materially changed Rust items in R1 and the extraction, including new fixture entry points, moved constructors, state getters, error conversions and guarded support methods.

Supply intent, invariants, `# Errors` and `# Panics` where applicable.

Do not widen visibility to solve documentation failures. Do not add lint suppressions.

## 16. Correct lineage, ownership evidence and handoff

**Finding:** FIND-BUILD-11  
**Authority:** P S00, §§5.4, 10.3, 13, 14.

Update E. Preserve the original historical measurements with their provenance.

### 16.1 Lineage

| Revision | Identity |
|---|---|
| A, console parent | `f9eac4dfec681a92c44c141a2ddaf6ea19a9e577` |
| Incoming Vortex parent | `4eb345e781d51cf0c6b5f3f1aa1940d62846309e` |
| B, integrated merge | `41608b63edce3d16e15c2d9af1854b997f6e233a` |
| Accepted pre-extraction HEAD | `e427f487912fec5125877587f2aa3bda987eb900` |
| Reviewed C input | `751f9a40a71d553948a3c72d12da53613f00b0282baaea4a954a2f3c2a70cf7e` |
| Corrected C | Record the actual tested R1 fingerprint |

Verify:

```bash
mise exec -- git show -s --format='%H %P' \
  41608b63edce3d16e15c2d9af1854b997f6e233a

mise exec -- git merge-base --is-ancestor \
  f9eac4dfec681a92c44c141a2ddaf6ea19a9e577 HEAD

mise exec -- git merge-base --is-ancestor \
  4eb345e781d51cf0c6b5f3f1aa1940d62846309e HEAD

mise exec -- git merge-base --is-ancestor \
  41608b63edce3d16e15c2d9af1854b997f6e233a HEAD
```

Link the existing accepted records.

```text
review/vortex-merge-05/verdict.md
review/phase0-04/verdict.md
review/task-003b-06/verdict.md
```

Verify the exact local Git sources from the lockfile without repinning.

| Local repository under `/home/thorrester/Documents/GitHub/` | Revision |
|---|---|
| `arrow-rs` | `f45d930c50c2513d5a2245cea46b826230536240` |
| `datafusion` | `95ef4d64504438dd8544b81df2b266b5d9ed9825` |
| `datafusion-distributed` | `7f0aa22cb7904c08c263ec1e7a146f112609db73` |
| `iceberg-compaction` | `be6db90f44f0f9488c7f987815cf40ee560a4686` |
| `iceberg-rust` | `9850dfd7161fb7f654ad6ef02625142775ad5189` |
| `vortex` | `1f7280e2c1b0e5fd02dfb0f78c94720917d66bfa` |

```bash
mise exec -- bash -c '
set -euo pipefail
while read -r repo revision
do
  git -C "/home/thorrester/Documents/GitHub/$repo" \
    cat-file -e "${revision}^{commit}"
done <<EOF
arrow-rs f45d930c50c2513d5a2245cea46b826230536240
datafusion 95ef4d64504438dd8544b81df2b266b5d9ed9825
datafusion-distributed 7f0aa22cb7904c08c263ec1e7a146f112609db73
iceberg-compaction be6db90f44f0f9488c7f987815cf40ee560a4686
iceberg-rust 9850dfd7161fb7f654ad6ef02625142775ad5189
vortex 1f7280e2c1b0e5fd02dfb0f78c94720917d66bfa
EOF
cargo metadata --locked --format-version 1 >/dev/null
'
```

Attach the accepted cold-resolution record or an equivalent fresh-environment resolution of these exact sources. Do not clean the active development target to reconstruct historical timing.

### 16.2 Owner evidence

Correct E's claims concerning root state cloning, authentication copying, forwarding exports and query ownership.

For every P §5.4 crossing, record:

- Original caller and symbol.
- Current owning package and symbol.
- Concrete handles supplied at composition.
- Route, worker or test-support consumer.
- Feature conditions.
- Proving journey and executed result.

Cover boot settings, workers, OTLP ingress, staged records, peer audit, admission, budget observation, built-ins, query framing, scheduled execution, credential grants, browser sessions, policy, operator secrets, GitHub connections, File authorization, preview, Cards, inventory, tracking, GitHub delivery, hosted tools, MCP and health.

Distinguish manifest declarations from actual resolved features. `wyrd-server-mcp` declares default `wyrd-spec` but resolves server schemas through Registry and its other server consumers.

Recompute root Rust source lines. Preserve the below-25,000-line requirement and document the existing Platform size exception accurately.

### 16.3 TASK-004 handoff trace

Record the real existing journey in execution order.

1. Testing `tests/server_platform/identity_ui_e2e.rs::board_ui_journey` and `seed_account_tenant` provision the viewer across the two workspaces.
2. The existing browser support `tests/support/browser.ts::submitPasswordLogin` submits the real password form.
3. The existing TASK-002 authorization and session owners resolve current grants.
4. `spa/lib/session.ts::SessionController` owns the selected session. Retain the existing shared request and Query lifecycle.
5. Verification `pg_verification_routes::direct_execution_judges_inline_without_enqueueing` and `details_preserve_retained_execution_evidence` demonstrate the editor, exact execution identities, retained evidence and readback.
6. The existing browser-session transfer fixture supplies Bifrost-seeded data and refusal controls.
7. `pg_principal_roles::console_transport_controls` supplies actual Oracle submission and cold/warm catalog observations.
8. `tests/support/recorder.ts::SpaRequestRecorder` measures browser traffic through `all`, `byCategory`, `count` and `waves`.

Keep browser traffic measurement separate from server-side statement and Oracle submission measurement.

Preserve the open responsibilities at A:406–408.

- Real password login returns to the populated Verify deep link and renders `alpha-prompt`.
- One selected-session read and three distinct concurrent tenant searches return the independently known 50 ordered identities and links.
- An exact bound WHERE selects one independently known execution and opens the corresponding URL and rendered identity.

These are TASK-004 implementation and browser-proof obligations. R1 verifies ownership and handoff inputs only.

## 17. Prove build isolation and migration completeness

**Finding:** FIND-BUILD-12  
**Authority:** P §§1.2, 5.3–5.4, S07–S25, §10.

### 17.1 Evidence format

Capture the selected Cargo artifacts and actual execution results outside the source tree or under the existing ignored build-artifact location. Link the evidence from E.

For every applicable build, retain:

```text
corrected source fingerprint
host and target
rustc and Cargo versions
locked package identity
selected package
selected target and target kind
profile
enabled features
compiler-artifact fresh flag
rebuilt units
reused units
actual test selection and pass/fail counts
```

Use Cargo's compiler-artifact JSON from the exact test selection.

```bash
mise exec -- cargo test --locked -p wyrd-storage \
  --lib --no-run --message-format=json

mise exec -- cargo test --locked -p wyrd-storage \
  --features emulator --test integration \
  --no-run --message-format=json

mise exec -- cargo test --locked -p wyrd-client \
  --lib --no-run --message-format=json
```

Retain the raw output. For an existing captured JSON-lines file, the relevant projection is:

```bash
mise exec -- jq -c '
  select(.reason == "compiler-artifact") |
  {
    package_id,
    target: .target.name,
    kind: .target.kind,
    profile,
    features,
    fresh,
    executable
  }
' "$ARTIFACT_LOG"
```

`ARTIFACT_LOG` must identify the retained output of the command being inspected.

A fresh artifact counts as selected. An omitted or truncated artifact stream cannot establish isolation.

### 17.2 S07 and S08

Both Storage test builds must exclude the full testing harness, capacity driver, root server and every extracted server package.

The client library must additionally exclude the Bifrost engine packages, server-side testing harness and server-only tonic development surface.

```bash
mise run dev:test -- wyrd-storage 'all()'
mise run dev:test -- wyrd-client 'all()'
mise run test:storage:handle:emulators
mise run test:bifrost:journey:server
```

Confirm all four StorageHandle CRUD cases, the preserved client TLS and capacity tests and all three moved observation cases:

```text
observe_ingest::observations_store_the_client_emit_time
observe_ingest::drift_burst_survives_a_byte_budget_override
observe_ingest::sustained_hundred_feature_drift_lands_exactly_once_with_flat_client_bytes
```

Retain private startup, mismatch, reorder, extra-field, retyping, nullability, retry and shutdown controls in the client.

### 17.3 S09 baseline and final inventory

Use the preserved baseline or existing valid baseline artifacts.

On an isolated checkout of the original HEAD, select:

```bash
mise run build:server

mise exec -- cargo test --locked -p wyrd-server \
  --test integration --no-run --message-format=json

mise exec -- cargo test --locked -p wyrd-server \
  --features test-support --test integration \
  --no-run --message-format=json

mise exec -- cargo test --locked -p wyrd-server \
  --features test-support,storage-emulator --test integration \
  --no-run --message-format=json
```

On corrected C:

```bash
mise run build:server

mise exec -- bash -c '
set -euo pipefail
for target in server_transport server_platform server_verification server_registry
do
  cargo test --locked -p wyrd-testing --test "$target" \
    --no-run --message-format=json
done
'

mise exec -- cargo test --locked -p wyrd-testing \
  --features storage-emulator --test server_registry \
  --no-run --message-format=json
```

Take each test executable from the corresponding `compiler-artifact.executable` record. Enumerate its ordinary and ignored libtest declarations.

```bash
mise exec -- "$TEST_EXECUTABLE" --list --format terse
mise exec -- "$TEST_EXECUTABLE" --ignored --list --format terse
```

Compare qualified case names by originating feature family. Account for ordinary and test-support overlap without double-counting. Keep emulator-only additions separate.

The reviewed static inventory is:

| Destination | Original server declarations | S08 additions | Total |
|---|---:|---:|---:|
| `server_transport` | 133 | 14 | 147 |
| `server_platform` | 212 | 0 | 212 |
| `server_verification` | 214 | 0 | 214 |
| `server_registry` | 173 | 0 | 173 |
| Total | 732 | 14 | 746 |

These are source-declaration counts across configurations. Record the actual selected counts for each configuration independently.

The original 45 ignored server declarations and seven additional ignored declarations transferred from other coverage must remain accounted for.

Execute the four ordinary target families with the real repository lifecycle.

```bash
mise run test:wyrd
```

Use the explicit configured-origin selection through its owning ingress/Bifrost lane. Execute ignored subsets through their existing provider, startup, browser, gateway and Bifrost owners. Do not run ignored child-process entry points independently of their controlling parent.

Retain the ordinary and explicit benchmark-feature control-route assertion.

```bash
mise run dev:journey -- server_platform \
  'test(=platform_admin_e2e::the_benchmark_control_exists_only_in_a_bench_build)'

mise run test:bench:journeys
```

The latter is the existing feature-specific functional journey lane. Do not invoke benchmark sweeps or performance experiments.

### 17.4 Exact OpenAPI isolation

On the original HEAD or through an equivalent retained baseline record:

```bash
mise run build:server

WYRD_REQUIRE_SPA=1 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -euo pipefail
mise run db:migrate:all:inner
cargo nextest run --locked -p wyrd-server \
  --test integration --no-tests=fail \
  -E "test(=pg_openapi_contract::the_served_document_describes_the_composed_surface)"
'
```

On corrected C:

```bash
mise run dev:journey -- server_transport \
  'test(=pg_openapi_contract::the_served_document_describes_the_composed_surface)'
```

Capture the corrected single-target artifact graph separately.

```bash
mise exec -- cargo test --locked -p wyrd-testing \
  --test server_transport --no-run --message-format=json
```

Require exactly one executed passing case in both runs against the served document.

The focused corrected selection must exclude `server_platform`, `server_registry` and `server_verification` test executables, even if their artifacts are already cached.

A matching test-name count alone is insufficient.

### 17.5 S10–S21 owner isolation

For each of the thirteen extracted owners:

```bash
mise exec -- bash -c '
set -euo pipefail
for owner in \
  foundation otlp-codec outbox bifrost auth http github \
  registry analytics gateway verification platform mcp
do
  package="wyrd-server-${owner}"
  cargo tree --locked -p "$package" -e normal --depth 1 --prefix none
  cargo tree --locked -p "$package" -e normal --prefix none
  cargo test --locked -p "$package" --lib \
    --no-run --message-format=json
done
'
```

Capture each command's complete output separately.

Execute focused owner checks and lints.

```bash
mise exec -- bash -c '
set -euo pipefail
for owner in \
  foundation otlp-codec outbox bifrost auth http github \
  registry analytics gateway verification platform mcp
do
  package="wyrd-server-${owner}"
  mise run dev:check -- "$package"
  mise run dev:lint -- "$package"
done
'
```

Execute actual owner library cases under repository PostgreSQL where selected cases require it.

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -euo pipefail
mise run db:migrate:all:inner
failed=0
for owner in \
  foundation otlp-codec outbox bifrost auth http github \
  registry analytics gateway verification platform mcp
do
  mise run dev:test -- "wyrd-server-${owner}" "all()" || failed=1
done
exit "$failed"
'
```

Require nonempty selections and inspect actual selected units.

No focused owner may build the composition root, complete harness, unrelated journey target or a forbidden server-tier consumer. Apply Codec's stronger exclusions independently.

### 17.6 S22–S25 feature and unit accounting

Inspect each production family separately to avoid accidental feature unification across unrelated top-level selections.

```bash
mise exec -- bash -c '
set -euo pipefail
for package in \
  wyrd-client wyrd-cli wyrd-mcp wyrd-ai wyrd-sdk-ts \
  wyrd-server-foundation wyrd-server-outbox \
  wyrd-server-bifrost wyrd-server-auth wyrd-server-http \
  wyrd-server-registry wyrd-server-analytics wyrd-server-gateway \
  wyrd-server-verification wyrd-server-platform wyrd-server-mcp \
  wyrd-server wyrd-testing
do
  cargo tree --locked -p "$package" \
    -e normal,build,features --prefix none
done
cargo tree --locked -p wyrd-sdk-python --features python \
  -e normal,build,features --prefix none
cargo tree --locked -p wyrd-server --features cloud \
  -e normal,build,features --prefix none
cargo tree --locked --workspace -e normal,build -d --prefix none
'
```

Verify:

- Ordinary client, CLI, public MCP and SDK builds do not acquire server schema features or server packages.
- Python's production `python` family remains separate from testing and benchmark features.
- Server MCP's actual resolved schema features are accurately recorded.
- Root production and cloud builds exclude test-support and benchmark controls.
- Ordinary harnesses share the intended test-support graph.
- The explicit Codec fixture feature does not enter shipped builds.
- Ordinary Python builds do not contaminate shared Rust flags.
- TypeScript builds do not create a duplicate host graph.
- S23 contract consumers remain accounted for.
- S24 identifier grammar and the distinct prompt-parameter length behavior remain intact.

```bash
mise run codegen:check
mise run check:workspace-hack
mise run check:deps
```

For S25 compare actual compiler artifacts using package identity, target, target kind, profile, enabled features and host/target context.

Distinguish intentional build-script, proc-macro, binding, test and release families from accidental repeated compilation.

Explain each remaining material duplicate. Use the same evidence source to demonstrate correction of any newly discovered unwanted duplicate.

Do not introduce speculative macro or package refactoring.

### 17.7 §10.2 integrated warm edits

R1 changes the measured dependency graph and request-state ownership. Repeat both integrated warm-edit checks on an isolated copy of corrected C.

Use the same toolchain, target directory, SPA inputs, features and profile throughout.

```bash
CARGO_TERM_VERBOSE=true mise run build:server
```

Capture the complete verbose output, including reused units.

The two edits are private, behavior-preserving changes.

**First edit**

```text
crates/wyrd/wyrd-server-registry/src/cards/routes.rs
list_cards_http
```

Bind the existing result of `card_query(query)?` to a local before invoking `list_cards_for`. Preserve evaluation order, errors, arguments and return type.

**Second edit**

```text
crates/wyrd/wyrd-server-platform/src/platform/routes.rs
list_tenants
```

Bind the existing `directory(&state)?` result to a local before invoking `.list(...)`. Preserve authorization, query conversion, limit validation, errors and return type.

For each edit:

1. Save the exact original bytes and SHA-256 outside the tracked tree.
2. Install restoration handling for normal completion, error and interruption before changing the file.
3. Apply only the specified body edit.
4. Run the same verbose `mise run build:server`.
5. Restore the original bytes and verify their SHA-256.
6. Rebuild the unchanged tree before beginning another edit.
7. Verify final source integrity and the corrected candidate fingerprint.

Run these actual build invocations in order.

```bash
CARGO_TERM_VERBOSE=true mise run build:server
# Registry body edit
CARGO_TERM_VERBOSE=true mise run build:server
# Restore Registry exactly
CARGO_TERM_VERBOSE=true mise run build:server
# Platform body edit
CARGO_TERM_VERBOSE=true mise run build:server
# Restore Platform exactly
CARGO_TERM_VERBOSE=true mise run build:server
```

Required observations:

| Edit | Must rebuild | Must stay fresh | Permitted downstream |
|---|---|---|---|
| Registry | Registry | Gateway, Analytics, GitHub, Auth, Bifrost, Outbox | Verification, MCP, Root |
| Platform | Platform | Registry, Gateway, Verification, Analytics, GitHub, Auth, Bifrost, Outbox | MCP, Root |

The current actual Platform graph excludes Registry. Preserve that stronger isolation.

Account for every server owner and every other dirty package. Trace unexpected invalidation to its dependency, feature or build-script input and correct the responsible cause.

Preserve the previous 24.34 s and 20.81 s observations as historical measurements. Record new measured durations without deriving a speedup claim or introducing a timing threshold.

## 18. Prove runtime correctness

**Finding:** FIND-BUILD-13  
**Authority:** P §§5.4–5.6, S10–S21, §11, §14.

### 18.1 Common execution requirements

Run the real server with the matching worker, embedded SPA, repository PostgreSQL, required providers and existing service fixtures.

Use `WYRD_LOG=info` with the relevant crate debug filter when diagnosing failures. Preserve the trace before changing the implementation.

The following runner defines the exact execution mechanism for the named `wyrd-testing` cases below, including ignored cases. Use one shell invocation with the required case arguments, retaining all individual results.

```bash
mise run build:server

WYRD_REQUIRE_SPA=1 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -euo pipefail
mise run db:migrate:all:inner
failed=0

run_journey_case() {
  local target="$1"
  local case_name="$2"
  cargo nextest run --locked -p wyrd-testing \
    --test "$target" --run-ignored=all \
    --no-tests=fail --no-fail-fast --test-threads=1 \
    -E "test(=${case_name})" || failed=1
}

run_journey_case server_verification pg_verification_routes::direct_execution_judges_inline_without_enqueueing
run_journey_case server_platform pg_principal_roles::console_transport_controls
run_journey_case server_verification pg_verification_routes::scoped_callers_finish_while_recording_is_held
run_journey_case server_verification pg_verification_routes::status_reads_audit_their_decisions
run_journey_case server_verification pg_verification_routes::details_preserve_retained_execution_evidence
run_journey_case server_verification pg_verification_routes::file_upload_authority_and_validation_are_preserved
run_journey_case server_verification pg_verification_routes::input_file_downloads_enforce_parent_authority_and_return_exact_bytes
run_journey_case server_verification pg_verification_routes::verification_state_is_tenant_isolated
run_journey_case server_verification pg_verification_runtime::queued_origins_require_their_own_input_ack
run_journey_case server_verification pg_verification_runtime::crashed_runner_restarts_and_reclaims_without_duplicates
run_journey_case server_verification pg_verification_runtime::terminal_failures_use_one_acknowledged_settlement
run_journey_case server_verification pg_verification_runtime::result_redelivery_is_idempotent_after_restart
run_journey_case server_verification pg_verification_runtime::shutdown_stops_claims_drains_bounded_and_restart_recovers_identity
run_journey_case server_verification pg_durable_verifier_work::batched_checkpoints_recover_exactly_the_accepted_batch
run_journey_case server_verification pg_durable_verifier_work::cancelled_work_keeps_checkpoints_and_fences_stale_writes
run_journey_case server_verification pg_hosted_artifacts::evidence_metadata_is_resolved_once
run_journey_case server_verification pg_hosted_artifacts::artifact_reads_refuse_before_use
run_journey_case server_platform pg_browser_sessions::console_account_read_budget_and_zero_bifrost
run_journey_case server_platform pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals
run_journey_case server_platform pg_browser_sessions::browser_session_authority_is_tenant_bound_and_revocable
run_journey_case server_platform pg_principal_roles::authority_cache_pg_supersession_and_outage_fail_closed
run_journey_case server_platform pg_principal_roles::console_restricted_bifrost_bearer
run_journey_case server_registry pg_card_declaration_route::card_reads_use_the_inventory_and_its_reads_are_scoped
run_journey_case server_registry pg_experiment_tracking::a_failed_or_degraded_query_answers_nothing_complete
run_journey_case server_transport pg_grpc_ingest_smoke::embedded_ingest_resolves_catalog_and_durably_acknowledges_arrow
run_journey_case server_transport pg_grpc_ingest_smoke::critical_pressure_refuses_public_appends_until_it_recovers
run_journey_case server_transport pg_grpc_ingest_smoke::exhausted_ingress_budget_refuses_public_appends_at_the_gate
run_journey_case server_transport pg_grpc_ingest_smoke::system_read_authority_reads_only_the_named_table
run_journey_case server_transport pg_bifrost_bulk_load_journeys::bulk_load_rbac_cross_tenant_isolation_and_reserved_builtin_refusal
run_journey_case server_transport pg_router_smoke::forge_worker_readiness_gates_on_recovery
run_journey_case server_transport pg_router_smoke::worker_recovery_failure_never_publishes_ready
run_journey_case server_transport pg_router_smoke::public_stream_disconnect_releases_its_query
run_journey_case server_registry pg_github_pull_requests::pull_request_lifecycle_admits_supersedes_and_ends_through_the_webhook
run_journey_case server_registry pg_github_pull_requests::interrupted_handoff_completes_the_same_fanout_after_restart
run_journey_case server_registry pg_github_pull_requests::close_fences_running_work_and_failed_reads_stay_retryable
run_journey_case server_registry pg_github_pull_requests::uninstalling_the_app_cancels_unfinished_pull_request_work
run_journey_case server_registry pg_github_pull_requests::deliveries_admit_only_into_the_connected_tenant
run_journey_case server_registry pg_github_pull_requests::delivery_recovery_yields_to_shutdown_mid_scan
run_journey_case server_registry pg_github_delivery::a_code_review_report_becomes_one_check_and_one_comment_review
run_journey_case server_registry pg_github_delivery::a_lost_answer_is_found_again_and_a_cooldown_is_waited_out
run_journey_case server_registry pg_github_delivery::a_restart_before_the_outcome_finds_what_already_landed
run_journey_case server_registry pg_github_delivery::a_new_head_during_delivery_skips_every_later_write

exit "$failed"
'
```

Use the existing `journey` profile for the dedicated Bifrost server target.

```bash
WYRD_REQUIRE_SPA=1 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -euo pipefail
mise run db:migrate:all:inner
failed=0
for case_name in \
  query::tenant_scoped_roles_reach_only_their_granted_bifrost_tables \
  query::generated_grpc_and_scheduled_queries_share_audit_terminal_and_cleanup \
  query::consumer_cancellation_requires_owner_terminal \
  query::oracle_only_pod_retains_audit_staged_before_its_drain \
  query_lifecycle::grpc_lifecycle_controls_are_tenant_scoped_and_audited \
  query_lifecycle::denied_describe_is_audited_before_admission \
  platform_telemetry::tenant_work_reads_back_as_a_safe_platform_trace \
  owner_inspection::dedicated_forge_worker_shutdown_drains_its_claim_before_storage_settles \
  owner_inspection::router_only_shutdown_settles_bifrost_before_fixture_release \
  verification_runtime::shared_shutdown_drains_producers_workers_and_acknowledgements \
  verification_runtime::queued_origins_share_ack_gated_admission \
  verification_runtime::listener_loss_disables_cache_before_reconnect
do
  cargo nextest run --locked -p wyrd-testing --test server \
    -P journey --run-ignored=all --no-tests=fail \
    --no-fail-fast --test-threads=1 \
    -E "test(=${case_name})" || failed=1
done
exit "$failed"
'
```

If a named case also executes through a mandatory owning lane, retain its actual executed record and avoid unnecessary repeated execution when the candidate and prerequisites are identical.

### 18.2 Warm-path controls

Inspect the actual assertions in:

```text
Testing/tests/server_verification/pg_verification_routes.rs:1878–1956
Testing/tests/server_platform/pg_principal_roles.rs:3563–3647
```

Require each probe to establish both a useful successful answer and sensitivity to prohibited work.

| Probe | Required positive control | Required warm observation |
|---|---|---|
| Direct verification | Same statement recorder observes an actual PostgreSQL lookup | Successful inline judgment, zero PostgreSQL statements, no enqueue |
| Oracle read | Same recorder observes the real `oracle_read_table_cut` lookup and actual query submission | Successful read, zero catalog statements and expected submission count |
| Account | Real authenticated account operations at the existing sizes | Existing fixed statement budgets and zero Bifrost traffic |
| File and Artifact metadata | Actual authorized object resolution and useful content | Existing once-per-execution reuse |
| Deferred recording | Hold real recording progress | Useful response remains available before release |

Preserve the measured operation boundary. Do not exclude actual production statements merely because they make the counter nonzero.

Retain the existing `StatementCapture` and EXPLAIN assertions at their established read owners. No R1 correction authorizes new reads or increased statement budgets.

### 18.3 Gateway, identity and provider controls

Run the owning lanes.

```bash
mise run test:gateway:gate
mise run test:identity:journey
mise run test:ingress:journey
mise run test:operators:integration
mise run test:server:peer
```

Require actual execution of the corresponding cases, including:

```text
compatible::openai_compatible_streams_terminate_and_survive_a_capture_outage
native::gateway_api_key_exchange_is_scoped_cached_and_revocable
resilience::a_retryable_refusal_fails_over_and_a_limit_refuses_before_dispatch
resilience::gateway_budgets_fall_back_and_report_per_target
resilience::gateway_cached_governance_answers_before_background_accounting
resilience::a_cancelled_call_is_still_settled_and_the_server_keeps_serving
resilience::gateway_capacity_paces_streams_isolates_tenants_and_recovers
identity_e2e::a_withdrawn_oidc_group_invalidates_the_roles_it_granted
identity_e2e::tenant_connection_session_cutoff_journey
identity_e2e::same_issuer_two_tenant_isolation_keycloak
pg_router_smoke::gateway_stream_disconnect_releases_its_query
```

Use the existing Gateway provider environment, Vault fixture, Caddy ingress, Keycloak, Dex and repository-managed dependencies supplied by those lanes.

Verify actual provider calls, denied no-dispatch observations, streaming termination, quota settlement, capture-loss accounting, credential invalidation and tenant separation.

Preserve authorized release-only live operator checks separately. Do not send external notifications as a consequence of this remediation task.

### 18.4 Browser controls

Run with no focused Board filter.

```bash
mise run ui:check
mise run test:board:ui
mise run test:identity:ui
```

Require:

- The actual embedded Rust SPA and matching server worker.
- Both seeded workspaces.
- The complete active Board Chromium selection.
- The production, onboarding and usage fixtures in their current approved form.
- The separate `WYRD_UI_BOARD_SUITE=providers` browser selection.
- Real provider interaction and existing request-recorder assertions.
- No temporary pre-003B exceptions.

Preserve the distinction between active browser assertions and direct Rust transfers.

### 18.5 Written wait audit

Update E with every added or moved wait, the owning symbol, trigger, existing allowance and proving case.

| Path | Sanctioned existing behavior | Prohibited regression |
|---|---|---|
| Direct verification | Read-through authority and target resolution on miss, permission checks, once-per-execution File and Artifact metadata, existing clock handling | Warm PostgreSQL work, synchronous evidence recording or rebuilt clients |
| Gateway | Existing credential exchange, snapshot and policy resolution, permission checks, in-memory admission, limits and settlement | Per-call SQL accounting, foreground secret refresh or additional capture wait |
| Oracle | Existing admitted dispatch, cached cut and definition, permitted cold catalog resolution and pinned execution reads | Warm catalog lookup, second dispatch or separate settlement |
| Scribe | WAL fsync and batch-fence commit at append acknowledgement | Waiting for later publication or maintenance |
| Audit | Immediate process-outbox staging at each real permission decision | Foreground retention wait or audit failure changing the result |
| Verification evidence | Existing asynchronous recording | Foreground history or result durability wait |
| Queued acceptance | Existing durable input custody followed by queue acceptance | Acceptance without the required acknowledgement or additional custody boundary |
| Terminal settlement | Existing background history acknowledgement, queue selection and PostgreSQL settlement | Duplicate terminal effects or early claim release |
| Usage and shutdown | Existing background delivery acknowledgement, drain and lifecycle ordering | Premature shutdown or reversed runtime release |
| Vault | Existing sanctioned credential operations and background refresh | New foreground Vault access |

Cite the governing recording, durability, authorization and execution-specific architecture sections for these observations.

The acceptance delta is zero additional runtime waits.

## 19. Complete mandatory integrated gates

**Finding:** FIND-BUILD-14  
**Authority:** P §14 and the existing release and CI owners.

### 19.1 Repository and contract gates

Execute serially against corrected C.

```bash
mise run fmt:check
mise run lints
mise run check:workspace-hack
mise run check:deps
mise run check:tenant-isolation
mise run check:ci-selection
mise run codegen:check
mise run ui:check
```

Run the affected SDK gates.

```bash
mise run verify:rust-sdk
mise run verify:python-sdk
mise run verify:typescript-sdk
```

Capture the actual selected language journeys, generated outputs, production packaging boundaries and native binding feature families.

### 19.2 Bifrost final gates

Both commands are mandatory.

```bash
mise run verify:bifrost
mise run verify:bifrost:cost-contracts
```

The second command uses the owning release-profile cost-contract runner. Require every mandatory selector and both owning package results. The current runner defines 23 mandatory selectors.

The Rust-only development gate and release-fast cost lane cannot substitute.

The repository cost-contract runner internally performs test discovery. Do not invoke `cargo nextest list` directly or rewrite the runner to bypass its checks. Where the review environment's discovery prohibition remains in force, attach an authorized same-candidate CI execution of the unmodified owning gate.

### 19.3 Production startup

Use the real distribution image built from corrected C.

```bash
WYRD_STARTUP_IMAGE_ID="$image_id" mise run test:server:startup

WYRD_STARTUP_IMAGE_ID="$image_id" mise run test:identity:ui:container
```

`image_id` must be the immutable local image identity from the applicable build job.

Preserve the original production triggers in `scripts/server/test-startup-prod.sh` and the identity startup script.

Require:

- Development and production startup behavior.
- Required migration refusal and retry behavior.
- Real `startup_image_write`.
- Production server restart over the same durable state.
- Real `startup_image_verify`.
- Successful retrieval of the original data.
- Existing container identity continuity and logout assertions.

### 19.4 Kind

The current root `mise.toml` does not define a `test:server:kind` task. The example local configuration is outside the root task inventory.

Use the established executable invocation on a Linux Docker host with an unused disposable `wyrd-autoscale` cluster name and `wyrd:kind` image tag.

```bash
WYRD_PROFILE=dev mise exec kind@0.33.0 kubectl@1.37.1 -- \
  bash scripts/server/test-kind-autoscale.sh
```

Require the real startup and scaling observations:

- Native TLS success and plaintext refusal.
- Existing peer mTLS refusal and authorized admission.
- Correct injected peer address.
- Real successful Oracle workload causing HPA scale from one to two.
- The original `kind_seed`, `kind_append` and `kind_join_read` phases.
- Exact expected rows 1–8.
- Execution by the newly joined Oracle with the original anchor and first-Oracle counters unchanged where asserted.
- Existing cleanup and failure propagation.

A single-process test or manually manufactured deployment replica count cannot substitute.

### 19.5 Supported hosts and distribution

Attach same-candidate verification from:

```text
macOS arm64
Linux x86_64
Linux arm64
```

For each host record the native architecture, compiler, locked candidate identity, actual tasks, selected test counts, result and evidence location.

Use the existing CI and release ownership.

| Boundary | Existing owner |
|---|---|
| Debian amd64 and arm64 | `.github/workflows/lints-test.yml`, `image` |
| Rocky amd64 bundle | `.github/workflows/lints-test.yml`, `build-rocky-bundle` |
| Rocky amd64 image | `.github/workflows/lints-test.yml`, `image-rocky` |
| Linux and macOS distribution | `.github/workflows/release.yml`, `build-server`, `build-server-macos` |

For the corresponding distribution build environment, retain the existing bundle invocation.

```bash
WYRD_PROFILE=dist mise exec -- scripts/build.sh bundle
```

The root has no separate bundle task. Preserve the release workflow's packaging and extraction steps.

Verify the distribution archive contains `./wyrd-server`, excludes a separate `./ui` application and passes the extracted executable's `--version`, `check-spa` and checksum checks.

Use the existing Debian image task for its applicable local build.

```bash
mise run docker:build
```

Use the existing CI image build definitions for the full architecture and Rocky matrix.

No publication or release is authorized.

A single Linux result, compile-only cross-target output or unrelated historical green job cannot establish this gate.

## 20. Establish disk compliance

**Finding:** FIND-BUILD-15  
**Authority:** P §§1.2, 10.3, 14.

Retain the historical measurements in E as pre-cleanup observations.

```text
Historical development target exceeded 433 GiB.
Historical incremental artifacts consumed 224.83 GiB.
The earlier free-space observation is stale.
```

Those observations do not establish the corrected candidate's active footprint.

After the required normal builds and verification, execute once on the active build tree:

```bash
mise run inspect:rust:disk
```

Record:

- Tested candidate identity and host.
- Effective existing target directory.
- Active profile directories.
- Deduplicated development footprint.
- Incremental artifact footprint.
- Existing release-fast footprint when present.
- Release and distribution profiles separately.
- Duplicate hashes, obsolete target families and other material retained artifacts.
- Available peak observation from the normal workflow.

Apply the existing limits.

| Measurement | Limit |
|---|---:|
| Development | 35 GiB |
| Development including release-fast, when present | 50 GiB |
| Observed peak | 60 GiB |

Use the report's actual consolidated measurements. Avoid double-counting shared artifacts.

If a profile was never built, record it as absent. If peak usage was not observed, record that fact independently. Do not manufacture an observed value.

A missing target directory cannot establish compliance even if the reporting task exits successfully.

Do not create extra profiles, clean the active target, override `CARGO_TARGET_DIR` or discard necessary artifacts solely to obtain a smaller report.

If an applicable limit is exceeded, trace the responsible retained graph, feature family or configuration and correct the cause within the approved plan. Preserve the original failing measurement and the subsequent verified result.

## 21. Required mutation and failure evidence

Run bounded negative controls on disposable copies or through the existing test fixtures. Never retain deliberate production regressions.

| Finding | Mutation or fault | Falsifying observation |
|---|---|---|
| 01 | Wrong permission, missing audit or double staging | Exact permission, attribution or cardinality fails |
| 02 | Disconnected controller, schema EOF, batch EOF | Real inventory or experiment refusal fails |
| 03 | Owned auth copy, eager extraction or stale fixture binding | Pointer identity, extraction count or real recording fails |
| 04 | Cross-tenant envelope, stale serving snapshot, incompatible dispatch, ignored deadline, wrong victim or incorrect actor | Corresponding restored assertion fails |
| 05 | Oracle or Hakari PostgreSQL edge, incorrect width, forced fallback or incorrect error conversion | Artifact, capacity, projection or protocol proof fails |
| 06 | Reintroduced displaced import, duplicate namespace conversion, broadened absence handling | Owner audit or caller-specific behavior fails |
| 07 | Forbidden MCP edge, production SDK dependency or raw authentication pool | Existing checker rejects the exact violation |
| 08 | Isolated storage-path change or removed capacity selector | CI matrix or ten-case inventory fails |
| 09 | Dashboard assigned to Platform, deleted integration target or missing ignored mode | Exact selected-name comparison fails |
| 10 | Misattached or missing applicable documentation | Changed-item documentation audit fails |
| 11 | Incorrect merge or declared-only feature statement | Git lineage or resolved feature evidence contradicts the claim |
| 12 | Fresh prohibited artifact, lost test or sibling executable | Artifact or inventory reconciliation fails |
| 13 | Disabled positive probe, silent fixture absence or false recovery | Required operation-specific assertion fails |
| 14 | Missing platform, incomplete release family or development-only substitute | Mandatory evidence remains open |
| 15 | Missing active target or exceeded observed limit | Disk evidence remains open |

For each control record the actual trigger, expected failure, observed failure and successful corrected result.

Do not require reconstruction of historical TDD failures. The delivered proof must distinguish a correct implementation from the identified defect.

## 22. Final evidence and acceptance checklist

Extend E with one concise corrected-candidate evidence section and links to detailed execution records.

Include the exact candidate fingerprint, source delta, immutable prior candidate, exclusions, commands, results, assertion locations, actual case counts, feature graphs, build artifacts, lifecycle observations and independently reproducible evidence.

Reconcile every P §14 item.

- [ ] Both pinned parents and the integrated merge are confirmed ancestors.
- [ ] All six exact local Git revisions resolve.
- [ ] Accepted merge, Phase 0 and TASK-003B-R5 verdicts are linked.
- [ ] TASK-001–003 behavior survives the approved transfers.
- [ ] Current active browser and provider suites pass.
- [ ] Full Bifrost verification passes.
- [ ] Release-profile Bifrost cost contracts pass.
- [ ] Affected Rust, Python and TypeScript SDK verification passes.
- [ ] Ordinary Python builds preserve shared Rust flags.
- [ ] Ordinary TypeScript builds avoid duplicate host compilation.
- [ ] Ordinary SDK and server testing exclude benchmark machinery.
- [ ] S07 Storage library and emulator artifact isolation passes.
- [ ] All four StorageHandle CRUD cases pass.
- [ ] All ten storage HTTP emulator cases pass.
- [ ] S08 client isolation and actual ingest coverage pass.
- [ ] S09 preserves the complete test inventory by feature family.
- [ ] The focused OpenAPI selection executes exactly one case and excludes sibling binaries.
- [ ] Every extracted owner passes focused test-build isolation.
- [ ] OTLP parsing compiles without PostgreSQL.
- [ ] Both integrated warm edits satisfy their required rebuild and freshness sets.
- [ ] All five Gateway tests and diagnostic attribution are restored.
- [ ] No unintended missing tests, newly ignored cases or weakened assertions remain.
- [ ] Authorized query execution, denial and settlement have one implementation.
- [ ] The real stream-fault controller reaches every affected reader.
- [ ] All authentication projections and the root use shared state.
- [ ] No transitional forwarding paths or compatibility packages remain.
- [ ] Root Rust source remains below 25,000 lines.
- [ ] Every P §5.4 caller, route, worker and test hook has an assigned owner.
- [ ] Direct and transitive graph enforcement matches P §5.3.
- [ ] Production dependency and tenant-isolation controls pass their negative cases.
- [ ] Code generation matches approved post-003B contracts.
- [ ] S22–S25 resolved-feature and emitted-unit accounting is complete.
- [ ] Applicable active-profile disk limits are satisfied.
- [ ] Production write, restart and readback pass.
- [ ] Kind seed, append, join and autoscaling pass.
- [ ] Distribution and image verification passes.
- [ ] macOS arm64, Linux x86_64 and Linux arm64 have matching evidence.
- [ ] Every moved wait has a sanctioned basis and no additional runtime wait exists.
- [ ] Warm direct verification and Oracle controls pass with active positive probes.
- [ ] Delayed recording, cancellation, accounting, admission, shutdown and recovery controls pass.
- [ ] Active E, S, X, Y and R command mappings reconcile to their real targets.
- [ ] Proposed TASK-004–011 references resolve.
- [ ] The remaining browser transfers and TASK-004 handoff inputs are explicitly recorded.
- [ ] Changed Rust items satisfy the documentation rules.
- [ ] Excluded source and historical records remain unchanged.
- [ ] The final working-tree fingerprint is reproducible.

No unresolved mandatory evidence item qualifies for acceptance.

## 23. Return boundary

Return the corrected working-tree candidate with:

1. The original and corrected immutable identities.
2. The R1-only and cumulative source comparisons.
3. A finding-by-finding closure record for `FIND-BUILD-01` through `FIND-BUILD-15`.
4. The corrected implementation evidence and detailed verification references.
5. Any unsuccessful or unavailable check with its precise blocker and affected acceptance item.
6. Confirmation that excluded paths remain untouched and TASK-004 remains unimplemented.

Independent remediation review must inspect the R1 delta against the preserved candidate, reuse valid unchanged evidence and verify each corrected behavior and mandatory gate.

**Completion requires independent PASS for all fifteen findings and every applicable S26 acceptance item. TASK-004 remains on hold until that PASS. S26 completion authorizes its separate readiness review only.**
