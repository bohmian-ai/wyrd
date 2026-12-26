# Independent validation · acceptance round 2

The [verdict](verdict.md) pins the subject, selects the reports and records the matrix. These are plan and test-design decisions under revision 4. Paths below are relative to the packet or named crate. I checked each proposed finding against its consumer and the existing harness. The governing proof standard is changes/spec-driven-development.md §§ Decision-complete tasks and Executable acceptance.

## Retained findings

### FIND-006-1 · CONFIRMED · INCORRECT · VE-09/10/13

[Behavior](task-review-behavior.md), TASK-006:39–54,75–78. The new fault reaches the right boundary in wyrd-server/src/verification/completions.rs:149–169,220–255. After commit a dropped sender returns None and runner.rs:1310–1357 repeats the same token and result through settle_alone. Requiring a stale no-op conflicts with the preserved idempotent replay. In wyrd-sql/src/queries/verifier_executions.rs:3045–3069,3102–3116,3201 the group path returns Applied before another comparison. At runner.rs:2092–2100 StaleLease loses the completed status. The Q1 control at pg_verifier_executions.rs:1740–1777 distinguishes a changed result.

For selected_decision_survives_crash_and_revocation require Applied with completed status and no second mutation. The S4 submission in pg_verification_runtime.rs:185–196,2798–2808 has no binding and must produce zero dispatches. For one dispatch, seed GroupEnd with one frozen verdict-change Operator and a different prior verdict on that binding and group, following pg_verifier_executions.rs:3074–3110,3395. Check one comparison across both calls and one dispatch referencing the previous result. Keep the pair, result, version and pending assertions, eventual clear, rollback and changed-result controls. Otherwise the test can reject correct replay and miss a repeated comparison.

### FIND-007-3 · CONFIRMED · INCORRECT · VE-10/15/16

[Domain D-R2-1](domain.md), TASK-007:46–63 and acceptance.md:105–125. The visible-version and pending-clear gate fixes premature fixture deletion. The unkeyed setup still requires raw HTTP inside SDK journeys, prohibited by TESTING.md:342–385. The raw helper in pg_verification_routes.rs:231–246 is server-only. wyrd-client/src/verify/mod.rs:501–525 mints a key per submit. wyrd-testing/src/verification.rs:601–618 removes an existing ID and cannot produce an unkeyed one.

Keep the unkeyed 202, unkeyed-row check and held publication in the server route test. In all three SDK selectors use real keyed submit and the existing forced-removal simulation after the same guarded publication check, as supported by the deferred-evidence journeys. Then inspect the same ID and assert entitled detail and typed denial after revocation. TASK-009 owns actual keyed retention and unkeyed eligibility. This preserves the SDK boundary and avoids treating simulated deletion as production behavior.

### FIND-007-4 · CONFIRMED · EVIDENCE_GAP · VE-17

[Domain D-R2-2](domain.md), TASK-007:168–188,214–224. The exporter now reaches the four real fragments. In wyrd-ui/packages/ui/src/lib/schemas.ts:304,314–358,419–420 the range fragment takes only $1 for pruning with slack. The admission range belongs to observe.ts:109–112,1735–1746. Bare SELECT * FROM that fragment cannot exclude an authorized admission at the end or consume $2. Moving $2 inside the shared fragment would misbind experiment.ts:111–115.

In projections_filter_before_user_expressions wrap the exported EXECUTIONS in the existing outer recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz predicate or export the complete Observe query. Include an admission exactly at each bound and require only the lower one. Keep the other three variants' own parameters, finish-time semantics, aliases, winner and exclusion controls.

### FIND-009-3 · CONFIRMED · MISSING · VE-22/23

[System SYS-R2-1](system.md), TASK-009:117–154,195–200,249. A closed admission partition can have one file containing the winner and enough duplicates to overflow a read. No further commit is assured. In vala-bifrost-redux/src/forge/leader.rs:269,490–512 ordinary demand depends on pending commits and request_compaction can force a due track. Even a forced task can select nothing. settings.rs:140–150 defaults to SmallFiles, managed/policy.rs:292–328 requires a partner and worker.rs:5855–5879 acknowledges an empty plan before the proposed exclusion callback runs. The same problem affects files that become eligible after an earlier sweep.

Specify how exceptional repair and later ordinary eligibility reach the existing leader and worker with bounded selection of the proven files independently of ordinary size and count thresholds. Respect the table claim, partition and convergence evidence in bifrost-design.md:1974–2005,2073–2080,2178–2186. In live_rewrite start from one closed file, normal thresholds and no further commits. Prove recovery resumes, then separately release a pin after a no-op, observe actual reclamation and verify convergence. Repeating ordinary compaction alone can leave recovery blocked indefinitely.

### FIND-009-4 · CONFIRMED · MISSING · VE-23

