# Domain review — Security, RBAC, tenancy, authentication, audit and MCP policy

## 1. Metadata & Boundary Scope

| Field | Value |
|---|---|
| Reviewer | `domain-auth-rev` |
| Review | `vortex-merge-01` |
| Specialist recommendation | **FIX_REQUIRED** |
| Repository | `/home/thorrester/orca/workspaces/wyrd/platform-con` |
| Branch | `spike/platform-console` |
| Candidate | Uncommitted `WORKING_TREE`, merge in progress |
| Base `HEAD` | `f9eac4dfec681a92c44c141a2ddaf6ea19a9e577` |
| Incoming `MERGE_HEAD` | `4eb345e781d51cf0c6b5f3f1aa1940d62846309e` |
| SHA-256 of `git diff HEAD` | `a6a6018c8c7031d1b69926c5493fde3ae1f5f8d35283a50ee9b4d48400a9054c` |
| SHA-256 of incoming-parent diff | `6ae121ce4cfb4e1fac5bfd47b8fbc7d2e4557a2adfd0b47aa376c485d083e671` |
| Governing specification | `SPEC-platform-console`, approved revision 5 |
| Prior identity/RBAC acceptance | `changes/active/platform-console/review/task-002-04/verdict.md`, revision 4, candidate `5b9add3f9a1c4f20cbc01fd6b3b689202bf1ada3` |
| Review method | Read-only source, parent-diff and assertion inspection |

Both commit identities and both supplied diff checksums matched. The tracked candidate remained unchanged through the final checksum verification.

The security-relevant untracked source `crates/vala/bifrost-oracle/src/oracle/profile/document.rs` was inspected separately. Its SHA-256 was `77411d3ec8a7d3e47049e4bea8c56c507a8b8cc21794b67d86fdd4b379fcf101`.

The assigned boundary covers role compilation, trusted execution parents, tenant routing, authenticated authority, credential restrictions, stream revalidation, authorization auditing, MCP exposure policy and the specified negative journeys. SQL snapshot publication and migration mechanics belong to the separately assigned SQL specialist.

### Governing authority

- `AGENTS.md:91–101,125–130` — tenant separation, agent-first surfaces and audit cardinality.
- `architecture/wyrd-security-posture.md:198–205,255–268,800–823,950–964,1020–1096,1126–1149,1319–1333,1458–1493` — approval, credential ceilings, delegation, current authority, trusted parents, built-ins, isolation and audit.
- `architecture/wyrd-design.md:2587–2596` — MCP discovery, direct operations and write scopes.
- `architecture/bifrost-design.md:2665–2701` — source authorization, managed-row filtering and subsequent stream output.
- `changes/active/platform-console/spec.md:44–46,118–120` — RT-2 and ADM-1.
- `changes/active/platform-console/tasks/TASK-002-identity-authorization.md:109,139–150,165` and the prior TASK-002 verdict — explicit role operations, retained evidence isolation and revocation.

**Approver determination — (a), authorized and properly scoped.** Both parents omit the explicit execution-read operation. The merged role restores the read authority required by the approved approver contract after TASK-002 removed implicit Card-to-execution inheritance. A Verifier binding does not make a different Repository parent readable. A workspace binding explicitly grants workspace execution reads, confined to that tenant. The change adds no execution write, authoring, audit-history, tool-invocation or verification-run permission.

The blocking concerns are in query-stream authority enforcement.

## 2. Security, RBAC, Tenancy & MCP Coverage Table

Locations below use these repository-relative prefixes.

| Prefix | Directory |
|---|---|
| `S/` | `crates/wyrd/wyrd-server/src/` |
| `A/` | `crates/wyrd/wyrd-auth/src/` |
| `O/` | `crates/vala/bifrost-oracle/src/` |
| `M/` | `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/` |
| `T/` | `crates/wyrd/wyrd-testing/tests/bifrost/` |
| `R/` | `sdks/wyrd-sdk-rust/tests/integration/` |

