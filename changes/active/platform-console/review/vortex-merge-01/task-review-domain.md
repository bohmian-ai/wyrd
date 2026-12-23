# Domain review — Vortex merge 01

## 1. Metadata & Boundary Scope

**Reviewer** `domain-rev`  
**Review type** Independent candidate discovery  
**Specialist disposition** `BLOCKED` — incomplete security coverage, with three proposed SQL evidence gaps requiring independent validation.

| Identity | Verified value |
|---|---|
| Repository | `/home/thorrester/orca/workspaces/wyrd/platform-con` |
| Candidate | `WORKING_TREE`, merge in progress |
| Console A | `f9eac4dfec681a92c44c141a2ddaf6ea19a9e577` |
| Incoming Vortex | `4eb345e781d51cf0c6b5f3f1aa1940d62846309e` |
| SHA-256 of `git diff HEAD` | `a6a6018c8c7031d1b69926c5493fde3ae1f5f8d35283a50ee9b4d48400a9054c` |
| SHA-256 of `git diff MERGE_HEAD` | `6ae121ce4cfb4e1fac5bfd47b8fbc7d2e4557a2adfd0b47aa376c485d083e671` |

Both tracked diff checksums matched the supplied identities on initial inspection and recheck. The working tree also contains three untracked Rust source files outside the publication migration and its SQL integration tests. Their observed SHA-256 values are recorded below because the supplied tracked diff checksums exclude them.

| Untracked source | SHA-256 |
|---|---|
| `crates/vala/bifrost-oracle/src/oracle/live/tests.rs` | `1a8f443212a071c100bdd89801e009408420463411f240a4cd80774e04f216aa` |
| `crates/vala/bifrost-oracle/src/oracle/profile/document.rs` | `77411d3ec8a7d3e47049e4bea8c56c507a8b8cc21794b67d86fdd4b379fcf101` |
| `crates/vala/bifrost-storage/src/tables/expiration_tests.rs` | `06fe2904d99b41107688ca4694a195b34d9ea40b6c5dde145d31f3acbcb940c4` |

### Governing authority

- [Security posture](../../../../../architecture/wyrd-security-posture.md), particularly approval requirements, explicit execution access and the built-in role matrix.
- [Wyrd design](../../../../../architecture/wyrd-design.md), particularly recording and eventual consistency and MCP operation discovery.
- [Platform console revision 5](../../spec.md), ADM-1, and the [TASK-002 remediation verdict](../task-002-04/verdict.md).
- [Rust build architecture and cycle-time plan](../../design/rust-build-cycle-plan.md), §§2.4, 2.5 and 11.
- [Bulk orphan cleanup specification](../../../bifrost-vortex-nextgen-olap/specs/phase1-2-bulk-orphan-cleanup.md), OC-3.
- Repository `AGENTS.md`, testing guidance, maintainer guidance and the candidate review procedure.

The completed portion covers migration identity and ownership, publication implementation, PostgreSQL test construction, publication fencing and the recorded contract changes. The assigned authorization-bypass and vulnerability assessment remains outside this report's completed coverage. No security acceptance conclusion follows from the SQL observations.

## 2. Security, Tenancy & SQL Migration Coverage Table

`PASS` denotes a directly verified structural property. Runtime requirements without adequate execution evidence remain open.