[System SYS-R2-2](system.md), TASK-009:139–154,182–200. A partition containing only positively refused, ineligible inputs with completed handoff and no references can lose every row under the planned filter. forge/managed/handoff.rs:49–73 rejects zero outputs. worker.rs:6535–6542 derives the partition from outputs and publication.rs:1162–1191 rejects an empty set. An empty placeholder also fails publication.rs:439. A mixed-file proof can pass while the entirely disposable cohort remains.

Specify a proof-gated removal through the existing publication owner using the exact pinned input partition and consumed files, preserving Prepared reconciliation and the rejection of accidental empty outputs. Exercise a whole disposable partition in live_rewrite. Verify live removal, protected prior snapshots and idempotent retry, then withhold proof and require no removal. This is independent of whether a plan was scheduled.

## Prior closure checks

The [previous validation](../acceptance-dec16/findings-validation.md) supplies the original observations. Of 21 prior findings, 18 close at plan level. FIND-006-1, FIND-007-3 and FIND-007-4 remain above with the narrower residual issues. Both new Forge findings arise before the corrected retry boundary.

| Closed ID | Revised task lines and independent check |
|---|---|
| FIND-001-1 | 001:98–109. Independent A and B writers plus a third observer can invert statement time and commit visibility against the batch migration's statement timestamp. |
| FIND-001-2 | 001:38–46,110–121,207–223. The recording endpoint precedes changes to drive and call in verification/run.rs:1841–1919. Both routes, graph inputs, retry key, outstanding ID and next arrival discriminate ACK credit. |
| FIND-001-3 | 001:122–130,198–214. The 1,000-settlement population reaches experiment.rs's floor and exercises summary.rs bounds, a delayed upper limit, incomplete evidence and a crossing direct interval. |
| FIND-002-1 | 002:159–188. state.rs:1858 installs the application outbox consumed by service.rs:724–730,1092–1148. The provider hold, returned identity, cancellation, propagated failure and loss controls observe both permits. |
| FIND-002-2 | 002:41–57,103–144. Independent reference streams precede results.rs's lossy JSON conversion. Domains, field order, type tags, absent/null, negative zero and independent platform vectors distinguish altered bytes. Persisted time uses one microsecond freeze. |
| FIND-003-1 | 003:126–135,180–197. Replacing the queued-absent bypass in wyrd-testing/src/verification.rs:666–723 connects Leased and Harness to the real receipt. Held ACK and captured root precede claim, frame selection and recovery. |
| FIND-003-2 | 003:43–47,90–100 and 006:123–127. CLAIM_SQL and renewal must preserve transition time across running reclaim. Reservation zero, same-status activation once and replay now have distinct restart observations. |
| FIND-004-1 | 004:205–215,239–268. The common freeze preflight reaches service.rs before input drain. Fit, refusal, concurrent effects, direct capacity and terminal reserve are exercised separately. |
| FIND-005-1 | 005:44–50,87–108,123–133. Supervision covers the post-commit gap in claims.rs:407–426. Mixed lookup failure, exhaustion, ownership loss and shutdown check sibling progress, entitlement and release. |
| FIND-005-2 | 005:156–172. statements.rs:28–46,94–104 filters by installed span. The worker batch prefix covers claim SQL before attempt spans and correlates IDs and dispatch order at both sizes with an extra-query control. |
| FIND-007-1 | 007:143–157,232–251, 008:153–158 and 010:174–177. Four tenant catalog UIDs persist independently of the physical cut. Oracle planner and peers must enforce separate source and parent checks through registry removal and upgrade. |
| FIND-007-2 | 007:159–166,253–256. Recording both requirements in oracle/profile.rs:280–316 lets query/service.rs:342–371 recheck them. Restore between independent revocations and verify permitted reopen without raw rights. |
| FIND-008-1 | 008:41–46,68–91, 009:189–193 and 010:174–175. The fixed internal reader covers groups.rs ordering and inputs.rs recursion. Distinctive ordered values, null outcome, preselection retention, later selection and reclaim distinguish mere membership. |
| FIND-009-1 | 009:43–49,88–115. Combined and split drains retain inspection.rs cancellation and suppress immediate delivery until release. Missing acknowledgments, restart, stale anchor and deferred delivery cover abort and success. |
| FIND-009-2 | 009:134–154,195–200. Given an admitted rewrite, the server supplies exact exclusions and validates every submission in worker.rs:6826–6900. A queue-only change during backoff and an unknown reply distinguish retry from Prepared reconciliation. |
| FIND-010-1 | 010:79–83,170–193. Legacy input and result clocks feed a frozen disposition map. Midnight interruption compares bucket, bytes, version, pending and pairs, including direct and reservation cases. |
| FIND-010-2 | 010:74–79,195–207. MigrationLease in wyrd-sql/src/lib.rs:60–130 owns guarded installs and clears. Terminating the backend during append tests predecessor fencing and successor reconciliation against the identical cut. |
| FIND-010-3 | 010:53–95,135–168. Three retained binaries run migrate on the same isolated inventory. Direct-only refusal before DDL, interrupted installation and ledger checks reach main.rs beyond the SQL migration helper. |