`PASS` denotes a source or assertion boundary that survived the comparison against both parents. Runtime execution evidence is assessed separately.

### Role compilation and every execution-read consumer

| Boundary | Implementation and proof inspected | Status |
|---|---|---|
| Built-in `APPROVER` | `crates/shared/wyrd-runtime/src/builtin_roles.rs:86–93,145–147,271–276,322–350`. Both parent diffs add the same explicit operation and workspace assertion. | PASS |
| Binding compatibility, tenant scope and ceilings | `crates/wyrd-spec/src/auth/access.rs:597–602,929–958`, `A/authority.rs:158–191,362–392`, `crates/shared/wyrd-runtime/src/permission.rs:61–98,126–148`. Inapplicable operations are skipped. Containment requires grants and every ceiling. | PASS |
| Execution status and details | `S/components/verification/routes.rs:330,987`, `service.rs:299,398`, `service/inspection.rs:463–483,557–645,784–825`. Coarse operation admission precedes tenant-qualified parent resolution. Missing parent authority conceals the execution. | PASS |
| Invocations and publications | `S/components/verification/routes.rs:383,433,488,551,617`, `service/inspection.rs:818–825,842,887,933,960,1001,1101–1152`. Pages, selection, plans and content reuse retained authorization. Content resolution remains tenant-qualified. | PASS |
| Execution input downloads | `S/components/verification/routes.rs:685`, `service/inspection.rs:1038–1066`. Rechecks the trusted parent and resolves the recorded file under the caller tenant. | PASS |
| Approval decisions | `S/components/verification/routes.rs:822`, `service/approvals.rs:62–81`, `service/inspection.rs:595–645`. Exact Verifier approval and execution-parent read are separate audited decisions. `crates/wyrd/wyrd-server/tests/integration/pg_approvals.rs:325–447,477`. | PASS |
| Finding feedback | `S/components/verification/routes.rs:878,938`, `service/feedback.rs:61,137–166,237–245`. Reads use retained parent authority. Writes additionally require execution write and derive the author from the principal. | PASS |
| MCP execution consumers | `S/mcp/verification.rs:42–57,360–452,464–510`, `S/mcp/mod.rs:369–482`. Status, details, invocations, publication list/get/download and approval dispatch through the same control owner. Evidence publication, enqueue and cancellation retain their distinct checks. | PASS |
| Query admission and managed sources | `crates/shared/wyrd-runtime/src/permission.rs:89–98`, `S/query/service.rs:89–98,357–381,867–899`, `S/oracle/forwarding.rs:523`, `O/oracle/plan_and_helpers.rs:1038–1069,1097–1193`. Managed verification and PR rows use the recorded parent. Ordinary tables retain their own permission requirement. | PASS |
| Managed rows, aggregates and retained reviews | `O/oracle/planner.rs:92–111`, `O/oracle/plan_and_helpers.rs:1116–1193`. Exact UID or family matching is applied to scans, including subqueries. Unknown parents are filtered even for workspace authority. Prior TASK-002 execution isolation matrix remains relevant structural evidence. | PASS |
| Query profile and MCP query consumers | `S/query/routes.rs:270,413,531`, `S/query/service.rs:618–646`, `S/mcp/bifrost.rs:304–376`, `O/oracle/profile/document.rs:135–184`. Reopening requires creator or audit authority and every recorded source permission. Direct profile-table access is refused to non-SYSTEM principals. | PASS |
| Internal verification readers | `S/verification/authority.rs:90–131,192–225`, `S/verification/groups.rs:157–175`, `S/verification/drift.rs:963–1007`. Server-owned reads remain tenant-bound. They do not assign the SYSTEM reader's authority to an approver. | PASS |

### Authentication, tenancy and audit

