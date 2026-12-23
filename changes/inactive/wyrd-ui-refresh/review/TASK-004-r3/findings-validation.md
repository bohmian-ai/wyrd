# TASK-004 r3 focused remediation validation

Recommendation: PASS. FIND-TASK-004-7 is closed. No blocking finding remains and no new finding is proposed.

## Immutable subject and scope

Candidate: 7a936a5abbb2e9c3114bc0e2d145c62c42e26172. Prior candidate: 4184fb76f0f58fe3fe2fb90e34187a866e241a36. Documentation remediation: e60de60d4d3313be5a9b343221018f30eca610f1. Merge second parent: 3a55468250bb699e73ad4c7e1b86dceb70de6f72. Cumulative base remains 133a30034328be11a255e18d28c4d5dec1db5a24.

Contract: changes/active/wyrd-ui-refresh/spec.md revision 4. Original task: tasks/TASK-004-usage.md. Prior validation and verdict: review/TASK-004-r2/. Remediation: review/TASK-004-r2/TASK-004-R2-rustdoc.md. Applied the maintainer-designated revised task-review skill from the wyrd-ui-refresh worktree, current instructions, root and applicable TypeScript instructions, workflow, testing and maintainer-style guidance, item-documentation rules, and the owning usage/accounting/security architecture sections.

This review checks the sole residual documentation finding and TASK-004's specified merge resolutions. It carries forward unchanged behavioral acceptance from r2 and does not restart discovery or audit unrelated TASK-006 work. The reconciled acceptance matrix and boundary assignments are recorded once in verdict.md. FIND-TASK-004-1a and FIND-TASK-004-3 remain rejected; FIND-TASK-004-8 remains accepted under the implementation-plan.md Orchestrator decisions. No stronger replay guarantee, unpublished-stage inspection, commercial billing behavior, benchmark or extra runtime machinery is required.

## FIND-TASK-004-7 — CLOSED

Validation disposition: CONFIRMED CLOSED against the existing mandatory rustdoc authority. git diff 4184fb76f e60de60d4 contains exactly 15 inserted rustdoc lines in crates/vala/vala-bifrost-redux/src/usage/tests.rs. The cumulative change to that file remains exactly those 15 documentation lines; executable code and assertions are unchanged.

- batch, lines 37-54: its Panics section at 39-42 names inconsistent Arrow fixture lengths and types, matching RecordBatch::try_new(...).expect("fixture batch").
- bytes_of, lines 56-73: its Panics section at 58-61 names fixture failure, metering refusal, missing dataset summary and a non-singleton hour/source summary, matching its expect and assert_eq paths before indexing.
- shredded_variants_count_as_their_reconstructed_json, lines 339-364: its Panics section at 342-345 names JSON conversion, layout and shredding failure, the bytes_of failure conditions, and an incorrect reconstructed 30-byte result. These match its existing expect calls and final assertion.

The correction is complete at the existing owner without production changes or weakened tests. The prior intent/Errors documentation closures remain valid. Source inspection is sufficient proof for this documentation correction; a new behavioral RED or runtime scaffold would not establish an additional required property.

## Merge preservation checks

Compared the affected paths against both parents rather than treating all merged TASK-006 code as TASK-004 remediation.

