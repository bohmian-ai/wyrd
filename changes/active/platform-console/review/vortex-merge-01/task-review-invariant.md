# Bifrost invariant review — vortex-merge-01

## 1. Metadata & Boundary Scope

**Reviewer:** `invariant-rev`  
**Review type:** Independent candidate review under `$wyrd-task-review`  
**Specialist recommendation:** `FIX_REQUIRED`, subject to independent validation  
**Candidate:** `WORKING_TREE`, merge in progress on `spike/platform-console`  
**Repository:** `/home/thorrester/orca/workspaces/wyrd/platform-con`

| Identity | Verified value |
|---|---|
| Console `HEAD` | `f9eac4dfec681a92c44c141a2ddaf6ea19a9e577` |
| Vortex `MERGE_HEAD` | `4eb345e781d51cf0c6b5f3f1aa1940d62846309e` |
| SHA-256 of `git diff HEAD` | `a6a6018c8c7031d1b69926c5493fde3ae1f5f8d35283a50ee9b4d48400a9054c` |
| SHA-256 of `git diff MERGE_HEAD` | `6ae121ce4cfb4e1fac5bfd47b8fbc7d2e4557a2adfd0b47aa376c485d083e671` |

Both tracked checksums matched the supplied candidate before and after inspection.

| Untracked source | SHA-256 |
|---|---|
| `crates/vala/bifrost-oracle/src/oracle/live/tests.rs` | `1a8f443212a071c100bdd89801e009408420463411f240a4cd80774e04f216aa` |
| `crates/vala/bifrost-oracle/src/oracle/profile/document.rs` | `77411d3ec8a7d3e47049e4bea8c56c507a8b8cc21794b67d86fdd4b379fcf101` |
| `crates/vala/bifrost-storage/src/tables/expiration_tests.rs` | `06fe2904d99b41107688ca4694a195b34d9ea40b6c5dde145d31f3acbcb940c4` |

### Governing authority

- `AGENTS.md`, particularly Locked decisions, Code, Testing and Changes.
- `architecture/bifrost-design.md`, particularly Durability and visibility, Ingress accounting, Query: Oracle, Maintenance: Forge and query telemetry.
- `changes/active/platform-console/design/rust-build-cycle-plan.md` §§2.1, 2.4, 2.5 and 11.
- `changes/active/platform-console/spec.md`, BILL-1.
- `changes/active/bifrost-vortex-nextgen-olap/specs/phase1-2-bulk-orphan-cleanup.md`, OC-3.
- `changes/spec-driven-development.md`, `agent_docs/maintainer-style.md` and `TESTING.md`.

### Summary

The candidate contains three material deviations introduced during integration:

- The Arrow fork revision differs from the explicitly approved Vortex pin.
- Internal usage deliveries bypass the full memtable ceiling.
- Successful specialized TopK payload gathering bypasses the new output-row counter.

The imported console accounting implementation also contains a direct-claim recovery gap and two discrepancies against the accounting architecture.

The additional retirement pass in `flush_staged` does not independently establish premature WAL deletion. The weak outbox reference does not silently acknowledge lost usage. Automatic bulk orphan GC remains disabled.

The incoming branch's reported successful verification cannot establish integrated correctness, particularly because the candidate changes the Arrow revision.

### Local dependency portability

The repeated machine-local Git source warnings against `Cargo.lock` do not independently constitute violations. Build-cycle plan §2.4 explicitly requires retaining the six local Git repositories and defers portable source publication.

All 98 local Git package source entries remain present. All six resolved candidate commit objects are available in their local repositories. The 78 non-Arrow source entries match the incoming source list.

The 20 Arrow entries resolve a different commit. That is a separate, concrete violation of the approved revision requirement, recorded in INV-07.

No manifest or lockfile was modified during this review.

## 2. Invariants & Regression Coverage Table

Paths beginning with `bifrost-` are relative to `crates/vala/`. Server paths are relative to `crates/wyrd/wyrd-server/src/`.

`PASS` denotes the specific structural or source invariant inspected. Runtime claims requiring execution remain `UNRESOLVED` without candidate-specific evidence.