| Boundary | Implementation and proof inspected | Status |
|---|---|---|
| Bifrost mount and bulk load | `S/http/router.rs:80–90,151–155`, `S/http/middleware/authenticate.rs:311–343`, `A/authority.rs:1025–1039`, `S/bifrost/routes.rs:35,185,255,397–431`. The Bifrost authentication layer runs before tenant-route comparison. The ignored tuple element cannot select the storage tenant. | PASS |
| Bulk-load permission and audit | `S/bifrost/service.rs:273–280,315–367`, `O/bulk/mod.rs:605–609,759–779`, `O/gate/mod.rs:1279–1318`. Verified tenant, reserved-table refusal, scoped record-write check and nonblocking decision staging precede ingestion. | PASS |
| Caller and principal extractors | `S/components/auth/caller_extractor.rs:55–103,117–125`, `principal_extractor.rs:38–68,86–108,131–155`. Verified extensions retain the caller, delegation chain and tenant. Fallback verification still requires authorization. | PASS |
| Token verification and browser authentication | `S/components/auth/token_extract.rs:148–193,212–232,536`, `S/http/middleware/authenticate.rs:105–218,268–298`. Cached verification retains audience selection and current authority acquisition. Browser-session selection and mutation-origin checks remain in the authenticated path. | PASS |
| Cache reload and invalidation | `A/authority.rs:521–530,744–755,792–830,898–940,1087–1155,1443–1469`. Invalidation normally fences an old revision. The post-acquisition fallback can reuse one after the cache reports it unusable. AUTH-02. | FAIL |
| Delegated stream admission | `A/authority.rs:362–416,815–830,1383–1399`, `S/query/service.rs:309–347,414–452,465–519`. Subject-only comparison can establish a new baseline after an actor's authority changes. AUTH-03. | FAIL |
| Body limits and timeout ownership | `S/http/middleware/body_limit.rs:122–138,763`, `edge_timeout.rs:44–97,250–311`. Tenant-relative bulk-load matching transfers buffering and admission to the streaming owner without removing authentication. | PASS |
| Tenant policy and ingress accounting | `S/components/tenant_policy/routes.rs:85–103,148–177,204,260,334,387,434–456`, `mod.rs:409–469,669–748`, `ingress_budget.rs:35–69,144,215,245`. Tenant operations use caller-derived identities. Platform operations use their separate authorizer. Usage counters retain tenant and period identity. | PASS |
| Expiration policy | `S/bifrost/expiration.rs:152–184,263–280,348–355,439–445,499–503,554–559`. Explicit expiration permissions and the tenant-qualified policy owner remain in place. | PASS |
| Query authorization and audit | `S/query/service.rs:89–160,198–216,357–381,618–646,777–832,867–899`, `S/query/scheduled.rs:77–88,209–250`. Coarse denial, resolved-source denial, lifecycle authorization and profile reopening retain their decision owners. Audit rows use the process outbox. | PASS |
| Query output after revocation | `S/query/service.rs:422–452,477–519,557–596,1146–1209`, `S/query/routes.rs:135–150,542–566`, `S/grpc/query.rs:32–49,125–145`. Ready frames can bypass subsequent authority checks. AUTH-01. | FAIL |
| Native gRPC and peer capture | `S/grpc/mod.rs:179–198,385–416,476–489`, `query.rs:87–106,125–145,160–210`, `capture_peer.rs:64–95,132–153,183–210,333–355`. Native ingest checks explicit route selection. Query derives tenant from the verified principal. Private capture restricts destinations and SYSTEM diagnostics. | PASS |
| Verification identity and recording | `S/verification/authority.rs:90–131,192–225`, `drift.rs:963–1007`, `groups.rs:157–175`, `results.rs:246–251,551–580`, `runner.rs:474,1508`, `state.rs:118–119,328,404,482,587–627`. The merge preserves tenant-qualified execution identity, recorded subject fields, background staging and retry ownership. | PASS |
| Independent authorization decisions | `S/audit/mod.rs:121–159`, `S/components/verification/service/inspection.rs:617–645`, `service/feedback.rs:155–166`. Each exact decision stages its own outcome. No audit-write await was introduced on these paths. | PASS |