- crates/wyrd/wyrd-mcp/tests/bifrost/mcp/discovery.rs:32-100 retains the 66-entry advertised catalog. Relative to the second parent the only changes are 65 to 66 and insertion of usage.read at line 64. Existing catalog assertions at 188-192 require the complete count; the discovery journey also checks catalog names/order. Latest implementation evidence records both discovery tests passing after the merge.
- sdks/wyrd-sdk-ts/wyrd/src/card-types.ts:7763 retains usage in Resource and adds platform_telemetry. This matches the two Rust variants and wire strings in crates/wyrd-spec/src/auth/permission.rs:171,207,315,324. Against the remediation parent this is the generated file's only change. The latest implementation record states codegen:regen and passing codegen:check; there is no evidence of a hand-authored alternative contract.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/_gallery/+page.svelte:16-18,52,405-419 preserves both StackedBars/STACKED and LineChart. Comparison against each parent shows the other's component was added without removing its own. The usage chart composition remains the remediation parent's; the added performance chart uses its own local fixture. Production Usage route and StackedBars executable code are unchanged by this resolution. The latest UI check records 149 passing tests.
- crates/wyrd/wyrd-testing/tests/bifrost/forge/partition_expiry.rs retains both appended journeys: platform_diagnostics_expire_under_their_deployment_horizon at 635 and usage_history_keeps_thirteen_months_by_default_and_longer_by_policy at 839. The usage helpers and full usage journey are unchanged from the remediation parent. Its assertions still check the 13-month default, refusal of 12 months, exact old 40 bytes under a 24-month policy, actual Forge expiry after clearing that policy, no resurrection on re-extending retention, and surviving recent 2 bytes. The append from TASK-006 does not replace these assertions or introduce shared mutable fixtures.
- crates/wyrd/wyrd-testing/tests/bifrost/server/expiration.rs is identical to the second parent. At 325-341 cross-tenant GET/PUT/DELETE still require not-found responses. At 344-353 the outsider list must be an array containing none of the first tenant's dataset name, allowing its own deployment tables. At 355 onward the first tenant's unchanged policy and existing audit assertions remain. The prior exact built-in-list assertion is replaced by this direct isolation assertion; the supported refusal and nonmutation promise is preserved.
- crates/vala/vala-bifrost-redux/src/forge/expiration.rs is identical to the second parent. Forge::declaration at 66-82 handles query history and the exact system diagnostics binding specially, then delegates every other table to table_expiration. Usage therefore retains its existing UsageHourlyTable declaration. Discovery at 104-118 retains expirable_builtins and only appends diagnostics; planning at 155-166 and claimed-commit revalidation at 235-242 both resolve by tenant/table and derive the cutoff through the existing PostgreSQL owner. No usage-specific declaration or path is displaced.

The existing owner still connects authorized usage reads to the tenant's retained history; the merge neither changes its accounting inputs nor substitutes platform diagnostics for tenant usage. The merged Forge work adds no TASK-004 behavioral ambiguity requiring a new specialist or contract revision.

## Carried-forward behavioral proof

The source-backed r2 acceptance rows remain valid for REQ-012/S01a-c (logical meter/source exclusions), REQ-013/S02a-c (background staging/publication/recovery and no foreground dependency), REQ-012/014/S03a-b (logical object/Gateway inventory intake), REQ-015/S04a-d (stable bounded delivery, deduplication and recovery), and REQ-001/016/030/S05a,c,d (shipped SDK/MCP/HTTP/browser results, permission and tenant boundaries, freshness, CSV, local chart state and exact query-shape checks). These paths were not changed by the rustdoc fix or the specified merge resolutions. No area is reopened without an affected material behavior.

REQ-016/031/S05b retention is carried forward with the direct Forge fallthrough and preserved usage journey checks above. The latest task record supplies 80 passing usage/table/server units and two passing MCP discovery tests on the merged candidate. r2's prior execution records supply focused retained-history/expiration, Rust, Python, TypeScript and actual-browser proof, including the inspected exact-result and negative assertions; those are prior executions, not new runs here. TASK-006's own C9 evidence corroborates the shared Forge path and server expiration journeys before this merge; its listed three partition-expiry tests are not misrepresented as execution of the newly combined four-test file. The preservation comparison, rather than a claim of new combined runtime execution, supports reuse of both parents' relevant evidence.

## Verification and limits

Independently inspected the direct remediation diff, both-parent merge comparisons, relevant final source/assertions and evidence. git diff --check 4184fb76f HEAD passed. HEAD remained 7a936a5abbb2e9c3114bc0e2d145c62c42e26172 and source/tests remained untouched.

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-004-r3-lints.log records cargo clippy --locked --workspace --all-features --all-targets -- -D warnings, finishes successfully and ends exit 0. Its paths identify the implementation worktree; it is supplied candidate evidence, not an independently executed lint run in this checkout. The latest TASK-004 implementation record reports passing fmt, lints, codegen:check, UI checks, usage units and discovery journeys.

An attempted mise exec invocation failed before executing its command because mise could not create the trusted-config symlink under read-only /home/thorrester/.local/state/mise/trusted-configs. CodeGraph MCP was then used for source navigation; file/symbol queries that did not surface the targeted source were followed by bounded direct source inspection. No Rust, Docker, pnpm, formatting, generation or behavioral command is claimed as newly executed. Available supplied execution evidence and source inspection are used under the maintainer's explicit allowance. No runtime failure or new evidence gap is inferred from the sandbox setup restriction.

This round closes the previous round's documentation-only remainder. There is no incomplete correction, fix-induced regression or expanding acceptance expectation requiring further remediation.