| Subsystem / invariant | Source and comparison | Assessment | Status |
|---|---|---|---|
| Extracted engine ownership | Both parent diffs, extracted storage, ingest, Forge, execution and Oracle owners | The five extracted owners remain present. Console behavior is distributed into those owners. | PASS |
| Approved dependency revisions | `Cargo.toml:377` onward, `Cargo.lock:312` onward, both parent manifests and local fork objects | All 20 Arrow source entries resolve `f45d930c50c2` instead of the approved `9924758fdc4d`. | FAIL — INV-07 |
| WAL retirement before explicit residue publication | `bifrost-ingest/src/scribe/mod.rs:2825–2839`, `shards.rs:2848–2890,2923–3032`, `memtable.rs:1208–1229` | Both parents retired after publication. The added pass retains durable-generation eligibility, ownership release and referenced-segment protections. | PASS |
| Durable replacement custody | `scribe/persistence.rs:2332–2348`, `hot_stage.rs:745–785`, `claim_publication.rs:435–487` | Staged replacement custody and direct publication settlement remain distinct. Direct accounting recovery is addressed separately. | PASS |
| Direct-claim usage recovery | `scribe/persistence.rs:1794–1885`, `hot_stage.rs:1278–1351`, `file_list_writer.rs:475–547`, `claim_publication.rs:509–565` | Recovery can reconcile publication and retire the direct claim without delivering its usage summary. | FAIL — INV-01 |
| Full memtable enforcement | `scribe/ingress.rs:463–479,1104–1135,1592–1625` | The candidate introduces a table-specific success return at full capacity. Neither parent contains that exception. | FAIL — INV-02 |
| Root memory admission and pressure notification | `scribe/ingress.rs:463–479,1111–1135`, `shards.rs:6012–6041` | `request_pressure_seal()` still runs. Root reservation and ordinary admission remain active. Unlimited process allocation was not established. | PASS |
| WAL replay test deletion | `scribe/replay.rs`, tagged WAL fixture, `architecture/bifrost-design.md:176–181` | The 115 deleted lines constitute a historical tagged-schema fixture test. No production replay logic was deleted. Console A had removed the fixture under its built-in schema rebuild policy. | PASS |
| Group-commit crash assertions | `scribe/shards.rs`, `group_commit_crash_between_sync_and_fence_restores_nothing` | The blocked-fence setup was extracted into a helper. The resulting test retains the crash trigger and adds accepted-retry fence and second-replay assertions. Execution remains unverified. | UNRESOLVED |
| Usage propagation through persistence | `scribe/{assembly,claim_assembly,execution_lanes,hot_stage,member_stager,memtable,parquet_writer,persistence,preprocess,staging,staging_runtime}.rs` | Usage reaches frozen generations, durable member facts, assembled claims and publication requests. Recovery and preparation-time metering remain exceptions. | FAIL — INV-01, INV-04 |
| Usage accounting precision | `bifrost-storage/src/usage.rs:118–194,263–327`, `components/usage/projector.rs:93–132`, `components/usage/service.rs:539–554` | Original acceptance instants are reduced to UTC hours before delivery and aggregation. | FAIL — INV-05 |
| Outbox lane isolation | `scribe_outbox.rs:143–164,2452,2509–2523`, `crates/shared/wyrd-runtime/src/outbox.rs:1045–1129,1259–1369` | Four hashed lanes remain. Pull-request history retains lane 4. Usage receives lane 5. Scheduling remains tenant- and lane-specific. | PASS |
| Outbox capacity | `config.rs:1642–1645`, `components/platform/builtins.rs:37`, `wyrd-runtime/src/outbox.rs:93–104,582–591` | The minimum derives from boot inventory and the reserved share. Shared queue limits are independent of scheduling lane count. | PASS |
| Usage acknowledgement and retry | `components/usage/projector.rs:51–84`, `scribe_outbox.rs:426–441,1857`, `scribe/claim_publication.rs:517–565` | Reservation timeout, failed weak upgrade and acknowledgement failure return errors. Normal claim commit follows successful emission. | PASS |
| Shutdown lifecycle | `boot/mod.rs:727,759–785,974–989`, `app/server.rs:939–995`, `state.rs:1941–1961`, `scribe/mod.rs:1530–1556,2902–2919` | Outbox shutdown precedes role shutdown. Residual staging for restart is permitted. Direct-claim recovery can lose the pending accounting obligation. | FAIL — INV-01 |
| TopK scan metrics | `bifrost-execution/src/fused/top_k_scan.rs:454–461,659–748`, `top_k_scan/execution.rs:64–94,1664–1696,1890–1906,1960–1974,2022`, `bifrost-oracle/src/oracle/exec.rs:150–158,385–431,497–501` | Successful Q23 late materialization bypasses counter settlement. | FAIL — INV-03 |
| TopK scan topology | `top_k_scan.rs:410–427,1089–1091`, `oracle/exec.rs:385–431,450–515` | The retained distributed child is an unexecuted topology carrier. No second executed inner scan was established. | PASS |
| Live-source test relocation | `oracle/live.rs:470–481,842–930,1349`, untracked `oracle/live/tests.rs` | Original named live tests remain represented. The candidate also adds `later_routes_open_under_the_current_threshold`. Production route and sort-pushdown behavior changed. | PASS |
| Oracle planning and cache isolation | `oracle/{plan_and_helpers,planner,oracle_impl,session,follower}.rs` | Population and row limits enter planning and cache identity. Session construction remains shared. Warm statement-count and invalidation proof is outstanding. | UNRESOLVED |
| Oracle profile and cancellation | `oracle/profile.rs:876`, untracked `oracle/profile/document.rs:93–227,299–405`, `oracle/analytical/execution.rs:825–906`, `oracle/query_stream.rs` | Requested snapshots include unsettled coordinator execution. Cancellation, resource release and incomplete-profile execution evidence remain unavailable. | UNRESOLVED |
| Published-file pruning | `oracle/exec/hot_files.rs:70–137`, `exec/provider.rs`, `oracle/exec.rs:121–211`, `bifrost-execution/src/hot_files.rs:411–413`, `bifrost-storage/src/catalog/event_time.rs` | Partition-derived bounds and per-file pruning accounting change incoming behavior. Integrated plan equivalence and cost evidence remain outstanding. | UNRESOLVED |
| Gate admission and protected tables | `bifrost-oracle/src/gate/{mod,error}.rs`, `boot/mod.rs:1088`, `components/tenant_policy/mod.rs:401–424,469–482,669–685` | Public ingress uses console budget admission. Public system-table writes remain restricted. Concurrent cache misses share policy loading. | PASS |
| Forge bulk orphan GC default | `bifrost-forge/src/forge/compact.rs:171,207`, `gc.rs:652–671`, production configuration references | The flag defaults to `false`. Explicit enabling references are confined to tests. | PASS |
| Snapshot publication migration | `crates/vala/vala-sql/migrations/20261029000000_bifrost_snapshot_publication.sql`, OC-3:94–100 | Git blob matches `5a45bcca620575043a02c4ddbce99be3f69b94a3`. The approval names the pinned source and both functions. Database execution remains separate. | PASS |
| Forge partition expiry and cleanup | `forge/{expiration,expiry_gates,gc,worker,phase,metrics,compact}.rs` | Partition expiry precedes rewrite and snapshot expiry. Fenced commit handling remains. Integrated compaction, expiration and orphan-cleanup execution is outstanding. | UNRESOLVED |
| Catalog and storage projection | `bifrost-storage/src/catalog/{event_time,layout,logical_table_identity,table_ref,tenant_table,wire}.rs`, `storage/mod.rs`, `tables/{mod,managed_columns,staged,storage/objects}.rs`, untracked `tables/expiration_tests.rs:210–267` | The expiration module is referenced. System-owner admission remains restricted to audit log and diagnostic spans. Full physical-schema and Vortex compatibility evidence remains outstanding. | UNRESOLVED |
| Server transport and query wiring | Server `bifrost/`, `oracle/`, `grpc/`, `query/`, `components/{storage,usage,rum,experiments,gateway}/`, `boot/mod.rs`, `state.rs`, `app/server.rs` | Inspected wiring, admission, capture, stream revalidation, tail discovery and shutdown boundaries. Supported transport and deployment combinations remain unverified. | UNRESOLVED |
| Integrated regression gates | Build-cycle plan §§2.4 and 11 | No candidate-bound execution record establishing the required results was available. | UNRESOLVED — INV-06 |