### Security and tenancy test diffs

| Test boundary | Assertion assessment | Status |
|---|---|---|
| `M/analytics.rs:52–78,115–137,217–231,277–314` | Uses `wyrd.search_operations` and `wyrd.read`. Retains inaccessible operation checks, foreign cursor refusal and outsider visibility restrictions. | PASS |
| `M/discovery.rs:199–263,463–590,739–772,936–1024` | Checks private discovery, compact direct catalog, authorized tables, hidden resources and operation exposure. The HEAD delta changes the Bifrost owner import. | PASS |
| `M/query.rs:165–191,786,1093–1131,1456–1477` | Retains delegated denial, absence of returned rows, sensitive-column protection and scoped predicate coverage. | PASS |
| `M/usage.rs:30–57,158–203` | Moves usage reads into the read envelope. Retains invalid-window and unauthorized-editor failures. | PASS |
| `M/verification.rs:691–696,918–923,2288–2293,2355–2359,4298–4303,4542–4547` | Hidden writes now return `operation_unavailable`, consistent with `S/mcp/discovery.rs:83–93,434–474`. The envelope checks visibility before domain dispatch. | PASS |
| `M/verification.rs:5350–5405` | Card-only callers receive RBAC denial. Execution permission on the wrong Verifier produces concealed execution-not-found. Exact subject authority returns the expected publications. Foreign-tenant denial remains exercised. | PASS |
| `M/verification.rs:3839–3848,3980–4047` | The later-attempt journey holds the upstream, cancels the original worker, expires the lease, starts the replica and checks the recovered binding UID/version and attempt count. | PASS |
| `T/forge/partition_expiry.rs:119–136,276–305,359–419` | Uses each tenant's own mount for same-named tables. Retains independent partition and policy observations. This is an isolation journey, with wrong-mount refusals covered separately. | PASS |
| `T/scribe/describe.rs:1682–1718` | Separates wrong-mount generic 404 from the foreign tenant's own-mount table-not-found response. | PASS |
| `T/server/expiration.rs:332–371` | Preserves refusal on A's mount and adds B's own-mount lookup. These distinguish route concealment from tenant-local table absence. | PASS |
| `T/oracle/mcp.rs:465–579` | Profile reopening uses `wyrd.read`. Retains eventual visibility handling and the exact forbidden response for another principal. | PASS |
| `T/server/verification_runtime.rs:4716–4733,4923,5004,6729–6769` | Tenant-specific deployment setup is corrected. The trace test still requires both named requirements to be inconclusive and carry a query authorization refusal. Its alternative reason strings establish denial, while SDK assertions below pin admission semantics. | PASS |
| `T/server/verification_runtime/isolated_capacity.rs:372–376,530–548` | Settles the outbox before observation and checks every recorded call against the verified Service root. The changed retry count retains the attribution invariant. | PASS |
| `R/query_bifrost.rs:226–249,727–828` | Card-only query and predicate requests now assert `WYRD_PERMISSION_403_DENIED_RBAC`, matching the removal of implicit execution authority. | PASS |
| `R/verifier_building_blocks.rs:756–799,1642–1699` | Nested tool denials retain the empty-output and zero-returned-byte checks. Tool-only and missing-domain-grant cases assert RBAC denial. | PASS |
| Candidate-specific execution evidence | Prior TASK-002 acceptance identifies an earlier revision. No execution record for the supplied working-tree checksums was available in the assigned inputs. AUTH-04. | FAIL |

## 3. Proposed Findings

### AUTH-01 — Settled query frames escape subsequent authority revalidation

**Classification** — `REGRESSION`

**Requirement and authority** — `architecture/bifrost-design.md:2694–2701`, `architecture/wyrd-security-posture.md:1041–1058`.

**Locations**

- `crates/wyrd/wyrd-server/src/query/service.rs:422–452,477–519,557–596,1146–1170`
- `crates/wyrd/wyrd-server/src/grpc/query.rs:32–49,125–145`
- `crates/wyrd/wyrd-server/src/query/routes.rs:135–150,542–566`

