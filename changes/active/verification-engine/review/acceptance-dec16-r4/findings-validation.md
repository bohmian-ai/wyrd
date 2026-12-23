# Independent validation · round 4

## FIND-007-3 · REVISED · VIOLATION · VE-15

The [previous fixture issue](../acceptance-dec16-r3/findings-validation.md) closes. TASK-007:46–79 uses only public keyed submission in Rust. wyrd-client/src/verify/mod.rs:501–525 issues the key. verify_in_real_time.rs:857–890 demonstrates typed wait and reconnect. Only Python and TypeScript exercise the SDK removal hook permitted by TESTING.md:363–385.

The server selector can enqueue without a key on a bound runtime (pg_verification_routes.rs:231–246,3019–3040) and construct each JWT client (pg_hosted_artifacts.rs:280). Execution::connect_with rebuilds a handle. Status and details issue fresh requests (wyrd-client/src/verify/execution.rs:71–96,313–323) through service.rs:293,392 and inspection.rs:556. The planned publication hold, matching visible version and pair, pending clear and exactly one conditional deletion distinguish genuine retained reads from live-only reads. The same ID must recover the winner, File references and revoked denial. TASK-009:202–205 separately checks production eligibility.

The Rust rename introduced a selector conflict. TESTING.md:347–349 requires the same test names for a shared SDK story. TASK-007:52–65 and acceptance.md:105–109 assign one outcome across all three SDKs, authorized readback and denial. At acceptance.md:121–123 the Rust name describes that outcome while the other selectors still name retirement. Implementing those commands literally violates the shared-name rule. Using the shared name leaves the Python and TypeScript selectors stale.

Change only acceptance.md:122–123 to select `test_selected_execution_supports_authorized_readback` and `selected execution supports authorized readback`. Check that both normalize to the Rust name and each planned command still targets its real-time journey. Keep the language-specific setup and assertions intact.