| Requirement or boundary | Source and test location | Result |
|---|---|---|
| Both immutable parent identities and tracked candidate checksums | Git object identities and repeated working-tree diff checksums | PASS |
| Exact approved publication migration | `crates/vala/vala-sql/migrations/20261029000000_bifrost_snapshot_publication.sql`, incoming and working-tree Git blob `5a45bcca620575043a02c4ddbce99be3f69b94a3` | PASS |
| Preserve both parents' migrations without additional SQL migration changes | Repository-wide migration diffs against both parents | PASS |
| OC-3 publication-only approval, date, revision, file, blob and both functions | `phase1-2-bulk-orphan-cleanup.md:94–100`, build plan §2.5 | PASS |
| Automatic bulk orphan cleanup remains disabled by default | `crates/vala/bifrost-forge/src/forge/compact.rs:168–171,207`, `gc.rs:652–666` | PASS |
| Ordered maintenance and catalog locks in one transaction | Publication migration `:35–55`, `olap_catalog.rs:238–261` | PASS |
| PostgreSQL deadline evaluated in a separate statement following lock acquisition | Publication migration `:124–127`, `olap_catalog.rs:242–261` | PASS |
| Production catalog publication passes the pinned identity, deadline and expected location | `bifrost-oracle/src/bulk/commit.rs:253–270`, `bifrost-storage/src/catalog/bifrost_catalog.rs:1064–1110` | PASS |
| Empty database and actual console-A upgrade migration execution | `vala-sql/tests/integration/pg_migration.rs:20–44,239–276`, `wyrd-dev-fixtures/src/pg.rs:482–542` | FAIL — DOM-01 |
| Valid publication, stale version, stale pointer and persisted before/after observations | `pg_migration.rs:346–469,525–550` | FAIL — DOM-02 |
| Deadline crossed while publication is demonstrably blocked, with ordered locks | `pg_migration.rs:471–526`, `bifrost-oracle/tests/integration/forge/orphan_cleanup.rs:2730–2822` | FAIL — DOM-03 |
| Same logical table in two tenants, independent persisted results | `pg_migration.rs:278–304,346–403,425–427,447–448,468–469,525–550` | UNRESOLVED — assertions present, execution unverified |
| Real catalog writer exercised for the integrated §2.5 cases | `bifrost_catalog.rs:1064–1110`, `pg_migration.rs:410–425,431–446,452–467,497–512,533–548` | UNRESOLVED — SQL owner exercised directly in test source, production writer execution unverified |
| Explicit `APPROVER` operation and preserved TASK-002 grant semantics | `builtin_roles.rs:88–94,269–276`, security posture `:198–205,958–964,1143–1151`, console spec `:118–120` | UNRESOLVED |
| Execution-read consumers, retained-parent authorization and approval scope | Security posture `:198–205,958–964`, TASK-002 verdict | UNRESOLVED |
| Tenant mounts, authentication extractors, middleware, query, scheduled work, gRPC and verification | Assigned `wyrd-server` and `wyrd-auth` paths | UNRESOLVED |
| Audit staging and permission-decision commit boundaries | `architecture/wyrd-design.md:310–322`, `AGENTS.md`, plan §11 | UNRESOLVED |
| MCP discovery, authorization and negative journeys | `wyrd-mcp/tests/bifrost/mcp/{analytics,discovery,query,usage,verification}.rs`, Wyrd design `:2587–2595` | UNRESOLVED |
| Bifrost and SDK tenant, refusal and recovery journeys | Assigned `wyrd-testing/tests/bifrost` and `wyrd-sdk-rust/tests/integration` paths | UNRESOLVED |
| §11 integration selections, positive controls, wait accounting and gate results | Build plan `:1942–1997` | UNRESOLVED |

### Verified migration observations

Against console A, the repository-wide migration diff contains exactly one addition, `20261029000000_bifrost_snapshot_publication.sql`. Against incoming Vortex, the diff contains only the console migration additions, comprising 11 `vala-sql` migrations and 21 `wyrd-sql` migrations. Neither comparison reported migration modifications, deletions or renames.

The incoming and working-tree publication files independently resolve to the approved Git blob. Both approved functions are present.

The SQL owner acquires maintenance authority `FOR SHARE` before the catalog reference `FOR UPDATE`. The Rust binding awaits the first statement and issues the publication statement through the same `TenantConn` transaction. The latter evaluates `pg_catalog.statement_timestamp()`, checks the current definition version, and performs the expected-location conditional update. The production catalog writer forwards the original deadline and commits a successful publication after announcing the cut change.

