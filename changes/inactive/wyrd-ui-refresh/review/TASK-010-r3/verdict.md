# TASK-010 r3 remediation verdict

PASS

## Immutable subject and scope

Change: wyrd-ui-refresh. Original task: TASK-010-gateway-cache-remediation.md.
Approved contract: SPEC-wyrd-ui-refresh revision 5, principally REQ-018 and
TASK-010 N4/shared lifecycle for this remediation.

- Base: 212871fffa739e37c2d70fe909179bd67b7dd455.
- Previous candidate: 9d441a11594ef046d6d811e52f3109092abdde6b.
- Candidate: e012c04dec42dcd6bacb67ce1d9e6557bc4bec91, detached and unchanged.
- Remediation range: git diff 9d441a115 e012c04de.
- Cumulative context: git diff 212871fff e012c04de.
- Authority branch: change/wyrd-ui-refresh at
  846cee79cd0517b32932f5492f4457a07e1a25c9.

The previous candidate and base are ancestors of the candidate; there is no
rebase correspondence issue. The authoritative spec, original task, and required
r2 verdict.md, findings-validation.md and TASK-010-R2-cold-preparation-proof.md
were obtained through git show change/wyrd-ui-refresh:<path>. The candidate's
older spec copy does not replace approved revision 5.

Review is limited to FIND-TASK-010-1's remaining evidence gap, r1 closure
scenario 2, and regressions introduced by this diff. The diff changes only
resilience.rs, harness.rs and TASK-010 closure/wait-audit text. Settled r2 rows
are carried forward; this is not a new full-task discovery review.

Applicable authority includes AGENTS.md, changes/spec-driven-development.md,
agent_docs/index.md, rust.md and maintainer-style.md, TESTING.md, the testing
README, architecture/wyrd-design.md Gateway quota enforcement and Gateway
pricing and status, and architecture/wyrd-security-posture.md credential,
tenant isolation and current-authority boundaries. No nested AGENTS.md applies
to the changed test paths. Existing maintainer cache/storage rulings remain in
force. F6 remains TASK-005; no benchmark or new product behavior is required.

## Independent assignment and navigation

One fresh independent remediation validator covered prior finding closure,
configuration-generation concurrency, credential production and provider
consumption, original-request deadlines, harness callers, synchronization,
proportionality and affected repository invariants. Its completed report is
findings-validation.md. The orchestrator established identities, collected
execution evidence, ran nonmutating checks and assembled this verdict.

Separate discovery, domain, invariant and maintainer specialists were omitted:
this is a test-only extension at existing owners, the concrete affected
boundaries were assigned to the validator, and prior production-boundary
evidence remains valid. No new finding required another focused validator.

Navigation: Journey startup/restart -> four original HTTP post_once calls ->
GatewaySnapshots load_through/share -> load_snapshot configuration transaction
-> pinned catalog lookup -> snapshot/selected-secret preparation -> provider.
The admin credential PUT commits replacement; the existing listener advances
the snapshot generation; the cold shared-load successor loop obtains current
configuration before returning a snapshot to the waiting requests.

## Reconciled coverage matrix

Scenario references retain their r1/r2 meaning; this matrix adds no obligation.
Detailed closure evidence and the finding disposition are recorded once in
findings-validation.md.