**Starting conditions and trigger**

A user or Service account has authority to query a table. Oracle produces a ready schema, one batch and a terminal frame. The server constructs the response stream. The account loses authority before the transport consumes the remaining frames.

The native gRPC adapter polls those frames separately, so an authorization change can occur between response construction and downstream consumption.

**Expected behavior**

> Current authority and freshness are revalidated before subsequent stream output; loss stops further output.

**Actual behavior**

The merged query service drains immediately available frames and returns a plain iterator when the producer has finished. That branch bypasses `wrap_revalidated_stream`. The gRPC adapter subsequently polls the iterator without another authority decision.

The HEAD implementation wrapped every frame from an ordinary caller in `StreamAuthority::revalidate`. The incoming optimization removes that protection for ready short streams.

**Verbatim evidence**

`S/query/service.rs:432–441`

```rust
let (mut settled, settled_complete) = drain_settled_frames(&mut frames).await;
if settled_complete {
    stream.frames = if settled.len() == 1 {
        Box::pin(futures_util::stream::once(std::future::ready(
            settled.remove(0),
        )))
    } else {
        Box::pin(futures_util::stream::iter(settled))
    };
    return Ok(stream);
}
```

`S/query/service.rs:1162–1170`

```rust
// Revoke after `revalidated` returns: the settled bypass already
// drained and finalized the single-batch stream without wrapping it
// in the per-frame authority loop.
crate::test_support::admit_accounts(&state, tenant, &[], &[]);
let frames: Vec<_> = out.frames.collect().await;
assert_eq!(frames.len(), 3);
assert!(matches!(frames[0], Ok(QueryStreamFrame::Schema(_))));
assert!(matches!(frames[1], Ok(QueryStreamFrame::Batch(_))));
assert!(matches!(frames[2], Ok(QueryStreamFrame::Terminal(_))));
```

The same test requires `QueryForbidden` after revocation for the four-frame case at lines 1204–1209. Producer readiness therefore determines whether revocation takes effect.

**Consequence**

A caller can receive a retained result batch after the server has invalidated its authority. The single-batch test explicitly accepts the behavior that the governing stream contract prohibits.

**Smallest testable correction**

Keep the existing memory-only `StreamAuthority` fast check on every separately released output, including already-ready frames. Preserve the coalesced HTTP optimization where all bytes are released as one response and authority is current at that release.

Replace the post-revocation success expectation with a failure assertion. Cover a ready single-batch gRPC stream with revocation between schema and batch, a pending stream and a multi-batch stream. Require no subsequent protected batch and retain the unchanged-authority success case.

### AUTH-02 — A known invalidation can fall back to an unusable authority snapshot

**Classification** — `INCORRECT`

**Requirement and authority** — `architecture/wyrd-security-posture.md:1035–1058`, `architecture/bifrost-design.md:2694–2701`.

**Locations**

- `crates/wyrd/wyrd-auth/src/authority.rs:744–755,792–808,898–940,1121–1155,1443–1469`
- `crates/wyrd/wyrd-server/src/query/service.rs:422–426,477–481,566–594`

**Starting conditions and trigger**

A stream needs authority acquisition because its cached entry is absent, invalidated or expired. `acquire` returns a usable snapshot. Before the subsequent `cached_with_epoch` call, a committed newer revision is observed or the cache generation is invalidated.

**Expected behavior**

> A known newer revision must be refreshed before any allow.

The operation must reacquire usable authority through the existing shared reload or fail closed when authority cannot be established.

**Actual behavior**

Both initial verification and stream revalidation substitute the snapshot returned by the earlier acquisition when the newer cache lookup reports no usable entry.

**Verbatim evidence**

`A/authority.rs:801–803`

```rust
let snapshot = self.acquire(postgres, principal.tenant_id).await?;
self.cached_with_epoch(principal.tenant_id)
    .unwrap_or((snapshot, 0, Instant::now()))
```