### WAL retirement conclusion

`Scribe::flush_staged` now performs an additional drain and retirement before `publish_residue(Drain)`. Both parent implementations had only the post-publication retirement pass.

The eligibility condition remains in `memtable.rs:1218`:

```rust
if entry.seal_id == seal_id && matches!(entry.state, ImmutableState::Durable { .. }) {
```

`shards.rs:2874–2887` captures the registered WAL bound and skips generations whose retirement returns `None`. `shards.rs:2978–3032` retains shared WAL segments while other owners reference them.

A staged member can release its WAL before hot publication when durable replacement custody exists. This is permitted by `architecture/bifrost-design.md:1169–1177`.

I found no source basis for classifying the extra retirement pass itself as premature deletion, fence inversion or duplicate emission. INV-01 concerns the separate accounting obligation after direct publication.

### Outbox and shutdown conclusion

The dedicated usage lane removes one source of head-of-line blocking. It provides neither private queue capacity nor an independent worker pool.

The process outbox retains shared admission limits, reservation share, bounded delivery concurrency and per-lane exponential retry backoff. Failed batches retain their exact items.

`ScribeUsageEmitter` upgrades its weak reference before reservation and retains the strong reference through the attempt. Failed upgrade returns an error. `Outbox::shutdown` removes its queue at `wyrd-runtime/src/outbox.rs:697–703`, so retaining the allocation does not guarantee new delivery admission.

`architecture/bifrost-design.md:1351–1356` permits shutdown to leave staged residue for restart. The required invariant is recoverable custody. INV-01 identifies where direct recovery fails to preserve it.

## 3. Hot-Path Wait Audit (§11)

The comparison distinguishes inherited console behavior, incoming engine behavior and additional waits introduced by conflict resolution.