| Existing requirement / scenario | Implementation and assertion / execution evidence | Result |
|---|---|---|
| N4, REQ-018; r1 closure 2; FIND-TASK-010-1 | resilience.rs:327–420 retains the shared-decrypt case, then restarts cold, holds the pinned catalog read, observes its PostgreSQL Lock wait, rotates the credential through administration, observes snapshot invalidation before release, and requires four original 200 responses and exactly four rotated-key provider requests. service.rs:1194–1202 establishes that configuration was already read while the snapshot had not returned; snapshots.rs:500–518 supplies the successor loop. Recorded focused real-Postgres journey passes 1/1. | PASS |
| F2; closure 1: cold root supersession | R2 source-backed root notification and original-caller evidence unchanged; no production owner, listener or test removed. | PASS |
| N1a/F2; closure 3, and N4/F5; closure 4 | R2 delayed-join/publication ordering and foreground/background configuration coalescing evidence unchanged. | PASS |
| F4; closure 5, and N3/F2; closure 6 | R2 cancelled spend publication/drain and whole warm-request zero-SQL evidence unchanged. | PASS |
| N2; closure 7 | R2 pending API-key exchange invalidation and successor proof unchanged. | PASS |
| Remaining r2 accepted rows: N3 first-use/admission, N1a exchange, F2 attribution, N5/N1b authority, N1c catalog, F4 migration/totals/isolation/cost, F5 notifications, F7 projection/read caches | Carry forward the r2 matrix and its recorded execution evidence. This diff changes none of those production paths; the previous remote-preparation assertions remain present. No specific regression invalidates an accepted row. | PASS |
| Changed harness, synchronization and repository invariants | start_priced extends Journey's existing startup and restart owner with an optional retained catalog URL; existing start/start_on callers retain None behavior. PostgreSQL lock and invalidation observations establish ordering. No new production SQL, dependency, wire projection, tenant boundary or lifecycle framework. Fresh format/diff checks and supplied lints pass. | PASS |

## Interpretation and proportionality

Accept the implementer's configuration-load interpretation. R2 explicitly
allows holding an actual cold configuration load or selected-secret preparation
and requires preserving immutable snapshots already held by executions. Here
the pinned-revision read holds the load before the request receives its
snapshot. A caller already holding a snapshot while waiting for its decrypt
retains that snapshot's preparation. The test exercises the former boundary;
requiring the latter caller to switch credentials would change preserved
behavior. No production correction is needed for this evidence repair.

The test uses synchronization rather than assumed timing. It observes the
actual pg_stat_activity Lock wait and the server's snapshot invalidation count
before releasing the lock. Polling sleeps are backoff; elapsed sleep does not
establish an event. The pre-existing delayed Transit response remains the
shared-preparation fixture. Journey::start_priced is proportionate: it preserves
one startup/restart path and retains the catalog source needed across restarts.

## Execution and limits

Evidence root:
/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-wyrd-ui-refresh/962c14f9-149f-4ef2-a27f-dd4a8e50721f/scratchpad/.

Inspected r2.sh and r2.log. The script runs repository-managed Postgres and
db:migrate:all:inner followed by:

    mise exec -- cargo nextest run --locked -p wyrd-testing --test gateway -P journey --run-ignored=all -E 'test(=resilience::gateway_cache_remote_preparation)'

Nextest run 76dcaf74-031c-4ebe-b394-164ecffb46ca reports 1 passed, 22 skipped;
the selected test completes in 7.379 seconds. The script's implementation
worktree, wyrd-ui-refresh-TASK-010, was checked read-only and is clean at the
reviewed candidate. This is inspected implementer execution, supported by the
independent assertion/consumer trace, not a fresh reviewer journey run.

Supplied review-TASK-010-r3-checks.log contains successful workspace
all-features/all-targets Clippy and server-bin Clippy and ends exit 0.
Fresh checks in this immutable checkout all returned exit 0:

    mise exec -- cargo fmt --all -- --check
    mise exec -- git diff --check 9d441a115 e012c04de
    git diff --check 212871fff e012c04de

A fresh PostgreSQL journey rerun was unavailable: the mise Docker probe was
denied access to /home/thorrester/.config/colima/default/docker.sock. No
escalation or source mutation was attempted. The claimed mutation run with the
successor loop removed has no located execution log and is not independently
verified; acceptance does not depend on that historical RED claim. No broad
suite or benchmark ran. R2's classified broad failures retain their existing
owners and are not represented as passing proof.

## Disposition and convergence

FIND-TASK-010-1 is CLOSED; findings 2, 3 and 4 remain closed from r2. This round
supplies the one missing connected consumer proof without production churn,
fix-induced regression or expanding expectations. No validated blocker remains.
TASK-010 passes its completion gate. No remediation file is required.

Only the two requested r3 review records were written. Source and tests remain
unchanged; no commit, push or git configuration change was performed.
