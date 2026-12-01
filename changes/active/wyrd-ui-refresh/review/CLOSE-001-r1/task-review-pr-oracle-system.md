# CLOSE-001 independent system review

## Subject and scope

Candidate repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh-CLOSE-001`. Base `b857207b5`; candidate `aa3d20f1e16fa4d2d17180d602222824530a9ea3`. Inspected the triple-dot diff directly. HEAD matched at beginning and end; no candidate/source files changed.

Assigned boundary: S10 PR metadata and ordinary verification consumers; fifth outbox lane failure isolation; S11 selected Oracle changes. Authority: main-worktree approved spec revision 6 / REQ-030, approved `closeout-001-schema.md` and `closeout-001-disposition.md`; candidate architecture PR admission/outbox owners; root and SQL AGENTS, workflow, maintainer-style and TESTING.

The requested candidate task copy is absent. The supplied main task records historical execution on `ad9efe12c` plus uncommitted fixes; the main state record describes later commits. These are claims, not evidence that every amended assertion ran on this candidate. No Cargo/runtime execution occurred in this read-only specialist review.

## Navigation and coverage

GitHub delivery/fresh-review → PullRequests → tenant-scoped queue reservation with frozen refs → ordinary input ACK/activation → best-effort record_review → Fenced PR rows → protected Bifrost table → Repository parent authorization. Ordinary HTTP submissions are a sibling outbox producer and therefore part of this boundary.

Oracle pinned published tasks/file-list sources → partition/cached-footer statistics → hot scan; shared session template installs LiveUnionBoundary; final sort retains all keys while persisted sibling ordering uses its leading key. Live streams re-snapshot thresholds per route.

| Promise | Source and assertions | Assessment |
|---|---|---|
| S10 flat schema, exact identities and layout | `tables/github/pull_request_reviews.rs:257–327` declares 18 fields, shared dimensions, daily partition, five sort keys and 14 Bloom fields. Row builder projects scalar Verifier UID from its frozen ref, names Repository as subject. Unit checks field order/nullability/mapping. SQL reserve/refuse freezes refs in the tenant transaction. | Source and assertions support the contract. |
| S10 stored reserved/refused members and immutable metadata | `pg_github_pull_requests::every_admitted_member_is_retained_with_its_status` checks actual stored IDs/refs/refusal fields, only runnable member claimable, then completion and metadata equality (2680–2800). `retained_reads_resolve_current_and_history_membership` checks same-head generations and frozen titles/keys/cause. | Amended assertions close earlier task-record gaps; their newer execution is not established here. |
| S10 access and writer protection | Oracle authorization includes the exact PR table in managed parent reads; row restriction checks retained subject grants. Integration covers custom-role Repository readers, denied/other-tenant readers; Gate public-append refusals include the PR table. | No access defect found. |
| S10 queue behavior and history independence | hand_off awaits ordinary input admission before synchronous best-effort record_review. No special FIND-8 ACK/recovery scanner imported. `held_review_history_never_holds_back_verification` now completes both PR bindings under a held history write and rereads reserved metadata (1236–1296). Ordinary submitted inputs can nevertheless share that history lane (SYS-1). | FAIL: SYS-1. |
| S11 production Oracle behavior | File history shows all Oracle changes originate in `17b5ddf60`, preceding recorded successful `ad9efe12c` execution. published_files carries partition bounds; cached_footers performs no object IO; final sort remains complete; unit assertions cover unopened older files and union/tie ordering. | Source supports narrow carry-forward of unchanged behavior. |
| S11 runtime results, pruning, timeouts and cleanup | Historical task p10 records exact three tests 3/3; p11 sorted-limit 1/1; u03 88/88. Actual assertions retain owner IDs [1,6], selected IDs [2,5], hot reads (1,0), timeout code and cancellation cleanup. Two rows per object prevent constant-column elision. Native sorted-limit checks real results/order/ties; scan counters are printed, with work reduction asserted in owner units. | Focused historical evidence supports unchanged Oracle behavior, subject to final shared-outbox verification limits. |

No additional Oracle correctness defect found. CLOSE-002 PR-page composition and page budgets were excluded as approved.

## Proposed finding SYS-1

**Classification:** INCORRECT / REGRESSION.

**Authority:** Approved schema: “No verifier-pipeline stage waits for PR metadata recording”; disposition preserves ordinary queue behavior. `architecture/wyrd-design.md:3238` explicitly requires “a Scribe outbox lane no other write shares”; `architecture/bifrost-design.md:1831` requires “one lane holding only pull request review history so no Verifier write waits behind it.”

**Location:** `crates/wyrd/wyrd-server/src/scribe_outbox.rs:2329–2332`, queued-input early return, alongside new five-lane constants at 141–151 and ordinary hash modulo at 2357. Supporting unchanged paths: `verification/submissions.rs:176–193`; `components/verification/service.rs:1038–1052`; `crates/shared/wyrd-runtime/src/outbox.rs:1125–1129,1264–1266`.

**Starting conditions/trigger:** A tenant's PR-history write is held or retrying in lane 4. The same tenant submits an ordinary keyed or unkeyed queued verification whose admission hash has remainder 4 modulo 5. These are normal supported submissions.

**Expected:** The ordinary input follows one of the four non-history producer lanes and receives its ACK/queue admission independently of history, preserving keyed ordering.

**Actual:** Runtime Outbox maps each sink lane modulo its new lane count, 5. Most Scribe branches constrain their hashes modulo HASHED_LANES, 4. Queued inputs instead return the raw `SubmissionSink::admission_lane` hash before that constraint. Consequently submitted verification inputs can enter lane 4. Runtime `is_ready` prevents dispatch while the history slice is in flight and retries a failed slice first. The public queued verification operation awaits its AdmissionReply, so unrelated PR history blocks ordinary admission/execution. Current PR progress coverage misses this because `Admission::PullRequest` returns lane 0.

**Evidence/consequence:** Production types and dispatch modulo establish the path directly. The regression is introduced by increasing SCRIBE_LANES from four to five while leaving an unconstrained early return. This violates the explicit isolation boundary rather than merely changing scheduling preference.

**Smallest correction:** Correct lane selection at the Scribe sink so all non-history items, including queued Submitted inputs, remain inside the existing four hashed lanes. Preserve the submission owner's keyed ordering and input ACK behavior. No new outbox, coordinator, history ACK or recovery subsystem is needed.

**Closure:** Hold a real PR-history write and submit an ordinary queued verification whose old effective Scribe lane is 4; normal admission/completion must finish before releasing history. A small owner assertion can deterministically cover non-history lane selection; the existing server/GitHub seam should prove failure isolation and preserve keyed ordering. Execute the exact amended integration selector through repository Postgres plus focused existing Scribe/outbox/submission checks. No benchmark or full change suite is needed.

## Execution limits

`git diff --check b857207b5...aa3d20f1e` succeeded. No runtime reproduction was attempted. Older successful PR runs precede the fifth-lane change; the supplied state record itself says broader shared Scribe/outbox verification remains needed. Older Oracle proof and orchestrator “accepted” labels do not establish that final shared gate. Reconcile newer execution evidence from the caller before assigning final evidence-gap findings.
