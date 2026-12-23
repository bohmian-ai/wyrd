# CLOSE-001 r1 independent findings validation

Validator: fresh `ponytail-rev`, independent of discovery. Reviewed candidate `aa3d20f1e16fa4d2d17180d602222824530a9ea3` against base `b857207b502a463b5b922ea3687e615afa54c75b` in `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh-CLOSE-001` through the requested triple-dot diff.

**Exact candidate:** `aa3d20f1e16fa4d2d17180d602222824530a9ea3`. HEAD matched at start and after source validation. No source or candidate files were changed. No runtime, build, formatter or generator execution was performed. CodeGraph preceded source tracing; specific omitted line ranges were then read directly.

Read the supplied main-worktree task-review skill, SPEC-wyrd-ui-refresh revision 6, task, state claims, policy/flow/storage/accounting/Usage SQL/PR schema/disposition owners, applicable root/SQL/SDK rules, workflow, maintainer style, TESTING and UI verification rule. Independently checked production paths and actual assertions for all proposals in the four discovery reports. The candidate task-evidence copy is absent. The available main task is older detailed evidence, not proof that later assertions executed.

## Proposal disposition

| Discovery proposal | Validation | Retained reference / reason |
|---|---|---|
| Primary B1 | CONFIRMED | FIND-CLOSE-001-1: policy read crosses snapshots while labeling the result with one revision. |
| Primary B2 | CONFIRMED | FIND-CLOSE-001-2: new cold policy wait escapes the existing direct arrival deadline. |
| Storage STORAGE-1 | CONFIRMED | FIND-CLOSE-001-3: supported server-produced standalone Files have no upload row and cannot be deleted through the approved identity surface. Correction preserves no upload-session publication round trip. |
| System SYS-1 | CONFIRMED | FIND-CLOSE-001-4: queued ordinary inputs can hash into exclusive PR-history lane 4. |
| Gateway GW-DOC-1 | CONFIRMED | FIND-CLOSE-001-5: mandatory owning-document contradiction; runtime semantics are correct. |
| Primary B3 and Storage STORAGE-E1; Gateway/System execution limits | REVISED / consolidated | FIND-CLOSE-001-6: one execution/gate evidence gap, limited to changed/dependency-affected proof and required checks. Older unchanged Oracle/custody evidence is not discarded. |

No new blocker originated in validation. No rejected proposal creates remediation work. Prior orchestrator F1–F4 are historical implementation labels, not stable review IDs; this is the first independent task verdict and the IDs below start at 1.

## FIND-CLOSE-001-1 — INCORRECT: a policy document can misidentify its revision

**Requirement:** approved shared foundation, S1/S2; policy design “Approved top-level and revision contracts” and final operator/tenant composition; architecture/wyrd-design.md Tenant resource policy. The response document belongs to one immutable effective revision, and section writes advance it atomically.

**Location:** `crates/wyrd/wyrd-server/src/components/tenant_policy/routes.rs:95–135` and `:231–245`; supporting `wyrd-sql/src/queries/tenant_policies.rs:98–102`, `wyrd-sql/src/tenant_conn.rs:105–109`, Gateway `service.rs:1421–1432`, retention `bifrost/expiration.rs:379,461,582`.

**Supported scenario:** GET reads R1/resource state; a concurrent authorized retention update commits R2/new retention before GET reads retention. Tenant GET commits its first transaction, then opens another for default/rules. It returns R1 with R2 retention. Even within one ordinary READ COMMITTED transaction, policy/Gateway/pricing or operator-policy/retention statements can observe different committed revisions. Platform authorization opens an ordinary operator transaction and does not lock the policy row or provide a common snapshot.

**Expected / actual:** return a coherent old or new document with its own revision; actual response can label a combination that never belonged to that revision. No retry/fence/lock/common-snapshot check repairs this. CAS writer tests do not cover concurrent document readers. This finding is established by the production query sequence; no runtime reproduction was executed.

**Consequence:** clients inspecting/versioning configured policy receive an incorrect immutable identity during supported concurrent administration.

**Smallest correction and closure:** correct coherent reads at the existing policy read owner, preserving current section writers, authorization and public shapes. Force a concurrent tenant section update and operator retention update against real Postgres; each returned revision and sections must describe one committed policy. Do not add revision history, a public wrapper or another activation stream. Verify affected read statement/wave budgets at their owner.

## FIND-CLOSE-001-2 — REGRESSION: direct policy admission can outwait execution deadline

**Requirement:** S4 preserves entry-owner behavior; `architecture/wyrd-design.md:2856–2865` gives direct execution one arrival-based deadline and the same timeout problem for HTTP/MCP. Existing `pg_verification_routes::direct_execution_waits_end_at_the_arrival_deadline` protects this supported contract.