| Path | External waits and source | Assessment |
|---|---|---|
| Direct verification | No additional PostgreSQL, Scribe, object-storage or Vault wait identified in the inspected Bifrost outbox wiring. Evidence delivery remains asynchronous. | Warm zero-PostgreSQL execution requires a candidate-specific capture with a positive control. |
| Gateway admission | Existing credential, snapshot and resource-budget handling remain. `components/tenant_policy/mod.rs:401–424,669–685` shares a cold policy lookup and returns cache hits without SQL. | Existing credential and snapshot handling is allowed by §11. No additional merge-specific database wait established. |
| Gateway capture | `components/gateway/capture.rs:919–945` performs object lookup, conditional write and read-back. `invocation.rs:1358–1368` bounds capture work by the deadline. | Existing console A operations. The engine import changes do not independently add these waits. |
| Oracle warm query | Existing cut and definition resolution, live-tail participation and execution reads remain. `oracle/exec/hot_files.rs:70–137` derives time bounds from existing scan metadata. | No additional catalog lookup identified in the conversion. Warm zero-catalog execution remains unverified. |
| Oracle distributed execution | `oracle/tail_discovery.rs:269–290,331–357,460–518` retains local and remote tail discovery. `oracle/analytical/execution.rs:825–906` adds profile snapshot ownership around the existing fold. | No new database, Vault or object-storage operation identified in snapshot handling. |
| Query transport | `query/service.rs:309–347,414–491,531–583` dispatches queries, settles available frames and revalidates authority while streaming. | Permission checks are sanctioned. Exact check counts and cancellation timing require execution. |
| Public Bifrost ingress | Gate invokes the tenant budget callback bound at `boot/mod.rs:1088`. `components/tenant_policy/mod.rs:469–482` routes it through the shared budget cache. | Imported console behavior with a shared cold PostgreSQL read. Warm admission evidence remains outstanding. |
| Scribe append | Existing admission clock, WAL synchronization and PostgreSQL group-fence acknowledgement remain. `scribe/ingressor.rs` is not an owner. The observer is invoked in `scribe/ingress.rs:787–813`. | Existing append acknowledgement is sanctioned. INV-04 identifies an additional preparation traversal. |
| Scribe explicit flush | `scribe/mod.rs:2829–2830` adds shard drain and committed-retirement waits before residue publication. `shards.rs:2848–2856` waits for cleanup completion. | Additional wait on explicit flush. Inspected callers are test, qualification and explicit benchmark-control paths. Ordinary append acknowledgement does not call it. |
| Scribe publication and usage | `claim_publication.rs:531–538` awaits usage delivery. `components/usage/projector.rs:62–84` waits for reservation and acknowledgement within the 30-second budget. | Background durability wait explicitly required by `bifrost-design.md:1373–1382`. |
| Audit | Permission decisions continue staging on the process Scribe outbox. The new scheduling lane applies to `UsageDelivery`. | No synchronous audit durability wait identified. |
| Verification evidence | Execution evidence retains asynchronous staging. Hashed-lane numbering and pull-request-history isolation remain intact. | No additional per-execution external wait identified in the inspected staging changes. |
| Forge maintenance | Expiration discovery, catalog reads, object manifests, fenced commits and cleanup run in maintenance workers. | Background operations outside caller-waiting paths. Automatic bulk orphan cleanup remains disabled. |

**Wait-audit result:** No new unsanctioned external wait was conclusively identified on the inspected production hot paths. The assessment does not establish warm statement counts, cancellation behavior or complete deployment equivalence.

The pre-publication flush wait is real and scoped to explicit flush. INV-04 concerns preparation CPU and allocation work. INV-07 prevents carrying forward incoming performance and behavioral evidence without checking dependency equivalence.

## 4. Proposed Findings

### INV-01 — Direct publication recovery can permanently omit an accepted usage delivery

**Classification:** `INCORRECT`

**Provenance:** Console A behavior carried into the extracted Scribe implementation.

**Requirement / authority**

- `architecture/bifrost-design.md:1373–1382` requires durable usage summaries, deterministic delivery, acknowledgement before retirement and recovery of outstanding accounting work.
- `changes/active/platform-console/spec.md:140`, BILL-1, requires accepted logical bytes to be counted once.
- Build-cycle plan §§2.4 and 11 require preservation of usage accounting and recovery.

**Exact locations**

- `crates/vala/bifrost-ingest/src/scribe/staging_runtime.rs:1004–1008,1037–1057,1171`
- `crates/vala/bifrost-ingest/src/scribe/claim_publication.rs:441–484,517–565`
- `crates/vala/bifrost-ingest/src/scribe/persistence.rs:1794–1801,1875–1885,2063–2080`
- `crates/vala/bifrost-ingest/src/scribe/file_list_writer.rs:524`
- `crates/vala/bifrost-ingest/src/scribe/hot_stage.rs:1278–1299,1333–1351`
- `crates/wyrd/wyrd-server/src/boot/mod.rs:763,980–985`

**Starting conditions and trigger**

1. A tenant submits metered rows forming a generation eligible for direct publication.
2. Scribe persists the direct claim and publication manifest containing its usage summary.
3. The fenced file-list publication commits.
4. The process terminates before the usage delivery receives durable acknowledgement.
5. A replacement Scribe starts against the same volume and PostgreSQL state.

**Expected behavior**

Recovery retains the outstanding usage obligation and submits the same deterministic delivery exactly once while suppressing duplicate publication of the original data.

**Actual behavior**

Normal retirement emits usage before committing the claim record. Startup publication reconciliation replays the file-list publication and removes the publication manifest. The file-list writer discards the supplied usage argument.

Direct-claim recovery treats a reconciled publication as sufficient to retire the direct claim. Its facts contribute to the replay manifests, and its claim record is removed. No outstanding usage delivery remains available for the later emitter binding.

**Verbatim evidence**

Normal retirement in `claim_publication.rs:531–534`:

```rust
emitter
    .emit(key.tenant(), delivery_id, combined)
    .await
    .map_err(|error| ScribeError::Internal {
```

Recovery in `persistence.rs:1875–1883`:

```rust
match reconciler
    .publish(&publication.rows, publication.usage.as_ref())
    .await
{
    ScribePublicationOutcome::Committed(_) => {
        self.staging
            .cleanup_publication(&publication.logical_identity)
            .await?;
```

