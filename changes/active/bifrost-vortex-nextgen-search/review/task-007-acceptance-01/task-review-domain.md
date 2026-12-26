# TASK-007 domain review

Acceptance mode, revision 4, cases 1–4. **ACCEPTANCE_FIX_REQUIRED** for case 2 pending independent validation.

Reviewed searc WORKING_TREE at `6ddd2ebe11b4d2eb7cb64b5d89ac989768ea649a`, binary HEAD diff `fa373e89138eca34caf498464606373e6bb6cd162cf695cab4e3e1e0b5d3be0c`, untracked content manifest `67fd8352741b36d0046c8883cfca998b7bb8d980a55a06392a4efa9394729161` excluding this review directory, task SHA-256 `61f713aae1cd80c56bad56c24260744b9ec2ec82d5d037e08cb84c4a2a8d0070`. The proposed operations have no baseline test delta or runtime evidence. TDD is `NOT_APPLICABLE`. No benchmark or predecessor suite was run.

## D1 · EVIDENCE_GAP · Nested tool content can alter default rarity undetected

REQ-017 (spec.md lines 604–614, 628–634, 649–652) requires explicit tool selection and distinct authorized content before winner restrictions. REQ-016 (582–587) assigns population establishment to Oracle. TASK-007 lines 121–137 and 233–249 require classification but never distinguish the authorized kinds supplied for statistics from a narrower request using kind-exclusive text.

Under `src/vortex/variant/history/`, `occurrences.rs:400–409` emits field and kind independently. A nested response retains the enclosing input or output field. `search.rs:189–211,574–591` can suppress it during winner filtering even if the new statistics walk counted every occurrence with that field name. The standalone sensitive path at `search.rs:895–951` uses a different binding. Existing `search_acceptance.rs:359–394` checks nested matching, without computing corpus statistics.

Case 2 uses the same decoded red fox for both kinds. Counting the excluded kind or dropping the restricted kind before distinct counting leaves the same set. A competitor outside the supplied view and a separate sensitive attribute do not exercise a nested response inside an admitted row. An implementation could pass yet change a visible score when a restricted response has unique text.

Keep the duplicate provenance check. Add a unique nested tool response, e.g. green owl, beside admitted input text in the same region. Supply text-only population eligibility and require unchanged N, tokens, df, scores and evidence versus removal. Then explicitly supply both eligible kinds in the same field as the existing kind variant, restrict winners to text and require the extra document and two tokens in the independent statistics and corresponding visible score, without tool evidence. Make the supplied eligibility distinct from the winner filter at the adapter boundary. Leave actual policy decisions to Oracle.

## Remaining scope

- Case 1 distinguishes changing the supplied corpus from filtering ordinary winners through exact and indexed E1. TASK-009 case 2 owns completeness on the authorized capture.
- Cases 3–4 bind the primary field to the same record, winning occurrence, original ranges and locator, including keyless ties, secondary matches beyond the retained prefix and failures after selection. The available inputs are `text/answer.rs:129–166` and `variant/history/search.rs:508–522`. Exhaustive comparison and exact coordinates can expose cross-record evidence substitution.
- TASK-012 lines 33–50 and cases 2–4 own delivery, revoked access and tenant isolation. This review makes no production authorization or wire-level claim. The component tests can establish only behavior on supplied inputs.
