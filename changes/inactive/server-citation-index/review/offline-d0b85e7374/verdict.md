# TASK-001 offline R3 review

**FIX_REQUIRED** for [revision 1](../../spec.md), [TASK-001](../../tasks/TASK-001-server-citation-index.md) and [R3](../offline-ece03d373f/TASK-001-R3-memory.md). The sole blocker is [FIND-001-18](findings-validation.md#find-001-18--inv-r3-01--confirmed--violation). See [R4 remediation](TASK-001-R4-scratch.md).

Candidate `4bf3411f26fccd6019671ca57eb6a4e1b77ad32d`, prior `5ece63df5d2212cc757203b31a9360a8bca09458`, cumulative base `7583880a48539519a6f202cf4afb644251ed9981`. The review snapshot is in an isolated temporary clone. The branch remains at `c13825683ecca7b86ea45b365fe8aecce3a161de`. The SHA-256 of `git diff HEAD -- crates` was `d0b85e7374d682ecd5108460c2d9acdb837645b66a7b0185de7dd314ca63520e` before and after review, matching the tested sources. The R3 delta spans eight Rust files.

Three independent GPT-6.3 Astra sessions used medium reasoning. [Remediation review](remediation-review.md) checked behavior, owners, evidence and prior closure. [Lifecycle review](invariant-review.md) traced resource ownership, cancellation and retry. [Independent validation](findings-validation.md) reconciled their conclusions by tracing an Agent step timeout before session registration. The primary review's acceptance of the memory fixes stands. The separate workspace scratch violation prevents acceptance overall. These assignments cover the changed parser, decoder and workspace boundaries. Unchanged clients, tenancy and schemas carry forward [prior validated coverage](../offline-ece03d373f/verdict.md).

| Scope | Disposition |
| --- | --- |
| REQ-001–005, scenarios 1–4 | FIND-001-10, 16 and 17 close. Restart, typed fidelity, authorization, alias reuse and memory evidence stand. REQ-003 scenario 3 remains open for scratch custody. |
| REQ-006–008, scenarios 4–6 | Client removal, server parser ownership and authority evidence stand. |
| REQ-009–010, scenario 7 | Offline evidence stands. Live pilot deferred by the maintainer. |

Findings 1–9 and 11–15 remain closed. The reviewers inspected the 99 recorded passing cases and corrected lint run. They did not rerun the tests or reproduce the timeout interleaving. No live or cloud conditional-create proof is claimed.

R3 changes local disk scheduling by awaiting each cold write. The [approved read budget](../../spec.md#boundaries-and-acceptance) permits one internal index GET on a miss and a conditional create on successful cold extraction. No new or moved PostgreSQL, Scribe, Bifrost, Vault, public HTTP or object storage wait was identified in R3.

The earlier buffered writer also allowed outstanding disk work. This is a missed workspace lifetime defect found through the changed writer. R4 is confined to keeping the existing scratch reservation through cleanup and descriptor closure.