The underlying writer in `file_list_writer.rs:524`:

```rust
let _ = usage;
```

Direct-claim recovery in `hot_stage.rs:1287–1299`:

```rust
if record.commit.is_some()
    || reconciled.contains(
        &crate::scribe::persistence::ScribeStageMover::publication_identity(
            &direct.object_base,
        ),
    )
{
    published_direct.push((direct_key, direct.facts.clone()));
} else {
    direct_floors.push(direct.facts.member());
}
retired.push((claim, record.members()));
```

The retirement loop removes the record:

```rust
for (claim, _) in retired {
    remove_file(&directory.join(claim_record_name(claim))).await?;
}
```

**Consequence**

Acknowledged data remains published while the corresponding usage contribution disappears. The delivery fence cannot recover a delivery that is never attempted. The recovered usage watermark can also cease reporting the outstanding obligation.

**Smallest testable correction**

Retain the direct claim's durable usage obligation until its deterministic delivery receives acknowledgement. Reuse the existing claim publication and usage emission owners. Preserve file-list reconciliation, WAL replay suppression and startup before the emitter is available.

Do not introduce a PostgreSQL accounting queue or make ordinary append acknowledgement wait for accounting.

Interrupt a real direct claim after file-list commit and before usage acknowledgement. Restart against the same volume and database. Verify original data once, usage once, unchanged delivery identity and no additional contribution after another restart. Repeat with interruption after usage acknowledgement but before claim retirement.

### INV-02 — Internal usage deliveries bypass the full memtable ceiling

**Classification:** `REGRESSION`

**Provenance:** Introduced by the merge. Both parents enforce full-budget refusal without this exception.

**Requirement / authority**

`architecture/bifrost-design.md:959–975` defines the pod-wide memtable ceiling, includes writable and frozen memory, and requires retryable pressure at full capacity. Build-cycle plan §11 preserves ingress budgets.

**Exact locations**

- `crates/vala/bifrost-ingest/src/scribe/ingress.rs:463–479,1104–1135,1592–1625`
- `crates/wyrd/wyrd-server/src/scribe_outbox.rs:158–164,2512`
- `crates/wyrd/wyrd-server/src/components/usage/projector.rs:51–84`

**Starting conditions and trigger**

Active and immutable Scribe memory equals the configured memtable budget. An internal usage delivery arrives while the global governor retains sufficient remaining capacity for that delivery.

**Expected behavior**

The configured budget remains effective. Pressure relief makes progress within the authorized memory boundary.

**Actual behavior**

Scribe requests a pressure seal and then returns success for the usage table before evaluating full-budget refusal. Global memory and ordinary admission checks still apply.

**Verbatim evidence**

`ingress.rs:1122–1133`:

```rust
self.request_pressure_seal();
// Internal usage-accounting deliveries unblock retirement of sealed
// immutable generations that are releasing memtable capacity; refusing
// them at the full-budget threshold deadlocks pressure relief.
if table.namespace == BifrostNamespace::Audit && table.name == UsageHourlyTable::NAME {
    return Ok(());
}
if !self.geometry.memtable_budget_full(writable) {
    return Ok(());
}
```

The changed test explicitly requires the exception:

```rust
scribe
    .refuse_at_memtable_budget(&usage)
    .expect("internal usage deliveries bypass full-budget refusal to unblock retirement");
```

**Consequence**

Scribe can admit usage data after exhausting its declared memtable ceiling while ordinary tables continue receiving retryable refusals. The exception contains no independent bound tied to the accounting work required for pressure relief.

The evidence establishes a ceiling violation. Public Gate restrictions and the global governor remain active. Unbounded process growth, inevitable OOM and externally accessible arbitrary-table bypass were not established.

**Smallest testable correction**

Restore full-budget enforcement and resolve accounting progress through bounded operation within the authorized budget. Reuse existing pressure-seal, durable-custody and outbox mechanisms.

Any additional allowance beyond the declared ceiling requires an explicit architecture decision.

Exercise real usage delivery under pressure. Verify bounded active-plus-immutable ownership, ordinary retryable refusal, exactly-once accounting and recovery of ordinary admission without an unrelated timer.

### INV-03 — Successful Q23 late materialization reports zero TopK output rows

**Classification:** `INCORRECT`

**Provenance:** The merge adds standard output-row registration and Oracle consumption to an execution path with an existing specialized early return.

**Requirement / authority**

- `architecture/bifrost-design.md:2464–2469` requires executed scan evidence when available.
- Build-cycle plan §§2.4 and 11 preserve Oracle behavior and cost evidence.
- `bifrost-oracle/src/oracle/exec.rs:360–363` defines local physical-row observations using scan output metrics.

**Exact locations**

- `crates/vala/bifrost-execution/src/fused/top_k_scan.rs:454–461,659–748`
- `crates/vala/bifrost-execution/src/fused/top_k_scan/execution.rs:64–94,1664–1696,1890–1906,1960–1974,2022`
- `crates/vala/bifrost-oracle/src/oracle/exec.rs:150–158,385–431,497–501`

**Starting conditions and trigger**

