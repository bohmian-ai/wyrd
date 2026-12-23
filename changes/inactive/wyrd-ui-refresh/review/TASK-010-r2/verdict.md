# TASK-010 r2 remediation verdict

FIX_REQUIRED

## Subject and authority

Change: wyrd-ui-refresh. Original task: TASK-010-gateway-cache-remediation.md.
Approved spec: SPEC-wyrd-ui-refresh revision 5, especially REQ-018.

- Base: 212871fffa739e37c2d70fe909179bd67b7dd455.
- Previous candidate: 6acec0c9ed76049adc415657a27489d3699e95a1.
- Candidate: 9d441a11594ef046d6d811e52f3109092abdde6b.
- Code commit: f029121ca60ad07c3a479aa0068b9b81bf1894ac; closure commit: candidate.
- Reviewed remediation: git diff 6acec0c9e 9d441a115; cumulative context:
  git diff 212871fff 9d441a115. HEAD remained detached and unchanged.
- Requirement records were read with git show change/wyrd-ui-refresh: for
  spec.md, implementation-plan.md, the original task, and the three specified
  TASK-010-r1 records. The authority branch resolved to
  4e3d0b6b9d40d1b3322ea371186c250b47c1aa27. The candidate's older spec copy
  was not substituted for revision 5.

Authority includes the current maintainer rulings, AGENTS.md, applicable SQL
directory rules, changes/spec-driven-development.md, TESTING.md,
agent_docs/index.md and maintainer-style.md, and the Gateway quota,
credentials, tenant-binding and nonblocking audit sections of
architecture/wyrd-design.md and architecture/wyrd-security-posture.md.
The cache/storage rulings in implementation-plan.md dated 2026-11-26 apply:
memory hits have zero SQL, notification listeners keep caches current, misses
share read-through and never refuse a valid request, and PostgreSQL retains
metadata only. F6 remains TASK-005; no benchmark was requested or imposed.

## Independent assignments and navigation

One fresh remediation validator covered all four prior findings, seven closure
scenarios, changed callers/consumers, prior passing rows and test proportionality.
This bounded repair retains the existing owners and shared Flights mechanism;
separate broad invariant/domain/maintainer reviewers were omitted because these
boundaries were explicitly included in that validator's closure scope and prior
specialist evidence remains applicable. A separate fresh focused validator
independently checked the proposed remaining proof gap before retention. Both
returned source-backed evidence; findings-validation.md records the result.
The orchestrator handled subject/evidence checks and report assembly.

Navigation: raw-key ingress and authorization → GatewayApiKeys/AuthorityCache
root resolution → GatewaySnapshots tenant configuration and metadata slots →
selected-secret completion and pinned catalog → usage admission/settlement →
background aggregate publication/drain and provider dispatch. Flights remains
the shared participant/lifecycle owner. Actual production SQL capability types,
tenant handling and consumers remain covered by the prior review; the latest
diff changes no SQL migration, query or wire contract.

## Reconciled acceptance matrix

Scenario numbers below refer, in order, to the seven existing r1 remediation
closure rows. This matrix reconciles their proof with the original acceptance
rows; it creates no additional requirements.

| Existing requirement / scenario | Implementation and assertion / execution evidence | Result |
|---|---|---|
| F2; closure 1: cold negative root/Card supersession | AuthorityCache root_graph and GatewaySnapshots slot generation loops reject old fills. gateway_cache_root_notifications holds the cold negative read, commits insert, observes notification, then releases; original caller resolves current graph with two generation reads; genuine absence stays absent. | PASS |
| N4; closure 2: committed configuration/credential supersession during cold preparation | Tenant share loops on the generation fence. gateway_cache_snapshot_supersession proves the local algorithm using synthetic capture.version/direct invalidation. gateway_cache_snapshot_reload changes no stored configuration; remote_preparation checks unchanged keys; rotation/revocation tests wait for reload first. No connected held-cold-load → committed change/listener → original request/provider assertion. FIND-TASK-010-1 remains EVIDENCE_GAP. | FAIL |
| N1a/F2; closure 3: delayed join and publication ordering | API-key, root and metadata initializers recheck memory and publish before Flights.share retires. gateway_cache_exchange_single_flight injects a completed fill between outer miss and join; no extra exchange occurs. Existing shared-owner lifecycle proof remains applicable. | PASS |
| N4/F5; closure 4: background/foreground reload coalescing | GatewaySnapshots reload routes through generation-keyed shared loading. gateway_cache_snapshot_reload observes one configuration SELECT for foreground/reload, and another invalidation forces a new load/Arc despite a prior entry. | PASS |
| F4; closure 5: cancellation and commit-owned spend | GatewayUsage changes/persisted acknowledge only captured committed generations. gateway_cache_spend_publication holds a real INSERT with a PostgreSQL table lock and observes its wait, cancels after capture, settles newer spend during a later write, and drains to .75. Existing SDK restart/cost proof is retained. | PASS |
| N3/F2; closure 6: complete warm request zero SQL | gateway_cache_root_and_attribution warms raw-key/root/authority/snapshot/usage/attribution and a pinned catalog; request StatementCapture has a nonempty cold witness and an unfiltered empty warm take(). Production workers remain active. | PASS |
| N2; closure 7: pending exchange eviction | gateway_cache_exchange_generation holds exchange 2, evicts while pending, and requires every current waiter to receive successor jwt-3 with exactly three total exchanges and a subsequent memory hit. Fixed expiry and isolation checks remain. | PASS |
| N3 first-use readiness/admission; N1a exchange coalescing; F2 attribution | Existing first-call, exhaustion/no-dispatch, deadline, rooted/outside-root and per-call recording assertions remain; affected protocol and full warm evidence are covered above. Focused SDK/server logs pass. | PASS |
| N5 authority recovery; N1b authority fills; N1c catalog sharing | Prior source-backed evidence remains valid. Focused authority PG tests and SDK current-authority journey pass; stored catalog revision sharing/pin assertions pass. No affected contract or dependency was removed. | PASS |
| F4 cutover, absolute totals, isolation and Bifrost costs | SQL/migration and cost semantics are unchanged in this remediation. Prior migration conservation, two-server/tenant and projection evidence carries forward; updated usage cancellation test and SDK budget_drain pass. | PASS |
| F5 catalog/usage notifications | Existing commit-driven catalog/usage tests and two-replica SDK shared_changes pass; current reload sharing covered above. Tenant cold replacement proof remains qualified only by closure 2. | PASS |
| F7 metadata-only projection, batch/file/page reads | No SQL/projection production changes. Generic slot protocol is corrected at its owner. Existing batch-row PG and HTTP batches journey pass; prior migration/storage checks remain valid. | PASS |
| SQL/RLS, tenancy, storage and repository invariants | Prior PASS rows remain applicable; no new production SQL or per-call rows, dependency, public projection or duplicate lifecycle owner. Recorded tenant/dependency checks pass. Direct formatting and diff checks pass; supplied Clippy/codegen checks pass. | PASS |