`A/authority.rs:1451–1463`

```rust
let snapshot = self
    .cache
    .acquire(&self.postgres, self.principal.tenant_id)
    .await?;
self.cache
    .cached_with_epoch(self.principal.tenant_id)
    .unwrap_or((snapshot, 0, Instant::now()))
```

The following pointer-equality branch can immediately return `Ok(())`. An epoch of zero disables the next fast check, but the current call has already allowed the output.

**Consequence**

A permission change observed locally can be disregarded for the current admission or output. Assigning `Instant::now()` also manufactures a confirmation timestamp for a snapshot the cache has just refused to certify.

**Smallest testable correction**

Use the existing cache owner to return a usable snapshot, epoch and actual confirmation timestamp together. If invalidation overtakes acquisition, retry through the shared reload or return authorization unavailable. Remove both stale-snapshot fallbacks.

Exercise the interval between acquisition and epoch lookup with a newer revision and an unknown invalidation. Verify that neither path allows the old snapshot, that unavailable reload fails closed, and that a valid replacement remains usable without per-frame SQL on warm hits.

### AUTH-03 — A delegation change during query dispatch can become the stream's authorized baseline

**Classification** — `INCORRECT`

**Requirement and authority** — `architecture/wyrd-security-posture.md:810–823,1041–1073`, `architecture/bifrost-design.md:2694–2701`.

**Locations**

- `crates/wyrd/wyrd-auth/src/authority.rs:362–416,792–830,1383–1399,1429–1469`
- `crates/wyrd/wyrd-server/src/query/service.rs:309–347,357–381,414–452,465–519`

**Starting conditions and trigger**

A delegated caller is authorized while both the subject and the actor hold query access. Query dispatch begins with that effective permission set. Before dispatch returns its stream, the actor loses the required grant and the current authority snapshot is refreshed. The subject's grants remain unchanged.

**Expected behavior**

The stream must retain the authorization that admitted the operation and stop before further protected output when a delegation participant loses the required authority.

**Actual behavior**

`TenantAuthority::authorize` restricts authority by every actor. Stream admission occurs after query dispatch and verifies only the subject's underlying grant set. It then stores the newly acquired snapshot as the baseline.

A changed actor can therefore be present in the new baseline while the dispatched query still carries the earlier effective permissions. Later comparisons against that baseline cannot recover the missed change.

**Verbatim evidence**

`A/authority.rs:382–387`

```rust
for step in &verified.delegation_chain {
    let actor = self
        .account(step.principal.id)
        .filter(|a| a.kind == step.principal.kind.tag())?;
    authority = authority.restricted_by(Arc::clone(&actor.grants));
}
```

`A/authority.rs:819–824`

```rust
let current = admitted.account(principal.id).is_some_and(|account| {
    std::ptr::eq(
        Arc::as_ptr(&account.grants),
        principal.effective_permissions.grants(),
    ) || *account.grants == *principal.effective_permissions.grants()
});
```

`S/query/service.rs:315–316`

```rust
let stream = dispatch_query(&state, &caller, request, edge_timer, population, None).await?;
revalidated(&state, caller, stream).await
```

`A/authority.rs:412–416` already contains the more complete comparison necessary once the correct admission snapshot is preserved.

```rust
same_account(principal.id)
    && chain.iter().all(|step| same_account(step.principal.id))
    && principal.credential_id.is_none_or(|credential| {
        self.keys.get(&credential) == admitted.keys.get(&credential)
    })
```

The subject-only admission comparison is also present in HEAD. The current candidate carries it into the changed stream implementation and its new fast path. This finding concerns the affected authorization guarantee without attributing its origin solely to the merge.

**Consequence**

A delegated query can continue with authority its actor no longer possesses, even after the server has refreshed its current permissions. Existing initial-denial tests do not exercise this transition.

**Smallest testable correction**