Execute a fused Vortex TopK query with a predicate, one sort key, a supported deferred payload and the Q23 specialized gather shape. At least one winner remains after `OFFSET`.

**Expected behavior**

The successful scan reports its nonzero emitted row count through `output_rows`. Oracle observes that count consistently across successful payload paths.

**Actual behavior**

Every run creates the metric. Direct emission and ordinary gathering settle it. The Q23 branch returns the specialized result without invoking settlement.

**Verbatim evidence**

`top_k_scan/execution.rs:80–81`:

```rust
fn record_v2_settled(&self, emitted_rows: usize) {
    self.output_rows.add(emitted_rows);
```

Specialized branch:

```rust
if let Some(q23) = q23_plan {
    let env2 = (object_store, pool, target_partitions, attempt_cancel, phase2_cancel);
    return execute_q23_late_mat_gather(
        spec,
        q23,
        (plan, phase2_handles),
        q23_sort_col,
        phase2_res,
        env2,
        run_metrics,
    )
    .await;
}
```

Specialized completion:

```rust
finish_q23_batches(&spec.output_schema, &q23, sort_col, payload_arr, phase2_res)
```

Ordinary completion:

```rust
let result = accum.finish(spec)?;
run_metrics.record_v2_settled(result.total_rows());
Ok(result)
```

Oracle registration:

```rust
if let Some(top_k) = plan.downcast_ref::<super::fused::VortexTopKScanExec>() {
    Self::record_file_scan_config(top_k.file_scan_config(), local_metrics, stats);
    if local_metrics {
        stats.physical_metrics.push(top_k.metrics_set().clone());
    }
}
```

**Consequence**

A supported query can return rows while its standard scan output metric remains zero. Oracle then receives incorrect local row evidence.

The counter measures rows produced after TopK selection. It does not represent all Phase 1 input rows. Zero-fetch and empty-schedule paths legitimately retain zero. Cancelled or failed executions do not produce a successful settled result.

**Smallest testable correction**

Route successful payload-gather results through one settlement point. Preserve existing diagnostics and avoid duplicate settlement.

Test specialized gathering, generic gathering, direct emission, nonzero offset, empty results and cancellation. Compare the metric against independently collected output batches. Exercise Oracle folding and disabled diagnostics.

### INV-04 — Ingress metering adds a full value traversal before durable append

**Classification:** `VIOLATION`

**Provenance:** Existing console A implementation carried into the extracted engine.

**Requirement / authority**

`architecture/bifrost-design.md:1360–1373` assigns canonical metering to the persistence CPU lane for frozen generations and states:

> The append path gains no traversal, lock, send, WAL field, SQL or wait.

**Exact locations**

- `crates/vala/bifrost-ingest/src/scribe/preprocess.rs:589,631–650`
- `crates/vala/bifrost-ingest/src/scribe/ingress.rs:765–789`
- `crates/vala/bifrost-storage/src/usage.rs:263–300,310–327,335–352`
- `crates/vala/bifrost-ingest/src/scribe/member_stager.rs:250`
- `crates/vala/bifrost-ingest/src/scribe/staging_runtime.rs:1037–1047`

**Starting conditions and trigger**

A tenant appends metered data containing ordinary and Variant columns through Scribe's preparation path.

**Expected behavior**

Canonical usage computation follows the authorized persistence lifecycle without an additional full-value traversal before append acknowledgement.

**Actual behavior**

Preparation calls the canonical meter for every eligible materialized slice. The meter allocates per-row size storage, traverses columns and values, and can reconstruct Variant JSON.

**Verbatim evidence**

`preprocess.rs:631–635`:

```rust
let metered_bytes = if crate::usage::usage_source(tenant, &table).is_some() {
    let PreparedSliceSet::Materialized(materialized) = &mut slices;
    let mut total_bytes = 0_u64;
    for slice in materialized.iter_mut() {
        match crate::usage::meter_rows(tenant, &table, std::slice::from_ref(&slice.rows)) {
```

`usage.rs:272–275`:

```rust
for batch in batches {
    let hours = ingestion_hours(batch)?;
    let mut sizes = vec![0_u64; batch.num_rows()];
    for (field, column) in batch.schema_ref().fields().iter().zip(batch.columns()) {
```

Variant conversion:

```rust
let json =
    parquet_variant_compute::variant_to_json(&logical).map_err(|error| error.to_string())?;
```

Durable completion follows preparation:

```rust
let metered_bytes = prepared.metered_bytes;
let completion = self.send_and_await_durable(prepared, durable_rx).await?;
self.record_ingress_usage(tenant, receipt_micros, metered_bytes, &completion);
```

**Consequence**

Metered writes incur additional work proportional to their values before acknowledgement. Variant-heavy writes can incur reconstruction and JSON conversion during preparation.

**Smallest testable correction**

Restore canonical accounting ownership while preserving real-time ingress-budget measurement and first-commit semantics. Reuse the persistence-side metering already available for frozen and recovered data.

If exact real-time accounting requires changing the append-traversal prohibition, obtain an explicit architecture decision.

Verify ordinary, Variant, replayed and duplicate deliveries. Establish exact persistence accounting and the absence of an additional full-value traversal solely for usage.

### INV-05 — Usage summaries discard original acceptance instants