**Location:** `components/verification/service.rs:736–744` new policy await, within `run_direct` `:656–898`; execute `:620–638` has no enclosing timeout. Target lookup `:690–713` is bounded. Policy load goes through `TenantPolicies::budgets/load` to the shared database lookup without a caller deadline.

**Supported scenario:** warm Verifier target but cold policy cache after first use/eviction/listener reconnect, with database/pool wait longer than configured verification timeout. The new lookup is permitted on a miss, but must consume the same operation deadline. Its await currently runs before edge handoff and outside `timeout_at(deadline)`; the engine receives the deadline only after it completes.

**Expected / actual:** promptly return `WYRD_VERIFICATION_504_EXECUTION_TIMED_OUT` at the established execution ceiling; actual MCP execution remains pending, and HTTP may instead end under its different generic edge timer. Reserved staging capacity stays held during the overrun. The source diff inserts this await between existing bounded target resolution and engine execution. The existing deadline test stalls memory, not this new wait. No runtime reproduction was executed.

**Smallest correction and closure:** bound the new wait at the direct execution owner using its existing arrival deadline/error, preserving shared cache-miss flights and later recovery. Extend focused real-server deadline proof with a held cold policy lookup; assert timely timeout, no engine dispatch or staged execution records, released reservations, and a successful subsequent request after recovery. No global timeout layer or new scheduler.

## FIND-CLOSE-001-3 — MISSING: server-produced standalone Files have no deletion path

**Requirement:** shared foundation/S9; storage-recording design “Completed standalone File deletion”; `architecture/wyrd-design.md:3635–3641` and security posture `:979–985` cover completed Files bound to no Card. Existing publication authority `wyrd-design.md:2363–2369,2657–2661` also requires no external upload-session round trip.

**Location:** `wyrd-storage/src/service.rs:773–807` creates an internal File; `verification/hosted/publications.rs:221–239` keeps only its stored descriptor; `wyrd-storage/src/service.rs:833–846,1561–1568` resolves deletion exclusively through the upload-session row.

**Supported scenario:** hosted work publishes a File. `put_file` creates a fresh existing UploadId and a validated tenant/evidence path with no Card UID, recording that ID in the physical fact. `server_produced_files_open_no_upload_session` asserts zero upload rows. After its fact is visible, an explicitly authorized administrator deletes that File by the existing UploadId.

**Expected / actual:** resolve trusted tenant ownership and delete the confirmed standalone object through the shared recorder. `delete_file` instead calls `load_upload`, finds no row and returns `WYRD_STORAGE_404_UPLOAD_NOT_FOUND` before touching storage. Current deletion tests use externally uploaded Files and cannot catch this producer/consumer seam.

**Consequence:** real hosted File bytes consume standalone storage and have no approved explicit reclamation operation. They are outside Card cleanup and automatic File expiry is forbidden.

**Smallest correction and closure:** extend existing File deletion ownership resolution to both external uploads and server-produced Files using existing trusted persisted identity/descriptor or inventory records. Preserve the existing UploadId surface, tenant/path validation, explicit grant, Card-owned refusal, safe retries and confirmed-effects recorder. Do not create an upload session/foreground accounting SQL write for publication, accept arbitrary client paths, add another File ID or auto-expire objects. Publish an actual hosted File, resolve its existing ID after visibility, delete it, and observe physical removal, confirmed deletion, and later capacity recovery; denied/other-tenant calls must remain ineffective. Retain the existing no-upload-session assertion.

## FIND-CLOSE-001-4 — REGRESSION: ordinary queued inputs share PR history lane

**Requirement:** approved PR schema/disposition and S10 preserve verification independence and ordinary queue acknowledgments. `architecture/wyrd-design.md:3238–3239` requires a lane “no other write shares”; Bifrost authority `:1831–1832` requires a lane holding only PR history.

**Location:** `scribe_outbox.rs:2329–2332` early return, new lane constants `:141–151` and ordinary modulo `:2357`; unchanged `verification/submissions.rs:176–193`, runtime `outbox.rs:1125–1129,1264–1267`, public submission `components/verification/service.rs:1038–1052`.

**Supported scenario:** tenant PR-history slice is held/retrying in lane 4; an ordinary keyed/unkeyed submission's admission hash has remainder 4 modulo 5. `SubmissionSink::admission_lane` returns the full hash; queued ExecutionInputs return it without the new modulo-4 constraint. Runtime maps it modulo ScribeSink::LANES, now 5.

