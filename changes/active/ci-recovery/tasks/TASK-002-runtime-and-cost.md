---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-004]
depends_on: [TASK-001]
---

# Show where CI time and runner minutes go

Start with TASK-001's first recovered run. The [PR loop](../../../../.github/workflows/lints-test.yml#L130)
writes duration only after success. The [nightly loop](../../../../.github/workflows/nightly.yml#L68)
has no lane summary. Use existing Actions records and summaries for
[elapsed time and cost](../design/notes.md#prove-coverage-and-measure-cost).
TASK-010 uses the same job attempts for case outcomes. Keep the commands,
runner capacity and job plan unchanged. Estimate 200–450 handwritten lines.

## Acceptance

1. **Explain a run (REQ-004).** On the tested SHA, compare reported
   phases with job and step records. Distinguish queue, checkout, tools,
   services, cache outcomes, compilation and linking, tests, cleanup and
   reporting. Identify unavailable measurements as unknown. When the first
   of two lanes on a worker fails, its duration and failure remain visible,
   the job fails and the later lane is identified as unreached. Preserve
   skips and retries. Check the shared behavior once at its owner.
2. **Check the arithmetic (REQ-004).** Use overlapping jobs and a retry
   from recorded or representative inputs. Elapsed time runs from creation
   to the last required finish. Runner-minutes sum occupied time across
   jobs and attempts, excluding queue time. Mark in-progress summaries
   partial. Use completed Actions records after the run to include final
   cleanup and finish times. Leave missing totals unknown.
3. **Verify the consumer (REQ-004).** Inspect the actual Actions summary
   against the run. Keep scoped PR, full PR and nightly results separate.
   Link each observation to its event, run, tested SHA, job, attempt and
   lane so TASK-010 can use the same records. Verify distinct PR, push and
   nightly wiring. TASK-009 checks the completed nightly after authorized
   activation. No extra jobs, second reporting pipeline or time threshold.