**Classification:** `INCORRECT`

**Provenance:** Carried forward from console A.

**Requirement / authority**

- `architecture/bifrost-design.md:1364` requires preservation of acceptance time per distinct delivery for intra-hour price and grant changes.
- `changes/active/platform-console/spec.md:140`, BILL-1, requires original acceptance-time accounting.

**Exact locations**

- `crates/vala/bifrost-storage/src/usage.rs:118–141,175–194,263–300,310–327`
- `crates/wyrd/wyrd-server/src/components/usage/projector.rs:104–132`
- `crates/wyrd/wyrd-server/src/components/usage/service.rs:539–554`
- `crates/vala/bifrost-storage/src/tables/audit/usage_hourly.rs`

**Starting conditions and trigger**

Two distinct deliveries for the same tenant and source occur in the same UTC hour on opposite sides of an intra-hour price or grant boundary. Their generations are combined for publication.

**Expected behavior**

The durable accounting record preserves enough information to associate each accepted contribution with the applicable price or grant.

**Actual behavior**

The meter truncates ingestion timestamps to UTC hours before aggregation. Summary combination uses hour and source. The emitted record carries the publication delivery identity and hourly totals.

**Verbatim evidence**

`usage.rs:323–327`:

```rust
Ok(times
    .values()
    .iter()
    .map(|micros| micros.div_euclid(HOUR_MICROS) * HOUR_MICROS)
    .collect())
```

Summary combination:

```rust
keyed.add(entry.hour_start_micros, entry.source, |sum| {
```

Projector encoding:

```rust
TimestampMicrosecondArray::from_iter_values(
    summary.entries.iter().map(|entry| entry.hour_start_micros),
)
```

Usage consumption:

```rust
FROM (SELECT DISTINCT delivery_id, hour_start, source, bytes_delta, \
rows_delta, object_count_delta FROM {USAGE_HOURLY_TABLE} \
```

**Consequence**

Hourly totals can be correct while allocation across an intra-hour transition is unrecoverable. The publication delivery identifier cannot reconstruct the acceptance times of combined contributions.

**Smallest testable correction**

Preserve the required acceptance-time distinction across metering, combination, claim recovery and consumption. Retain deterministic retry identities and the exclusion of compaction from usage accounting.

Any physical-schema, wire or migration decision must follow its owning approval process. The build-cycle plan supplies no additional SQL migration authority.

Verify same-source deliveries on opposite sides of an intra-hour boundary, including combination, replay and independent identical resubmission. Assert the aggregate total and its allocation across the boundary.

### INV-06 — Integrated runtime and cost-contract proof is missing

**Classification:** `EVIDENCE_GAP`

**Requirement / authority**

- Build-cycle plan §§2.4 and 11.
- `AGENTS.md`, Testing, particularly falsifiable journey proof and statement-count budgets.
- `$wyrd-task-review`, Shared review procedure, step 4.

**Exact locations**

- Candidate identities in §1.
- `crates/vala/bifrost-ingest/src/scribe/ingress.rs:1592–1625`
- `crates/vala/bifrost-ingest/src/scribe/hot_stage.rs:1992–2093`
- `crates/vala/bifrost-oracle/src/oracle/exec/tests.rs:1443–1495`
- `crates/vala/bifrost-oracle/src/oracle/live/tests.rs`
- `crates/wyrd/wyrd-testing/tests/bifrost/scribe/usage.rs:120–210`
- `crates/vala/bifrost-oracle/tests/integration/forge/orphan_cleanup.rs:1847–2057`

**Starting conditions and trigger**

The candidate changes admission, usage publication, recovery, metric registration, planning, maintenance scheduling, transport wiring and the Arrow dependency revision.

**Expected behavior**

Candidate-bound execution evidence establishes the prescribed Bifrost selections, recovery boundaries, warm statement-count controls and selected-case equivalence.

**Actual evidence available**

The supplied incoming result establishes a different source and dependency identity. Candidate-bound execution results were unavailable.

Several existing assertions cover narrower observations:

- The memtable unit test explicitly expects the new usage exception.
- Direct-claim recovery tests establish WAL range folding without independently proving durable accounting delivery.
- Existing pruning assertions read DataFusion's `files_ranges_pruned_statistics` directly. They cannot independently establish the new Oracle per-file fold.
- The usage journey verifies eventual accounting and repeated projection without establishing the direct-publication interruption in INV-01.

**Verbatim evidence**

Build-cycle plan §2.4:

> Exercise `mise run verify:bifrost:rust` and `mise run verify:bifrost:cost-contracts:fast`, preserving their selected cases and the full acceptance lanes.

Build-cycle plan §11:

> With listeners connected, warm direct verification issues zero PostgreSQL statements and a warm Oracle read issues zero catalog statements. Show that the same probes count a real lookup.

**Consequence**

Incoming verification and the presence of test source cannot establish preservation of the integrated candidate's admission, query, recovery, lifecycle and cost contracts.

**Smallest testable correction**

Supply execution evidence against the corrected, pinned candidate:

1. `mise run verify:bifrost:rust` and `mise run verify:bifrost:cost-contracts:fast`, including selected-case equivalence.
2. Focused direct-publication recovery, full-budget pressure, usage acknowledgement and restart journeys.
3. TopK specialized and ordinary execution with independent result and metric assertions.
4. Warm Oracle and direct verification statement captures with real lookup positive controls.
5. Relevant lifecycle, transport, disconnect, authorization, Forge expiration, compaction and disabled-default orphan cleanup journeys.
6. The §2.5 publication-lock and post-wait deadline database behavior.

Preserve the full acceptance lanes for integrated change review. This finding introduces no benchmark requirement.

### INV-07 — The candidate replaces the approved Arrow fork revision

**Classification:** `VIOLATION`

**Provenance:** Candidate dependency resolution differs from the incoming Vortex revision explicitly required by the active plan.

**Requirement / authority**

`changes/active/platform-console/design/rust-build-cycle-plan.md:257–300`, §2.4, requires preservation of all six incoming local Git sources and full revisions. The listed Arrow revision begins `9924758fdc4d`.

**Exact locations**

- `Cargo.toml:377` onward, Arrow dependency declarations.
- `Cargo.lock:312` onward, 20 Arrow package source entries.
- Incoming `4eb345e781d51cf0c6b5f3f1aa1940d62846309e:Cargo.toml`.
- Local repository `/home/thorrester/Documents/GitHub/arrow-rs`.

**Starting conditions and trigger**

Cargo resolves the integrated candidate using its root manifest and lockfile. Bifrost's Arrow-dependent storage, execution and query owners consume the resolved dependency.

**Expected behavior**

The integrated candidate resolves the same approved Arrow commit as incoming Vortex:

```text
9924758fdc4d94e7bf12d4de99f01d623a28fcba
```

**Actual behavior**

The root manifest and all 20 Arrow lockfile entries resolve:

```text
f45d930c50c2513d5a2245cea46b826230536240
```

Both commit objects exist locally. The candidate revision is a subsequent commit containing Arrow casting changes. The local Git history identifies the change as `Port Arrow C++ 24.0.0 safe cast policy onto Arrow 60.2.0`.

**Verbatim evidence**

Build-cycle plan §2.4:

> Keep all six `file:///home/thorrester/Documents/GitHub/<fork>` Git sources and revisions, including iceberg-compaction’s nested iceberg-rust dependency.

Incoming manifest:

```toml
arrow = { git = "file:///home/thorrester/Documents/GitHub/arrow-rs", rev = "9924758fdc4d94e7bf12d4de99f01d623a28fcba" }
```

Candidate `Cargo.toml:377`:

```toml
arrow = { git = "file:///home/thorrester/Documents/GitHub/arrow-rs", rev = "f45d930c50c2513d5a2245cea46b826230536240" }
```

Candidate `Cargo.lock:312`:

```toml
source = "git+file:///home/thorrester/Documents/GitHub/arrow-rs?rev=f45d930c50c2513d5a2245cea46b826230536240#f45d930c50c2513d5a2245cea46b826230536240"
```

The local revision comparison reports:

```text
16 files changed, 6535 insertions(+), 139 deletions(-)
```

**Consequence**

The candidate changes a foundational execution dependency outside the approved merge revision set. The incoming branch's successful verification cannot establish equivalent casting semantics or execution behavior under this replacement.

The evidence establishes a revision violation. It does not establish that a particular query returns an incorrect result.

**Smallest testable correction**

Restore the approved Arrow revision across the owning root manifest and regenerate the lock through Cargo, preserving unrelated pins and all six required local Git URLs.

If retaining the later casting change is intentional, obtain explicit approval to revise the dependency decision and provide equivalence evidence for the affected behavior before relying on incoming verification.

Compare the complete resolved Git URLs and revisions against the approved source set. Run the prescribed locked fetch, isolated build and targeted Bifrost verification against that exact dependency graph.

The repeated portability warnings require no conversion to remote URLs under the current plan.

## 5. Verification Limits

- The review used the requested read-only sandbox. No files were modified. No build, test, benchmark, database mutation or migration was executed.
- Candidate checksums were verified before and after inspection. All six local candidate dependency commit objects were checked. The approved incoming Arrow object was also confirmed available.
- Source inspection included both parent comparisons, the common ancestor's console deltas, the three untracked modules and the identified dependency divergence.
- The breadth of the server and extracted-engine diffs exceeds what this specialist independently established line by line. Complete hunk-level coverage of every changed server handler, storage table and Oracle optimization remains unverified.
- No independent runtime proof was obtained for warm zero-statement reads, concurrent pressure, distributed cancellation, shutdown recovery, Arrow behavioral equivalence or integrated compaction and cleanup.
- Local Git portability warnings are covered by the explicit §2.4 exception. The different Arrow revision remains an independent finding.
- These are proposed specialist findings. Independent validation must adjudicate each finding, establish the applicable implementation scope for inherited accounting discrepancies and reconcile the outstanding coverage gaps.

**Specialist disposition:** `FIX_REQUIRED`. The merge-specific admission exception, incomplete TopK accounting and unauthorized Arrow revision prevent acceptance. Direct-claim recovery also requires correction before the integrated usage guarantee can be accepted. Any change to settled durability, memory or accounting boundaries requires the corresponding authority decision.