OC-3 records the exact requested approval. The Forge default sets `enable_bulk_orphan_gc: false`, and the automatic bulk scan remains conditional on that setting.

These observations support retaining the approved migration unchanged. The findings below concern the required proof.

## 3. Proposed Findings

### DOM-01 — Fresh installation and actual console-A upgrade remain unproven

**Classification** `EVIDENCE_GAP`

**Requirement and authority** Build plan §2.5, lines 331–337. The repository migrator must run against an empty database and a database migrated at console A with later migration numbers already applied. `AGENTS.md` requires mandatory journeys to fail explicitly when prerequisites are absent.

**Locations**

- `crates/vala/vala-sql/tests/integration/pg_migration.rs:20–44,239–276`
- `crates/shared/wyrd-dev-fixtures/src/pg.rs:482–542`
- `crates/vala/vala-sql/src/lib.rs:31–46,64–66`

**Starting conditions and trigger**

Install the integrated candidate on an empty repository PostgreSQL database. Separately, upgrade a database whose migration history was established by `f9eac4dfec681a92c44c141a2ddaf6ea19a9e577`, including its later migration numbers.

**Expected behavior**

Both real starting histories reach the integrated schema through the repository migration mechanism. The evidence establishes each starting history, demonstrates application of the approved migration, and verifies the resulting schema.

**Actual behavior and missing proof**

The existing idempotence test obtains a configured database without establishing that it is empty. It can also return successfully when configuration is unavailable.

The new upgrade case starts from the fixture's pre-migrated database, removes the two functions and their migration ledger entry, and reruns the candidate migrator. Its later-version assertion establishes that at least one later migration exists. It does not independently establish that the database was migrated by console A.

**Verbatim evidence**

`pg_migration.rs:21–23`

```rust
let Ok(dsns) = ResolvedDsns::from_env() else {
    return;
};
```

`pg_migration.rs:239–249`

```rust
let fixture = PgFixture::start().await.expect("fixture starts");
let pool = fixture.superuser_pool().expect("superuser pool");

// 1. Simulate a database migrated at console A (`f9eac4dfec`): later
//    migrations (`20261125..20261130`) are already applied, while
//    `20261029000000_bifrost_snapshot_publication.sql` has never run.
sqlx::raw_sql(
    "DROP FUNCTION vala.bifrost_lock_table_snapshot_publication(text, text); \
     DROP FUNCTION vala.bifrost_publish_table_snapshot(text, text, text, bigint, text, text, timestamptz); \
     DELETE FROM vala._sqlx_migrations WHERE version = 20261029000000;",
)
```

`pg_migration.rs:260–263`

```rust
assert!(
    later_count > 0,
    "upgrade test must have later console migrations already applied"
);
```

**Consequence**

The reconstructed fixture supplies useful evidence for inserting an older migration into an existing ledger. It does not establish both deployment histories explicitly required by the approved integration plan. A successful skip also cannot establish fresh-install behavior.

**Smallest testable correction**

Supply candidate-specific execution evidence for two isolated PostgreSQL databases using the existing repository migration mechanism. Establish one empty starting state and one migrated by the pinned console-A revision. Record the original ledger, integrated migration result and post-upgrade schema verification for each. Make missing prerequisites fail explicitly in the required selection. Retain the reconstructed fixture as supplemental coverage if useful. No migration change is required.

### DOM-02 — The stale-version case supplies a future version and omits the initial persisted-pointer observation

**Classification** `EVIDENCE_GAP`

**Requirement and authority** Build plan §2.5, lines 335–342. The publication journey must reject a stale version, distinguish an independently stale expected pointer, and check persisted pointers before and after each case.

**Locations**