Preserve the snapshot that authorized the effective caller, including delegation and credential restrictions, through dispatch. Reuse `unchanged_for` against that snapshot before releasing results. Avoid reconstructing policy at the transport layer.

Exercise a delegated query with dispatch held after authorization. Revoke only the actor's relevant grant, observe the revised authority, then release dispatch. Require refusal before protected data is emitted. Retain a control where an unrelated account changes and the query succeeds.

### AUTH-04 — Candidate-specific security journey execution remains unverified

**Classification** — `EVIDENCE_GAP`

**Requirement and authority** — `AGENTS.md` testing rules, `changes/spec-driven-development.md:502–563`, `$wyrd-task-review` candidate evidence requirements, TASK-002 execution-isolation and revocation scenarios.

**Locations**

- `changes/active/platform-console/review/task-002-04/verdict.md:7–35`
- `changes/active/platform-console/tasks/TASK-002-identity-authorization.md:139–165`
- Changed security journeys identified in Section 2.
- `crates/wyrd/wyrd-server/src/query/service.rs:1059–1250`

**Starting conditions and trigger**

The candidate merges different authority, transport, Oracle and MCP implementations and changes observable denial assertions. Acceptance requires evidence that the affected journeys exercised those combined owners.

**Expected behavior**

Focused execution results identify the actual candidate and establish that the required positive and negative flows ran against their real dependencies.

**Actual behavior or missing proof**

The available prior TASK-002 verdict records a different candidate. The supplied immutable merge inputs establish source identity but provide no matching runtime execution record for the affected journeys. This reviewer could inspect assertions and could not execute repository-managed database and build workflows in the read-only environment.

**Verbatim evidence**

The prior verdict identifies:

```text
| Candidate | `5b9add3f9a1c4f20cbc01fd6b3b689202bf1ada3` |
| Specification | `SPEC-platform-console`, approved revision 4 |
```

The reviewed source changes the shared stream owner and explicitly accepts delivery of a ready batch after revocation at `S/query/service.rs:1162–1170`. Earlier identity acceptance cannot establish that this changed behavior satisfies the current contract.

**Consequence**

The prior acceptance supports unchanged requirements but cannot establish runtime correctness of the merged authorization and tenant-routing paths.

**Smallest testable correction**

Supply candidate-bound results from the focused repository-managed lanes covering:

1. Explicit Card/execution separation, scoped approval with a different parent, retained execution access, publication download revocation and tenant isolation.
2. Tenant-mounted table alteration and expiration refusals, cross-tenant partition isolation and bulk-load route ownership.
3. MCP discovery, delegated query denial, usage, analytics, retained profile reopening, execution-page scope and later-attempt rebinding.
4. Rust SDK query/predicate denial and nested hosted-tool denial.
5. The corrected stream authority scenarios from AUTH-01 through AUTH-03.

Record exact commands, selectors, results and tested identities. Existing matching evidence supplied to the review coordinator can close the execution-only portion without redundant runs.

## 4. Verification Limits

- This was a read-only specialist review. No source, test, configuration, database, migration or review file was modified.
- Both supplied tracked-diff checksums were independently reproduced and rechecked. The security-relevant untracked profile source was inspected separately.
- The scoped `git diff --check HEAD` completed without reported whitespace errors.
- Runtime journeys, nextest, database-backed integration tests and benchmarks were not executed. Source-backed findings identify the relevant control flow and assertions without claiming observed runtime reproduction.
- The hot-path authorization comparison found no new synchronous audit commit, Vault access or object-storage wait attributable to the role or extractor changes. Authority acquisition uses the existing sanctioned PostgreSQL miss/invalidation reload. The defects concern freshness and authority enforcement around that acquisition. Bulk ingestion retains its own authorization, catalog resolution and durability boundaries.
- The SQL snapshot publication migration was excluded as assigned.
- AUTH-01 through AUTH-04 are proposed specialist findings pending independent validation. The approver operation, tenant-mounted bulk-load extraction and revised MCP/RBAC denial contracts do not independently require a specification revision.