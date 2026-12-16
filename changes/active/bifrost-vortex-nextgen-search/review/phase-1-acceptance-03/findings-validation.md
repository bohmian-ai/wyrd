# A1 remediation acceptance review, attempt 3

**ACCEPTANCE_READY for TASK-002 cases 1–3. FIND-002-2 closed.** Approved revision 3, REQ-016 and REQ-018. This decision covers acceptance test fitness only.

I compared all six files in the [prior review](../phase-1-acceptance-02/verdict.md) archive with the current archive and verified each against the working tree and manifest. Only [TASK-002](../../tasks/TASK-002-a1.md) and [a1.rs](../../tasks/acceptance/a1.rs) changed. The sole Rust addition is line 283. The starting tracked patch is unchanged and the untracked delta outside review outputs contains only these two paths. No production or dependency change affects the prior behavior and invariant reviews. This local assertion adds no boundary needing further specialist review.

| Scope | Evidence | Result |
|---|---|---|
| A1 case 3, occurrence scratch | Lines 416–418 force oversized fallback. Lines 305–336 establish a retry without publication and call recovered. Lines 100–132 consume the entire fallible stream against independent expected tuples. | PASS |
| A1 case 3, control and isolation | Lines 249–258, 280–289 and 374–382 plus the revised task probe contract | PASS |
| A1 cases 1–2 and remaining case 3 checks, E1 cases 1–5, L1 case 1 | [Prior validated rows](../phase-1-acceptance-02/findings-validation.md) carry forward unchanged. | PASS |

The [remaining bypass](../phase-1-acceptance-02/fallback-validation.md) was a temporary uncharged allocation released before return. Line 283 now inspects the same read work before the balance check and reset. The observer must exist, respect the 32 MiB ceiling and report zero unadmitted growth and zero growth following refusal. Passing false allows streaming without growth. Decode still requires separate positive growth and admission. The revised task requires independent capacity observation and an isolated uncharged temporary growth during the 2,048-part fallback. That mutation must fail line 252 despite correct tuples and zero final balance.

Both Rust sources passed the TASK-001 Rustfmt command. All three A1 test names match the exact TASK-002 selectors at the intended history module destination. That module is absent. Under the [new capability rule](../../../../spec-driven-development.md#tdd-execution), RED remains deferred and TDD is NOT_APPLICABLE. Verify installed bytes, real observer wiring, all three executions and the mutation at first executable review. No compilation, runtime control or integrated result is claimed. A2 and L1 case 2 remain outside scope.

## Wyrd WORKING_TREE identity

| Input | Digest or revision |
|---|---|
| HEAD | `b6ed5d2af6a4bffbeb230ac196076a2b34bc7547` |
| Binary diff | `f1cb02f54a7db47a283de656058186c828ba59af706796d4367ac114228a2fff` |
| Sorted untracked SHA-256 manifest excluding packet review outputs | `c0291bb6a47cfe035c1e96c9780a7a41f30a238c3e609349310710287b40e23b` |
| Prior archive | `67f8f075f5a2cd10643ec0efbdf37c75efcde71f2798d6fc1e27f25d29cecd44` |
| Current archive | `98a11952ec6301f5ae80acc291e52bf76e8593db156cc87e1aa39649b4c524ae` |
| Current candidate manifest | `2a5d8f65aa892e0f7397aa582e90d6b2acdf9e56f6798ce7f5f9a5c67d349ccc` |
| A1 source | `ed6aed9d7b062111c78ecfb588bdd752ee4b53395663e603f7d8e2d7dd512be7` |