No regression was found in the rows that passed r1. Findings 2, 3 and 4 are
closed; finding 1's implementation correction and root proof are accepted, but
its configuration/credential consumer proof is incomplete. Detailed retained
finding evidence appears once in findings-validation.md.

## Conventional fixes and test proportionality

The changes use the expected generation-keyed flights, memory recheck after
join, publication before retirement, and commit-acknowledged usage generation.
They extend existing structs and keep one Flights lifecycle owner. The added
tests force distinct cache-specific races rather than merely spawning concurrent
tasks: delayed join, superseded generation, pending exchange invalidation and
cancelled real SQL publication. No added test was found not to earn its place.
In particular, gateway_cache_snapshot_supersession earns local protocol coverage;
its limitation is the broader closure claim, not redundancy or triviality.
No operational 99% hit-rate measurement is claimed.

## Execution and limits

Evidence root:
/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-wyrd-ui-refresh/962c14f9-149f-4ef2-a27f-dd4a8e50721f/scratchpad/.

Inspected r1final/run.sh, summary and actual logs, rather than treating the
implementer's count summary as proof. They show runtime 3/3, server inline 6/6,
server PG 7/7, auth PG 3/3, SDK status journeys 7/7 and gateway HTTP journeys
2/2. pg.log reports server=0 auth=0 sdk=0 testing=0. The implementation worktree
name is historical; the six/seven selected server test names include the new
remediation cases. Assertion tracing establishes what those passing runs prove.
Tenant/dependency/diff logs also report success. Unchanged SQL migration proof
is carried from r1; it was not rerun for unchanged SQL.

Supplied review-TASK-010-r2-checks.log was inspected: workspace all-features,
all-targets Clippy and server binary Clippy finish successfully; codegen:check
then completes and the log ends exit 0. Package-bin warnings are not failures.

Direct verification in this immutable checkout:

```text
mise exec -- cargo nextest run --locked -p wyrd-runtime --lib -E 'test(/^flights::tests::/)'
3 passed; run 1b807380-f89a-4377-8444-27983a0e5272
mise exec -- cargo fmt --all -- --check
exit 0
git diff --check 6acec0c9e 9d441a115
git diff --check 212871fff 9d441a115
both exit 0
```

PostgreSQL journeys were not rerun: Docker access is denied at
/home/thorrester/.config/colima/default/docker.sock; pg_isready is unavailable.
No permission escalation was attempted. Those behavioral conclusions use
recorded execution plus independent source/assertion inspection, not an inferred
pass from the environment limit. No benchmark or broad gateway suite ran.

The six broad failures retain exactly their r1 classifications/owners: capture
population assertions in compatible/resilience/native and the peer timing
fixture remain TASK-005/capture-proof owner work; the two Vault failures remain
managed Vault lifecycle evidence. They are not passing proof and are not new
TASK-010 production defects.

## Disposition and convergence

FIX_REQUIRED for FIND-TASK-010-1 only, narrowed to the existing scenario 2
evidence gap. Remediation: TASK-010-R2-cold-preparation-proof.md. No production
change is demanded solely for missing proof. This round closes three findings
and six closure scenarios; no fix-induced regression or expanding expectation
was retained. The next scope is one connected cold-preparation race test and
accurate closure evidence, rather than another implementation redesign.

Only review records were written. Source/tests were not edited; no commit,
push or git config was performed. TASK-010 completion is not granted.