- `crates/vala/vala-sql/tests/integration/pg_migration.rs:375–387,389–448,450–469`
- `crates/vala/vala-sql/migrations/20261029000000_bifrost_snapshot_publication.sql:130–151`
- `crates/vala/bifrost-oracle/src/bulk/mod.rs:621`
- `crates/wyrd/wyrd-server/tests/integration/pg_bifrost_bulk_load_journeys.rs:803–872`

**Starting conditions and trigger**

A writer pins a table definition, then a later definition becomes current while the expected metadata location remains valid. Publication reaches the SQL owner carrying the older pinned version.

**Expected behavior**

The SQL publication boundary rejects the older version with `Conflict`, independently of the expected-location predicate. Neither tenant's persisted metadata pointer changes. Before the first publication, both original persisted locations are observed through the same independent read mechanism used after settlement.

**Actual behavior and missing proof**

The fixture inserts only table version `1`. Its purported stale-version publication supplies `2`. This is an unknown future version. The assertion would also pass for an implementation that rejected versions greater than the current version while accepting obsolete versions.

The existing HTTP stale-version journey exercises the earlier request validation boundary. It does not replace the publication-time definition fence after a valid admission.

The first independent pointer reads occur after the valid publication has committed. Subsequent cases reuse observations from their predecessor, which does cover their unchanged starting state. The initial persisted state remains unobserved.

**Verbatim evidence**

`pg_migration.rs:375–379`

```rust
sqlx::query(
    "INSERT INTO iceberg_catalog.iceberg_table_versions \
     (catalog_name, table_namespace, table_name, table_uuid, table_version, metadata_location) \
     VALUES ('wyrd-redux', $1, $2, $3, 1, $4)",
)
```

`pg_migration.rs:429–440`

```rust
// 3b. Stale table_version returns Conflict; neither pointer changes.
let mut conn = vala.tenant_conn(tenant_a).await.expect("tenant A conn");
let stale_ver = publish_snapshot(
    &mut conn,
    PublishSnapshotParams {
        namespace_name: ns_logical,
        table_name,
        table_uuid: &uuid_a,
        table_version: 2,
        expected_location: &loc_a_1,
        published_location: &loc_a_2,
        publication_deadline: Some(valid_deadline),
```

`pg_migration.rs:424–427`

```rust
assert_eq!(outcome, PublishSnapshotOutcome::Published);
conn.commit().await.expect("commit valid publish");
assert_eq!(read_pointer(tenant_a).await, loc_a_1);
assert_eq!(read_pointer(tenant_b).await, loc_b_0);
```

**Consequence**

The required obsolete-definition scenario could regress while the new SQL integration assertion remains green. The test also falls short of the expressly required initial persisted-state observation.

**Smallest testable correction**

Read both original pointers before publication. Establish a genuinely newer current table version while retaining the expected location, then submit the older pinned version through the publication owner. Assert `Conflict` and both persisted pointers after transaction settlement. Use the current version for the separate stale-location and deadline cases so each rejection isolates its intended predicate.

### DOM-03 — The deadline case does not establish that publication entered the lock wait before expiry

**Classification** `EVIDENCE_GAP`

**Requirement and authority** Build plan §2.5, lines 326–342, OC-3 lines 70–87, and §11's requirement for effective positive controls. Publication must acquire maintenance authority before the catalog reference and evaluate PostgreSQL time after the actual wait.

**Locations**

- `crates/vala/vala-sql/tests/integration/pg_migration.rs:471–526`
- `crates/vala/bifrost-oracle/tests/integration/forge/orphan_cleanup.rs:2730–2822`
- `crates/vala/vala-sql/src/queries/olap_catalog.rs:238–261`
- `crates/vala/vala-sql/migrations/20261029000000_bifrost_snapshot_publication.sql:35–55,124–127`

**Starting conditions and trigger**

Maintenance holds the exclusive authority lock. A publication with a still-valid PostgreSQL deadline begins and must wait for that authority. PostgreSQL time passes the deadline before maintenance releases the lock.

**Expected behavior**

