# Behavior review · revision 4 · acceptance recheck

**ACCEPTANCE_READY for FIND-007-3 (VE-10/15/16).** The remaining Rust fixture issue closes at plan level. Other evidence carries forward from [round 3](../acceptance-dec16-r3/task-review-behavior.md). No tests or benchmarks ran in this focused review.

Verified citation-engine WORKING_TREE at HEAD `d7d81b501930508cdf38680e3ef962417d508d2a`, tracked binary diff SHA-256 `3eba8286de8b29fcc62e4a685169a3a9f54d0a3ffa6646c8bfd709faff198a29`, sorted untracked manifest SHA-256 `ea29b29fb70b93b89f75d6a19445345bf76f13adf979c908201cafd0f3d9aeba` excluding this review directory.

TASK-007:52–77 and acceptance.md:121 agree on the planned Rust selector `verify_in_real_time::selected_execution_supports_authorized_readback`. It uses keyed submit, typed wait, reconnect, result equality and denial without the removal hook. Existing verify_in_real_time.rs:875,970 exercise reconnect and another principal. Only Python and TypeScript SDK journeys use the extra hook permitted by TESTING.md:363–385.

The planned server selector `inspection_uses_live_pair_then_retained_parent` still exercises the real Rust client. pg_verification_routes.rs:231–246,3019–3023 supports unkeyed enqueue and a bound runtime. pg_hosted_artifacts.rs:280 exposes the JWT client constructor. After matching published version and pair, conditional deletion must affect exactly one row. Reconnecting by the original ID then comparing completed status, result ID, verdict, details, File references and revoked denial before and after deletion catches a live-only reader. TASK-009 retains production eligibility proof.

## Focused follow-up · shared story names

The fixture authorization issue remains closed. The validator identified a separate, concrete naming mismatch. TESTING.md:347–349 requires common test names within a story. TASK-007:52–59 and acceptance.md:105–107 give all three real-time journeys the same user outcome, authorized same-ID readback and typed denial. Python and TypeScript additionally simulate retirement as setup. Their different controls do not prevent a truthful common name. The planned selectors at acceptance.md:122–123 should use `test_selected_execution_supports_authorized_readback` and `selected execution supports authorized readback` to match line 121. Preserve both removal checks and the Rust server case. This requires a selector correction under the explicit testing rule, with no change to behavior or proof boundaries.
