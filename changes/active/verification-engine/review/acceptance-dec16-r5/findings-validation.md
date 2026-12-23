# Round 5 independent validation

## FIND-007-3 · CLOSED · VE-15

[Round 4 discovery](../acceptance-dec16-r4/task-review-behavior.md) and [validation](../acceptance-dec16-r4/findings-validation.md) identified the same remaining naming requirement in TESTING.md:347–349. I checked [the planned selectors](../../acceptance.md#L121-L123) against the three existing real-time integration files and [TASK-007 step 1](../../tasks/TASK-007-authorized-reads.md#L46-L79).

The pytest node now ends in `test_selected_execution_supports_authorized_readback`. Vitest selects `selected execution supports authorized readback`. Removing pytest’s prefix and replacing the Vitest spaces with underscores gives the exact Rust test name on line 121. Each command still targets its language’s real-time story.

All three journeys require keyed submission, typed wait, authorized inspection of the same ID and denial after revocation. Only Python and TypeScript simulate retirement between wait and inspection, as permitted by TESTING.md:363–385. Rust reconnects through the public SDK. The bound server case still uses an unkeyed execution, requires publication before conditional removal of exactly one row and compares status, winner, detail, File references and revoked denial after reconnect. A live-only reader would fail there. TASK-009 still checks production eligibility. The selector correction preserves those controls.
