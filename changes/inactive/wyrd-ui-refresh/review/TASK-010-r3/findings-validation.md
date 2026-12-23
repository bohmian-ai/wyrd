# TASK-010 r3 findings validation

Recommendation: PASS.

Immutable subject: e012c04dec42dcd6bacb67ce1d9e6557bc4bec91.
Prior candidate: 9d441a11594ef046d6d811e52f3109092abdde6b.
Base: 212871fffa739e37c2d70fe909179bd67b7dd455.
Reviewed range: git diff 9d441a115 e012c04de, with cumulative production
source available against the base. HEAD remained unchanged.

This independent remediation validation covers only FIND-TASK-010-1's remaining
scenario 2 evidence gap and regressions caused by this diff. Authority is
SPEC-wyrd-ui-refresh revision 5, REQ-018; original TASK-010 N4/shared lifecycle;
and the r2 verdict, findings validation and TASK-010-R2-cold-preparation-proof.md,
read from change/wyrd-ui-refresh at 846cee79cd0517b32932f5492f4457a07e1a25c9.
The candidate's older spec copy was not substituted. Applicable references are
AGENTS.md, changes/spec-driven-development.md, TESTING.md, agent_docs/index.md,
rust.md and maintainer-style.md, the testing tests/README.md, architecture/
wyrd-design.md's Gateway quota enforcement and Gateway pricing and status,
and architecture/wyrd-security-posture.md's tenant authorization/credential
boundaries. No nested AGENTS.md applies to the changed test directories.

## FIND-TASK-010-1 — CLOSED

The prior EVIDENCE_GAP is closed without a production change. The test now
connects the held cold load, committed managed-credential replacement, real
listener invalidation and original requests' actual provider credential:

- resilience.rs:327–375 preserves the original real HTTP/server/Postgres/Transit
  journey. Four cold calls succeed, one decrypt is observed, and all four
  provider requests use the original key. The budget pins catalog revision A;
  the source is changed to revision B before restart.
- resilience.rs:377–394 restarts to cold process state, takes an ACCESS EXCLUSIVE
  lock on platform.gateway_price_catalogs and starts four post_once requests.
  catalog_read_blocked at :475–488 requires pg_stat_activity to show the
  pinned-revision SELECT waiting on a Lock before rotation begins.
- service.rs:1194–1202 establishes why this is the required obsolete fill:
  load_snapshot has already read and committed the tenant configuration,
  including the old credential envelope, before awaiting the pinned revision.
  It has not yet returned the snapshot to the request. The older revision is
  absent from the restarted process's active catalog cache, so the locked
  pinned read belongs to this cold configuration load.
- resilience.rs:395–411 captures the cache invalidation count, performs the
  normal authenticated administration PUT replacing openai-key, and releases
  the table lock only after the count rises. The write's response can itself
  wait for reload, so joining rotation and release avoids waiting for that
  response before allowing reload to finish. owner.rs:214–240 routes the real
  SNAPSHOT_CHANNEL notification to snapshots.invalidate; catalog and usage
  notifications have separate owners. snapshots.rs:773–790 advances the fence.
- snapshots.rs:500–518 rejects a cold fill whose generation did not install and
  joins the successor. The second load reads the committed replacement.
  resilience.rs:413–420 requires all four original response statuses to be 200
  and the complete subsequent provider-request suffix to equal four rotated
  authorization values. This also rejects extra dispatches or an obsolete key.

The deadline claim is supported by the actual original requests rather than
retries: harness.rs:386–396 sends each post_once once. Ingress authenticate fixes
one deadline before authentication (ingress.rs:136–178); invocation.rs:700–745
retains it around snapshot loading and routing, and its shared-fill successor
loop does not replace it. This test proves successful completion under that
existing bound; it does not independently re-prove the unchanged expiry branch.

