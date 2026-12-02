# CLOSE-002 r2 task review verdict

**Verdict: FIX_REQUIRED.** Retained finding: **FIND-CLOSE-002-4**
(`INCORRECT`, incomplete range lifecycle correction). Findings 1, 2, 3 and 5
are closed. No specification clarification is needed.

An engineer who changes only the time range for the same metric can still
receive group-key suggestions from the previous range. The request/cache
identity excludes the range, so the old request continues and its response is
accepted; reopening the picker also reuses the old result. This violates the
existing REQ-032 Metrics range-invalidation/cancellation requirement.

The full retained finding, source path, material consequence and independent
confirmation are recorded once in
[findings-validation.md](findings-validation.md). Correction and focused proof:
[CLOSE-002-R2-metric-key-range.md](CLOSE-002-R2-metric-key-range.md).

## Immutable subject and governing context

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh`.
- Original base: `40fbc7387d50c9bb1c5e9a9369b3079623f65acc`.
- Prior candidate: `5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691`.
- Reviewed candidate: `ceb4e81c1b9ad2c0a7813bbe2cd133aaf441307c`.
- Six remediation commits; reviewed directly with `git diff <prior-candidate> <candidate>`, cumulative original-base range available.
- Approved contract: `SPEC-wyrd-ui-refresh` revision 7, `../../spec.md`.
- Original task: `../../tasks/CLOSE-002-observe-verify-reconciliation.md`.
- Prior finding definitions, verdict and implementation evidence: `../CLOSE-002-r1/`.
- Governing references: root `AGENTS.md`, `changes/spec-driven-development.md`, `agent_docs/maintainer-style.md`, `TESTING.md`, applicable Bifrost table/row identity, creation-only schema and replay sections, approved Traces/Metrics page owners, and `.agents/skills/wyrd-ui/SKILL.md`. Unchanged cross-tier authority and evidence carry forward from r1. No nested AGENTS.md applies to the remediation's changed directories.
- [subject.md](subject.md) records navigation and excluded preexisting CLOSE-003 design drafts. Untracked r1 records are supplied review context; candidate source stayed unchanged. HEAD and source equality were checked at the end.

## Independent assignments and reconciled coverage

| Reviewer | Boundary | Report |
|---|---|---|
| `ponytail_rev` | Fresh remediation validation: five finding closures, affected paths, assertions/execution strength, original acceptance coverage and specialist reconciliation | [findings-validation.md](findings-validation.md) |
| `domain_rev` | Material persistent-data test deletion, supported replay coverage, schema expectations and authority count | [task-review-domain.md](task-review-domain.md) |
| `range_validation` | Separate focused validation of the validator's proposed remaining range-only path | [range-validation.md](range-validation.md) |

Root orchestrated and recorded the reconciled verdict, without reviewing or
validating its own findings. The domain specialist was selected because
removing recovery coverage extended beyond the original assertion correction.
The range reviewer separately checked the newly identified path before
retention under the existing finding ID. No additional repository,
maintainer, system or security specialist is required: this remediation adds
no new abstraction, SQL/tenancy contract, public projection or deployment
topology, and prior specialist coverage remains valid for unchanged behavior.

The **Reconciled acceptance matrix** in
[findings-validation.md](findings-validation.md#reconciled-acceptance-matrix)
is incorporated as this verdict's single matrix. S4 and S10 remain FAIL solely
for FIND-CLOSE-002-4. Other rows pass with prior source-backed evidence carried
forward and the new closure evidence identified there. No unrelated area is
reopened.

## Decisions and verification limits

The historical WAL fixture deletion is accepted under the architecture's
rebuild/no-migration rule. It tested an obsolete built-in schema. Supported
current-schema admission/replay still checks schema, digest, batch/request/fence
identity and byte-identical repeated replay. The independent domain reviewer
executed the exact replay and two updated table tests: **3 passed**.

The route cancellation proof is sufficient as composed. The browser demonstrates
upstream abandonment on metric supersession/departure; the route unit test
specifically proves `untilDeparted` wiring. SvelteKit already aborting GET
signals explains why reverting only that route change did not fail the browser
test; no alternative transport scaffolding is required.

The independent UI selection passed **3 tests** across two files, covering
estimate interaction assertions, Metrics route cancellation and Verify's stale
facet answer. Exact commands/results are in the reports. The reported full
1053-test Bifrost lane, three focused browser journeys, 199-test ui:check,
format/lints/docs checks are accepted recorded implementation evidence at the
candidate, not independently repeated full lanes. The remaining range defect
is established by two independent source traces; no runtime reproduction was
claimed for that newly checked path. Diff whitespace checks passed.

This is the first remediation review. It closed four findings and most of the
fifth; no two-unsuccessful-round convergence assessment is due. The next scope
is one existing host lifecycle's range identity and focused proof. Review did
not implement, commit, push, merge or start another review.
