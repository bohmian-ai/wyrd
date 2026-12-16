# SPEC_REVISION_REQUIRED

Acceptance review of [revision 3](../../spec.md) for the two parallel spike tasks only.
Hold the implementation handoff. TASK-001 requires plan corrections.
TASK-002 also requires a decision about the switch. The existing ready
headers are preserved as reviewed inputs. This is the first acceptance review.

## Subject and authority

Citation-engine WORKING_TREE at `f48f359877830303c9468ed8de91a173066cd519`.
No tracked diff in changes/active/platform-console. SHA-256 of the sorted
untracked packet sha256sum manifest, excluding review, was
`841d367dea936630bd2461ebc16b8a523fcf434003e8c04d8541acaba6e22f39`
before and after review. The source baseline in ../platform-console-spike
was `2e3712c5bb076bae572a68610d93b67b437ddbdf` with no tracked changes.
Its untracked older packet is outside the subject. The citation-engine
packet owns the instructions. The spike's current execution sources apply.

Apply spec lines 9–24 and decisions 11–12, foundation REQ-094/098,
verification-workflow-ui REQ-003, Wyrd browser session authority, and
the decision-complete, executable acceptance and TDD rules in
changes/spec-driven-development.md. No deferred redesign or engine change.

## Independent review

- [Behavior](task-review-behavior.md) covered both tasks, journey feasibility, shell and visual acceptance, integration and repository rules.
- [Invariant](task-review-invariant.md) traced shared async state, paging, selection, Live and read budgets.
- [Domain](task-review-domain.md) checked SQL, visibility, viewer and tenant isolation.
- [Validation](findings-validation.md) independently reconciled all nine proposals and checked coverage. These reviewers covered the relevant failure and ownership paths. No new persistent recovery mechanism, cross-tier implementation or substantial new architectural owner required a separate specialist.

## Scoped verdict matrix

| Approved scope | Planned proof and source boundary | Status |
|---|---|---|
| REQ-026, AC-020 | T1 §1 MetricsExplorer, same-document equal bounds, held response, Back and render observations | PASS |
| REQ-027–028, AC-021–022 | T1 §§2–3 compact click, shared execution fanout, real completed report, feedback and review selection | FAIL · 001-1, 001-2 |
| REQ-029, AC-023 | T1 §7 Home sections, selection, dashboard revision conflict and retry | FAIL · 001-5 |
| REQ-030, AC-024 | T1 §4 streaming, facet errors, independent support and Live | FAIL · 001-3 |
| REQ-031, REQ-014, AC-011/025 | T1 §6 and T2 §5 trace handoffs, selected detail, Logs, Query and metric controls | PASS for data paths, old URL control in 002-4 |
| REQ-032, AC-026 | T1 §§8–10 Gateway, Account, policy and replica revalidation, real configured and unconfigured checks required | PASS |
| REQ-033, AC-027, decision 12 | T1 §5 restricted grammar, typed binds, checkpoint replay, unfinished and paged populations, same-scope visibility | FAIL · 001-4 |
| REQ-001–004, AC-001/002/007 | T2 §1 temporary destinations, exact Verifier, keyboard, geometry, responsive switch and URL preservation | UNRESOLVED · 002-1, FAIL · 002-4 |
| REQ-005, AC-003 | T2 §2 viewer partition and sign-out | FAIL · 002-2 |
| REQ-006–007/009–010/012–013, AC-004/005/009/010 | T2 §§1,3–4,9 scoped Service filter, status, typography, real actions and inline evidence | PASS within milestone |
| REQ-015–017, AC-012–014/028 | T2 §§5–7 controlled dock, typed relationships, eight waterfall cases, graph topology | FAIL · 002-3 for graph, remaining plans PASS |
| REQ-034, decision 11, AC-016/017/028, INV-001–005 | spike-checks.md plus T1 §11, T2 §§8–9. Separate start, repaired and combined evidence, real read controls, 1/50 and 10/500, login approval, combined-only 24 captures and maintainer disposition | PASS for integration design subject to findings above |

The [validated findings](findings-validation.md#validated-findings) own
the evidence and corrections. Short IDs in the matrix have prefix
`FIND-TASK-`. TASK-001 has five gaps (001-1 through 001-5).
TASK-002 has three gaps (002-2 through 002-4) and one contract conflict
(002-1). Resolve whether the milestone keeps switching in Account or
authorizes authoritative shell discovery and its cost. Then repair the
planned controls and recheck both tasks and integration.

**Behavioral verification** covers planned proof only. No supplied
runnable candidate, runtime results or new screenshots were assessed.
**TDD** has a planned sequence, with missing controls identified above.
There is no implementation history to assess. No remediation implementation
or change to the approved packet is authorized by this report.