**Expected / actual:** all non-history writes remain in four ordinary lanes; actual ordinary submitted input can join lane 4 and wait behind the held/failed history slice. Outbox `is_ready` serializes a lane and prioritizes retry. Public enqueue awaits its AdmissionReply, so unrelated PR history becomes an input/admission prerequisite. PR-specific admissions hash to 0, explaining why the amended held-history PR progress test misses the ordinary-submission variant.

**Smallest correction and closure:** constrain every non-history item to the existing ordinary lane set at Scribe sink selection, preserving submission-key ordering and ordinary input ACKs. Use focused owner lane-selection assertions plus an existing real server/outbox seam holding PR history while an ordinary submission that previously mapped to lane 4 is admitted/completed before release. Reuse existing outbox/submission machinery; add no coordinator or PR-history ACK/recovery subsystem. Run affected Scribe/outbox/submission checks because the lane-count change affects shared dispatch.

## FIND-CLOSE-001-5 — INCORRECT: stale Gateway authority contradicts report-only budgets

**Requirement:** REQ-019, S1 owner updates; AGENTS authority contradictions must be fixed at their owner.

**Location:** `architecture/wyrd-design.md:1243–1245` says all “budget-covered” unpriced work refuses, while `:1303–1309` correctly permits report-only unpriced attempts unless independent UnknownCostPolicy rejects.

**Supported scenario / consequence:** an AllowAndReport budget covers an unpriced route with allow_unpriced. Approved behavior and current ledger admit it with unknown cost, but the earlier normative sentence instructs rejection. This is a mandatory documentation contradiction for the behavior changed here, not a runtime bug or unresolved product decision.

**Smallest correction and closure:** narrow the stale sentence to rejecting budgets or independent UnknownCostPolicy::Reject. Content inspection against REQ-019 and the correct owner paragraph is sufficient; no production code/new runtime test required.

## FIND-CLOSE-001-6 — EVIDENCE_GAP: changed behavior and mandatory checks lack adequate execution proof

**Requirement:** task S1–S11 proof and Verification owners/commands; skill Evidence; UI skill Verification explicitly sets `mise run ui:check` as minimum for any UI-tree change.

**Location:** supplied main task scenario evidence and Final verification evidence (`ad9efe12c` plus then-uncommitted fixes, failed r01–r04, unrun r06); state remediation entries for 13079bc43/1897cbb0f/050ebeeba/5f69b5f3b/50936ae1c/83c7ad335 and stopped aa3d20f1e verify2. Candidate task-evidence copy is absent.

**Expected / missing proof:** later source closes many earlier assertion gaps, but assertions added after recorded passes cannot inherit those passes. State's 149/149 Gateway-stream claim is useful but lacks complete exact command/test-selection binding and does not establish the later shared-outbox integration. Needed evidence includes changed policy/admin/cache/admission tests, actual hosted File path, storage replay/Forge/cloud-completion and capacity recovery, usage-only/read-budget/native-plan/estimate consumers, corrected Gateway/fixture and PR independence tests, and mandatory changed-contract/dependency/tenant-isolation/format/lint gates. UI minimum was explicitly not run; its package failed to resolve in the old record. New tests' presence and stream “ACCEPTED” labels are not execution results.

**Limits:** this is not proof that code/tests fail. Prior unchanged Oracle exact tests and custody recovery can carry where source/dependencies remain valid. No blanket rerun of unaffected suites or historical RED reconstruction is required. Missing candidate record alone does not make the obtainable source/authority BLOCKED: available but insufficient proof is an evidence gap.

**Smallest closure:** supply obtainable exact commands/results tied to the relevant source/dependency state, or execute focused affected proof plus mandatory gates in an authorized writable verification copy/external build arrangement while preserving this candidate. Reconcile each previous failure with actual current results and required diagnosis when it still occurs. Write results in the existing evidence/report location; do not erase history, weaken assertions, add production machinery without a defect, run `gate`, or add benchmarks.

## Coverage and expertise reconciliation

All four selected discovery reports are present. Primary covers complete assigned requirements and general repository/SDK/UI rules; storage-domain covers persistent facts/accounting/tenant-read safety; Gateway-invariant covers concurrent reservation/settlement; PR/Oracle-system covers isolation/recovery and selected query changes. Separate broad repo/maintainer specialists would repeat primary coverage. These scopes address material boundaries; no missing expertise blocks a verdict. Validation independently checked each proposed finding and relevant sibling consumers.

The single reconciled requirement/scenario matrix is in the verdict record. Approval is prevented by the six retained findings, not by an unresolved specification decision. Skill-native disposition: **FIX_REQUIRED**; caller-facing verdict: **FAIL**. Final immutable identity check remains caller-owned before writing verdict.md.
