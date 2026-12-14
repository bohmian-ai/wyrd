# TASK-003 · Independent acceptance validation, revision 2, round 04

**ACCEPTANCE_READY for the proposed tests. FIND-003-4 closure CONFIRMED.** No new blocker. This validates the proof design before implementation. No passage behavior has passed execution yet.

## Subject and scope

Wyrd WORKING_TREE at HEAD `f7aedde3cfc531952a18438f234c5457324bf602`. Verified binary HEAD diff SHA-256 `7b8c815c1af8d7ebc59817e0bbaa0040f70280450be547f37a1395c0a954f26a`, 40 untracked files excluding this packet's reviews `7bb3072f064589a083735f6bb83c5020180734b9467c63ae9e4dffccd225b052`, and shared test snapshot `1334c9fb19052781b3aa92645524afc343290f6f75bc782fc0920a8eb0bca8a7`.

Compared [review 03](../acceptance-003-r2-03/verdict.md), /tmp/pc-r203-blocks_agent.rs, /tmp/pc-r2-before04, HEAD for initially clean tools.rs and workspace/pg_tests.rs, cumulative changes and untracked inputs. The only new runtime-file hooks are test-only. Existing workspace staging, dependency and architecture changes precede this remediation. Applied [approved R1–8 and A1–4](../../spec.md), [original scenarios and commands](../../tasks/TASK-003-citation-precision.md), architecture/wyrd-design.md 2328–2444, root and Python rules, TESTING.md 341–357, maintainer style and implementation workflow.

## FIND-003-4 · closure CONFIRMED · scenario 4, R7 and A4

I agree with the [invariant review](task-review-invariant.md). Hosted tools/pg_tests.rs 1325–1479 changes the actual Verifier declaration for passage and omits precision for source. The validated spec enters engine.run. Vala blocks/agent.rs 543–555 opens the toolset via hosted/blocks.rs 468–510. HostedTools::open at tools.rs 224–341 creates the registry and invocation. The task-local observer takes that invocation before registration, retaining the registry shared with the normal ToolSession. The test removes only empty scratch for the separate Invocation::cite branch. The ordinary artifacts.open path with scratch remains covered in pg_citation_index.rs 3277 onward.

Workspace::read_evidence calls issue, and Invocation::cite uses the workspace or issues directly. EvidenceReferences::issue_with and resolve at Vala blocks/tools.rs 494–516 operate on shared attempt state. Normal review and settlement read it at blocks/agent.rs 587–620, 827–855 and 946 onward. Neither hook supplies policy or fabricates IDs. The paused future is dropped with the invocation after synchronous inspection. A returned reader then measures surviving custody independently of the workspace. This tests cancellation at open. The full hosted tests separately cover model delivery and settlement.

- Workspace/pg_tests.rs 305–end checks equal JSON pointers, a 3,999-byte UTF-8 delta, shared reader, isolated retry and ordered refunds. The source control still requires zero after cancellation. The 3,999-byte headroom begins after projection. Independent projection, known clone and fitting retry distinguish a premature 4,000-byte copy from decoding. Busy, prior ID, absent next ID and baseline restoration prevent a late refusal or leaked issuance from passing.
- Tools/pg_tests.rs 1096–1323 calibrates one unit against two, checks offered and predicted IDs, earlier resolution, refund and complete retry. An atomic refusal of both units is valid. The separate 32,767-byte headroom excludes even one 32,768-byte copy before refusal and checks surviving custody after retry. The previously demonstrated generic failures remain probe controls only.
- Hosted tools.rs 558–565, 788–813 and 1054–1067 offload read and selection. Workspace charge and registry locks cover synchronous emission only. No hook introduces a production wait. Recheck policy propagation, thread placement, allocation sizes, waits and release paths on the implemented source.

## Other rows and execution

The revised blocks_agent.rs 1975–1996 finds the reference alternative by property. Exact length plus both distinct members rejects missing, extra and duplicate entries in either array while allowing reordering. The alternating precision, request count, original Prompt and direct citation checks remain. FIND-003-1 stays closed.

Carry [review 02](../acceptance-003-r2-02/findings-validation.md) scenarios 1–3 including FIND-003-3 and FIND-003-5, and [review 03 system evidence](../acceptance-003-r2-03/task-review-system.md) closing FIND-003-2. The checked-in Cards, Python provider, independent readback, claim and drift assertions, operational failures, PR extraction and CSV final-turn discriminator are unchanged. TASK-005 retains connected projection checks. No new recovery, authorization, persistent-state, cross-tier contract or production ownership change requires another specialist.

Scenario 4 retains pg_citation_index.rs 2499–2778 and 3040 onward. Explicit cold, warm and oversized comparisons, restart and grouped lookup controls passed. Compact replies fit before expansion. The observer checks the live ledger before payload allocation, catches a known early copy, requires fitting signals and checks refusal without further validation or residual charge. Recheck these assumptions and the automatic comparisons on the implementation.

Inspected /tmp/task003-review04-{3,5,6,7}.log against the exact task selections. Respectively 2/8, 3/6, 1/3 and 6/10 passed. Both hosted source controls reached real issuance. All 15 failures were unsupported citation_precision declarations, including all five new custody cases. Prior unaffected selections 1, 2, 4 and 8 retain their recorded limits. Python fixture setup errors provide no behavioral RED.

## History and convergence

No TASK-003 production edit intervened. Declaration RED precedes implementation. The five revised cases have yet to run their passage assertions. Require successful execution at candidate review. The third remediation closes the prior incomplete policy setup without a new obligation or regression. No unresolved specialist or proof gap remains for acceptance.