The evidence establishes that the publisher was blocked while the deadline was valid, that expiry occurred during the observed wait, and that publication returned `Expired` without advancing either persisted pointer. The order-sensitive evidence distinguishes maintenance-first acquisition from a reversed order.

**Actual behavior and missing proof**

The new migration test computes a 150 ms deadline, acquires maintenance authority, spawns a publisher, sleeps for 300 ms, and releases the authority. It never observes the publisher entering a lock wait. A delayed publisher can begin after expiry and yield the expected result without crossing the deadline under contention.

The existing Forge journey provides a stronger observation by identifying the publisher backend and polling `pg_locks`. It also checks the PostgreSQL clock before releasing maintenance. However, the inspected loop accepts an already-expired deadline at its first clock observation. Neither cited test establishes through its assertions that maintenance was acquired before the catalog reference under contention.

The migration and binding themselves implement the prescribed sequence. This finding concerns the sensitivity of the required executable proof.

**Verbatim evidence**

`pg_migration.rs:474–476`

```rust
let (_, short_deadline) = bulk_admission_window(&mut lock_conn, Duration::from_millis(150))
    .await
    .expect("short deadline");
```

`pg_migration.rs:515–524`

```rust
tokio::time::sleep(Duration::from_millis(300)).await;
drop(exclusive);
lock_conn.rollback().await.expect("release exclusive lock");

let expired = waiter.await.expect("waiter task joins");
assert_eq!(
    expired,
    PublishSnapshotOutcome::Expired,
    "post-wait statement_timestamp() must reject deadline crossed under held lock"
);
```

`orphan_cleanup.rs:2771–2779`

```rust
let blocked: i64 =
    sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE pid = $1 AND NOT granted")
        .bind(pub_pid)
        .fetch_one(fixture.operator_pool.pool())
        .await
        .expect("query pg_locks");
if blocked > 0 {
    break;
}
```

`orphan_cleanup.rs:2790–2797`

```rust
let expired: bool = sqlx::query_scalar("SELECT statement_timestamp() > $1")
    .bind(short_deadline)
    .fetch_one(fixture.operator_pool.pool())
    .await
    .expect("query PostgreSQL statement_timestamp() against short_deadline");
if expired {
    break;
}
```

**Consequence**

A successful `Expired` result alone cannot distinguish a post-wait decision from a publication that started after its deadline. A reversed lock acquisition sequence could also satisfy the migration test's final outcome assertions. These are the precise timing and ordering properties §2.5 requires the integration proof to protect.

**Smallest testable correction**

Reuse the existing Forge backend and PostgreSQL lock observations. Establish a positive observation of the publisher waiting on maintenance while PostgreSQL still reports the deadline as valid. Confirm the catalog reference remains available to an independent transaction during that initial wait, then observe PostgreSQL crossing the deadline before releasing maintenance. Retain bounded timeouts, the `Expired` assertion and both post-settlement pointer reads. Keep the approved SQL migration unchanged.

## 4. Verification Limits

- This was a read-only source and Git-object review. No files were modified, no PostgreSQL instance was provisioned, and no build, migration, journey or benchmark command was executed.
- No candidate-specific execution record establishing both §2.5 migration histories, the complete publication assertion set or the §11 integration selections was available in the inspected artifacts. Earlier TASK-002 evidence belongs to its recorded candidate.
- The built-in operation diff and governing role text were inspected. The complete authorization consumer, tenant-mount, authentication, audit and MCP security assessment was not performed. Those rows remain `UNRESOLVED`. This report makes no claim that the new `APPROVER` grant is either compliant or defective.
- The requested test diffs were sampled for changed discovery and refusal assertions. Full equivalence against both parents and execution of the affected negative journeys remain unverified.
- The three proposed findings concern evidence quality. No change to the approved SQL blob, durable contract or cleanup authorization is proposed.
- Independent validation is outstanding. The specialist report cannot establish candidate acceptance while required coverage remains unresolved.
