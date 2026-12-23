# Gate 3 publication and recovery specialist review

Wyrd `f86cfb400d43ad1cd409df52024b409753d6a48d...804ce12016f14cd72c8cf2c4f80ae8c2bea9e368`; Vortex `eb6d29917bb39d54629cf4759ab851e9bf5922c3...3c00e313d5899f68481240d7953f823089529244`. Reviewed the current range, original remediation revision 2, structural plan §Phase 2, packet G/S8/S9 and the cleanup draft. These are proposed findings for independent validation. No tests or benchmarks were rerun.

## Authority and migration scope

The maintainer selected age/reachability cleanup with a bounded bulk-write lifetime. The Phase 2 structural hard gate requires a bulk-load journey covering crash-before-commit orphan collection at lines 103–108. The normal Bifrost safety rules require preservation outside proven reference and active-writer absence, and PostgreSQL owns coordination timestamps. This establishes the recovery outcome and eligibility safety independently of the exact draft values. The pinned `architecture/bifrost-design.md:786–801` still declares a Forge-only orphan format owner, and `specs/phase1-2-bulk-orphan-cleanup.md:1–19,160–175` marks numerical policy, publisher mechanism and owner updates as draft. The final approver should record the exact policy and replacement of the former ownership text before acceptance.

The current handoff reports a direct maintainer instruction to edit the existing migration in place. That supersedes the draft's planned forward migration within its authorized scope. The implementation modifies a migration introduced on the experimental branch. An existing database with the pre-R2 version applied would fail the Vala checksum verification (`crates/vala/vala-sql/src/lib.rs:28–33,49–65`), which is required by the deployment flow (`architecture/operations/deployment-and-release.md:245–270`). A fresh candidate database installs the new SQL signatures. A pre-R2 binary's six-argument Boolean API is also absent on that fresh schema, which has the seven-argument Text function with a default. I found no committed requirement to upgrade already-applied, unreleased E1.5 experimental databases during Gate 3, and no evidence of such an upgrade. Treat fresh-schema as the demonstrated migration scope and do not claim compatibility with an existing E1.5 database or that a reverse application can reuse that schema. If the maintainer includes those databases in the supported rollout, preserve the old checksum and the prior callable surface as needed for the approved rollout rather than marking fresh migration proof sufficient.

## Positive source coverage

- `bulk/mod.rs:635–687,810–845` derives a shared PostgreSQL admission deadline before streaming and carries it into the existing catalog adapter. The local monotonic limit is an early stop and the database remains the final fence. `bulk/commit.rs:517–524,589–665` distinguishes expired and definite-conflict cases from an uncertain commit and preserves the lineage reconciliation branch.
- `vala-sql/src/queries/olap_catalog.rs:238–259` submits the lock and publication operations as separate SQL statements on one tenant connection. The migration uses `FOR SHARE` on tenant/table maintenance authority, locks the physical catalog row second and then uses `statement_timestamp()` for expiry before the ref swap. `catalog/bifrost_catalog.rs:1270–1297` commits the SQL CAS and cut notification in that transaction. `forge/orphan_gc.rs:1759–1794` takes the conflicting exclusive authority before loading references and holds it around the bounded delete operation.
- `forge/gc.rs:573–616` plans a distinct bounded bulk prefix and `forge/worker.rs:4084–4099,7680–7733` keeps prefix checking and cursor ownership in the existing path. `forge/orphan_gc.rs:247–289,1641–1689` checks the binding, scope, protection and fresh stat before a delete. The correctness of the bulk eligibility clock and identity are qualified below.

## Proposed blocking findings

### PUBLICATION-01 — INCORRECT bulk orphan age can advance with the maintenance host clock

**Authority.** AGENTS locked PostgreSQL coordination clock, Bifrost Design lines 2102–2113, selected bounded-write/reachability cleanup, G/S9 and OC-4 clock specification.