The interpretation is accepted. R2 explicitly permits holding an actual cold
configuration load OR selected-secret preparation and requires preservation of
immutable snapshots already held by executions. Here the request has not
received a snapshot while the pinned read is blocked. A request that already
holds its snapshot and waits for that snapshot's decrypt retains that immutable
credential preparation; it is not obliged to adopt a new snapshot mid-call.
That distinction is also explicit in wyrd-gateway/src/snapshot.rs:1–5, 146–161
and follows the two-stage ownership retained by r2. Holding configuration
loading is sufficient proof of the specified race and does not weaken the
preserved immutable-snapshot behavior.

Synchronization is condition-based. The lock wait is observed in PostgreSQL,
and the listener's generation advance is observed before release. The 5 ms
polling backoff (:503–508) and 20 ms catalog-readiness polling (:444–466) contain
sleeps, but neither treats elapsed sleep as proof that a race step happened.
The 300 ms Transit delay is the preserved remote-preparation fixture. Thus the
race uses synchronization and observations, not timing assumptions.

## Scope, carry-forward and proportionality

Journey::start_priced is proportionate. harness.rs:120–155 extends the existing
Journey startup path with one optional catalog URL, retained across restart
(:164–169, :200–206, :214–234). start/start_on still pass None and retain their
previous behavior; startup, principal seeding, transport and restart remain
owned once. The extra state is necessary because the race spans restarts and
needs a real retained pinned revision; there is no second harness, lifecycle
framework, source dependency or shipped surface. New private observation and
catalog helpers remain beside the single consuming journey.

All r2 PASS rows and CLOSED findings 2, 3 and 4 carry forward. The only source
changes are the journey and its harness; no production cache, usage, auth,
SQL/migration, tenant isolation, projection, dependency or listener code changes.
The extended test retains the old shared-decrypt and original-key assertions.
The revised task closure and wait audit accurately describe cold-load
supersession while preserving held immutable snapshots. No new material defect
or regression was found, and no settled row is reopened. Prior classified broad
Gateway failures remain outside this bounded evidence repair and are not
represented as passing proof.

This one independent remediation validator covered the concrete concurrency,
credential-consumer and harness boundaries above. Separate specialists are not
needed for this test-only extension: production boundaries and prior specialist
evidence are unchanged, and no new security, lifecycle or abstraction is added.
No new finding needs a separate focused source check.

## Execution evidence and limits

Evidence root:
/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-wyrd-ui-refresh/962c14f9-149f-4ef2-a27f-dd4a8e50721f/scratchpad/.

Inspected r2.sh and r2.log. The script uses the repository Postgres lifecycle,
db:migrate:all:inner, and this exact selection:

    mise exec -- cargo nextest run --locked -p wyrd-testing --test gateway -P journey --run-ignored=all -E 'test(=resilience::gateway_cache_remote_preparation)'

The log reports run 76dcaf74-031c-4ebe-b394-164ecffb46ca, 1 passed and
22 skipped, with the selected test completing in 7.379 seconds. It compiles the
server and testing crate in wyrd-ui-refresh-TASK-010; the orchestrator checked
that evidence worktree is clean at the reviewed candidate. These are recorded
implementer results, combined with independent inspection of actual assertions,
not a fresh validator run. The checks log ends exit 0 after successful workspace
all-features/all-target Clippy and server-bin Clippy. The orchestrator also
reports fresh format and remediation diff checks passing.

No mutation execution log corroborating the claimed removed-successor-loop run
was located. That historical RED claim is not independently verified and is not
needed to manufacture acceptance: the source shows the fence-sensitive
assertions and the connected real-dependency GREEN is available. No mutation
was made in this immutable review checkout.

A fresh Postgres rerun is unavailable: the orchestrator's Docker probe is denied
at /home/thorrester/.config/colima/default/docker.sock. This limitation does not
turn the actual supplied execution into a fresh run. No broad suite or benchmark
was required or run for this test-only gap.

The prior rounds' implementation defects and other proof gaps remain closed;
this round supplies the one specifically requested missing consumer proof.
There is no remaining blocking finding and no remediation task is required.
