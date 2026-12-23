# TASK-010-R2 — Prove current cold preparation after committed invalidation

Status: ready for implementation; review did not change source or tests.

Approved contract: SPEC-wyrd-ui-refresh revision 5, REQ-018, the original
TASK-010-gateway-cache-remediation.md and its N4/shared lifecycle obligations,
and closure scenario 2 in TASK-010-r1/TASK-010-R1-cache-fill-and-spend-publication.md.
Base: 212871fffa739e37c2d70fe909179bd67b7dd455.
Previous candidate: 6acec0c9ed76049adc415657a27489d3699e95a1.
Reviewed candidate: 9d441a11594ef046d6d811e52f3109092abdde6b.
Retained finding: FIND-TASK-010-1, narrowed to EVIDENCE_GAP.

## Outcome and gap

Prove that an original caller whose cold configuration/credential preparation
overlaps a committed change observes current preparation within its original
deadline and cannot dispatch with the obsolete configuration or selected secret.
The synthetic snapshot generation test proves the owner's retry protocol; the
existing PostgreSQL reload and remote-secret journeys do not connect a committed
replacement/revocation during that held preparation to its provider consumer.
The exact evidence and source locations are in findings-validation.md.

This is the unclosed r1 scenario, not a new product requirement or a demonstrated
production defect. No production change is required solely to close this gap.

## Correction boundary and closure

Extend the existing controlled GatewaySnapshots/provider test seam. Hold an
actual cold configuration load or selected-secret preparation, commit the
replacement/revocation through the existing owner on another connection, and
observe delivery of its real invalidation before releasing the old preparation.
Assert the result of the same original request: current configuration/current
selected secret for a still-valid request, or the proper current refusal for a
revoked credential. Observe provider dispatch to prove the obsolete preparation
was never used; retain the original request deadline. Use synchronization and
notification observations rather than timing sleeps to establish the race.

Use the existing real HTTP/SDK → WyrdTestServer + repository PostgreSQL → local
provider journey, with the existing remote-secret fixture where needed. This
single connected scenario maps to FIND-TASK-010-1 and r1 closure scenario 2.
Preserve immutable snapshots already held by admitted executions, cached
stale-while-reload semantics, genuine storage/KMS failures and refusal behavior.
Do not duplicate generic Flights lifecycle cases or add a new cache framework.

Update the TASK-010 closure claim and wait audit to the assertions actually
executed. Keep the passing generation, cancellation, usage, whole-request SQL,
root and key invalidation proof. No migration, new surface, benchmark, strict
cluster ceiling, or F6 pricing work is in scope. The six broad gateway failures
retain the owners classified in r1.

## Verification

Run the exact changed test through mise and the repository PostgreSQL lifecycle;
record its selected name, actual assertions and execution result. If extending
the existing remote-preparation journey, use:

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-testing --test gateway -P journey --run-ignored=all -E "test(=resilience::gateway_cache_remote_preparation)"'
```

Use the corresponding exact selector if the existing invocation owner seam is
extended instead. Run format checking and the affected lint/check tasks for the
actual edits; retain existing unaffected evidence. No broad gateway suite or
whole-change gate is required for this test-only gap. If the ordered test exposes
a production defect, correct it at the existing owner and run its affected
focused tests. Return the new immutable candidate and evidence to the caller;
do not initiate review or publish Git changes.