**Path.** Production `wyrd-server/src/boot/mod.rs:842–853` installs `ForgeClock::system()`, which calls `Utc::now()` (`forge/clock.rs:39–62`). Bulk `clean_orphans` supplies that clock to the cutoff constructor (`forge/gc.rs:595–615,708–729`); the worker passes both that host's current time and the planned cutoff into protection (`forge/worker.rs:7719–7732`, `forge/orphan_gc.rs:1245–1261,161–175`). No PostgreSQL clock fences either production bulk age decision. The existing test moves this host-clock abstraction rather than backdating object metadata against the production authoritative clock.

**Starting condition and consequence.** PostgreSQL and object storage clocks agree, an admitted writer has uploaded an early file and still has time to publish, and a separate maintenance host's UTC clock steps far enough forward. The planner/worker can classify that file as aged. The exclusive lock prevents the CAS during deletion, but the writer may acquire the lock afterward with a valid PostgreSQL deadline and publish a reference to the missing file. This needs no violation of the amendment's PostgreSQL-to-object-store clock margin.

**Closure.** Bind the bulk grace at the existing SQL/Forge planning boundary and derive one fixed cutoff from PostgreSQL. Use PostgreSQL-backed eligibility on fresh and resumed bulk batches, including prepared deletion replay. Continue to use backend modification time. Verify skew of the maintenance host cannot delete a file beneath the PostgreSQL cutoff, and preserve an actually aged unreferenced control. Keep the non-bulk owner unchanged.

### PUBLICATION-02 — MISSING production activation and suspension for bulk deletion

**Authority.** Selected bounded-write/reachability cleanup, Bifrost Design lines 2102–2113 (active or uncertain attempts are excluded), G and OC-6 rollout.

**Path.** `forge/compact.rs:168–174,192–204` declares a flag and defaults it to true. `wyrd-server/src/config.rs:327–376` rejects unknown keys and exposes no bulk enable setting. Production resolver (`boot/mod.rs:269–291,797–807`) inherits true; only test builds may replace the full Forge configuration. The planner and worker checks (`forge/gc.rs:595–616`, `forge/worker.rs:4084–4099,7690–7703`) therefore start enabled with the new binary.

**Starting condition and consequence.** During an upgrade an older admitted writer can stream for more than any grace and later publish its early file without the bounded protocol, or new maintenance must pause its bulk class during a known integrity incident. The deployed candidate has no class-level default-off, planned activation, or pause control. The flag demonstration sets a private fixture knob. It does not exercise normal role startup or provide an operations sequence.

**Closure.** Wire safe default-off and explicit activation/suspension through existing production Forge configuration at coordinator and executing worker boundaries, or supply an equally enforceable existing deployment boundary that keeps the candidate class inactive. At the existing operations owner, record drain/settle, activation, reverse rollback, and clock-incident pause/resume including the grace before resumption. Prove a production-composed inactive worker/coordinator does not prepare or delete bulk candidates while the existing Forge class continues; demonstrate activation after settlement. Settle active bulk work before any incompatible writer is restored.

### PUBLICATION-03 — INCORRECT candidate parser admits paths BulkIngest cannot emit

**Authority.** Packet G/OC-4 exact canonical output membership, Bifrost Design destructive effect scope, `bulk/writer.rs:124–149` and `catalog/layout.rs:1469–1484,1663–1670` formatter.

**Path and consequence.** `forge/orphan_gc.rs:327–395` rejects a failed date parse only for the wrong length, then accepts 14-character shape-only digits, including an impossible date or a daily partition at a nonmidnight hour. `Uuid::parse_str` accepts alternate UUID spellings. An ordinal such as `000001` passes despite the formatter emitting `00001`. A lookalike beneath the authorized table's bulk prefix can consequently be positively classified by lines 247–289 and physically deleted at 1677, despite never having been issued by the registered owner. Conversely the fixed length would exclude a legitimate extended-year start if that input is supported. The confirmed defect is deletion authorization for impossible or noncanonical keys.

**Closure.** Accept exactly the existing writer's output language, including its real canonical partition type and normalized UUID and ordinal representation. Prefer a canonical parse and rendering comparison centered on the existing output identity. In the existing classifier/collector coverage, pair eligible real writer keys with backdated malformed-date, wrong day-boundary and alternate rendering keys; only the real keys qualify.

### PUBLICATION-04 — EVIDENCE_GAP disconnected S9 test misses the mandatory process and publication races

**Authority.** Structural plan Phase 2 hard gate at line 108 and packet S9/G.

**Assertions present.** `tests/integration/forge/orphan_cleanup.rs:1617–1709` writes fixture bytes through `seed_object`, starts and shuts down test supervisors, then calls the test-only one-shot collector. It proves young/disabled preservation and aged deletion for that canonical-looking path. A separate test section at lines 1712–1818 invokes the SQL adapter directly, asserting expired and stale CAS status. Its fixed sleep at lines 1778–1782 does not handshake that the publishing statement reached the held lock before expiry.

**Missing proof.** No BulkIngest process dies after real uploads and before CAS, no normal worker with resumed durable maintenance state consumes resulting objects, no query proves zero partial publication, and no collector-versus-valid-commit race asserts fresh retained reference protection. The separate SQL assertion neither proves the process/publication/collector wiring nor establishes that the time was read after a real lock wait on both contended rows. Existing server landed-unacknowledged/indeterminate injection covers different uncertain-commit outcomes and can carry forward only paired with execution evidence for the changed fence. The new test-support publication-lifetime override has no callers in tests.

**Closure.** Use the existing real SDK/Postgres bulk journey and normal worker over the same retained database/store. Pause after real files settle and before CAS, kill/restart the writer process, assert no partial query result, preserve young residue, backdate the test objects and assert bounded reclamation, including live and historical references. Use deterministic barriers around maintenance and ref lock waits and include the opposite ordering where valid publication wins, cleanup refreshes the new authority and the real durable object remains readable. Exercise original deadline across retry/reconnect, unknown/young and uncertain delete cases at the nearest credible seam. Keep unrelated simple classification assertions in existing focused tests.

### PUBLICATION-05 — EVIDENCE_GAP S8 omits material assertions

**Authority.** Packet S8, original item 12 and structural plan Phase 2 sort/custom-time hard gate.

**Assertions present.** `wyrd-server/tests/integration/pg_bifrost_bulk_load_journeys.rs:2194–2288` uses real tiny-target sorted SDK upload, requires multiple files and decodes physical order and strict sibling ranges. The unsorted load similarly decodes files and proves row counts at 2290–2375. New custom-time journey at 2386–2512 verifies two filenames keyed by the declared timestamp over the managed ingestion column and returns the IDs in the later partition. `bulk/writer.rs:1229–1242,1299–1315` ties the writer's time column and each new `DataFile`'s sort id to the pinned definition.

**Missing proof.** The unsorted load asserts only a nonempty file list, letting a single-file regression trivially satisfy disjointness despite a tiny roll target. Neither journey reads the actual committed manifests to assert the file sort id and declared SortOrder. The custom-time query checks `id` above a day threshold and can pass if persisted sub-day timestamps are normalized or otherwise wrong while remaining in the same day.

**Closure.** Extend the existing two targeted PostgreSQL journey selectors. Require at least two unsorted sibling files, join snapshot manifest entries to the decoded files and declared order, and project/compare the exact UTC timestamp values alongside ID. Report fresh targeted execution; no production sort change follows from these test gaps alone.

## Verification and scope limits

Claims are based on the actual two immutable commit ranges, source and preserved handoff evidence. Source proves fresh ordered SQL calls and the existing transaction boundary, while the isolated Postgres and test-clock assertions cover only their actual transitions. Conditional migration compatibility and exact cleanup approval remain separate from confirmed behavioral/evidence gaps. No new scope or prohibition on the maintainer's in-place choice is inferred from the draft alone.
