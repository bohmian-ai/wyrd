# TASK-008 r3 focused closure validation

Recommended verdict: PASS.

Immutable subject: base 8a86f4a079751121e8fe2f062e4c3d4d0b5c9f4b; detached candidate f88013119f6d9e6a6f0fe8c550fb69a11896e187. Reviewed git diff 8a86f4a07 f88013119. The only code change is 95 added test lines in crates/wyrd/wyrd-server/src/components/rum/sql.rs. Merged change-branch planning and unrelated review records are excluded. HEAD and tracked source remained unchanged.

Authority: SPEC-wyrd-ui-refresh revision 6, REQ-027/028; architecture/wyrd-design.md Browser RUM at 2803–2856, especially final-sample p75 at 2841–2843; implementation-plan.md hard rule 2; original UI performance audit TASK-008.md; uiperf-008-r2/verdict.md, findings-validation.md and TASK-008-R2-exact-vital-proof.md. Revision 6 changes Verifier result attribution only; the relevant RUM requirements are unchanged from revision 5. Applied the maintainer-worktree revised task-review skill, root AGENTS.md, changes/spec-driven-development.md, TESTING.md, agent_docs/rust.md and maintainer-style.md. No nested AGENTS.md applies to the changed server path. CodeGraph preceded source tracing.

## UIPERF-008-3 — CLOSED

The remaining r2 EVIDENCE_GAP was populated proof of final-per-view selection, measured-view count and exact numeric p75 against the production statement. No production calculation defect was established in r2, and this round requires no production correction.

The new performance_takes_each_views_final_vital_exactly test at sql.rs:290–372 creates populated DataFusion input and invokes RumSql::performance directly at 341–351. It does not copy the aggregation into a test query. Its wrapper selects the vital section and casts returned count/p75 to the same scalar types consumed by the production decoder. Rum::performance_of at service.rs:1394–1403 consumes that same statement's n and p75, and assigns them to the returned vital summary at 1431–1435.

The six samples at sql.rs:311–318 cover four views. For v1, client time 2 replaces time 1, changing 100 to 900. For v2, equal client times have sequence 4/value 200 and sequence 3/value 600; the higher sequence appears first in input, so input order cannot stand in for the required tie break. v3 and v4 contribute 300 and 400. The sorted final population is 200, 300, 400, 900; continuous p75 interpolates one quarter from 400 to 900, yielding exactly 525.0. Including every update instead yields p75 550 with count 6; retaining the lower-sequence sample yields 675; retaining v1's earlier sample yields 325. Thus the fixture distinguishes the diagnosed failures.

The test asserts p75 is non-null at 362 and asserts the entire result vector equals exactly [("LCP", 4, 525.0)] at 372. This pins both measured views and exact arithmetic rather than mere row presence. One vital name sufficiently exercises the shared SQL aggregation; duplicating equivalent LCP/INP/CLS arithmetic or unchanged engine guarantees would not add required proof under AGENTS.md Testing.

TASK-008-rum.md:560 now describes those actual inputs, assertions and exact selector. The neighboring coverage/rate/resource row explicitly discloses that its SDK journey seeds no vital samples. The execution record at 624 reports one focused pass, ten RUM-module passes, format, Clippy and diff checks after integration at 21a88d55d. The recorded sequence-order mutation result is consistent with independently computed 675; this review did not modify source to repeat that mutation.

## Unchanged proof and regression boundary

The existing scan pin at sql.rs:233–277 still plans the actual production statement with RumEventsTable's schema, asserts one DataSourceExec and executes the empty result. Its proof remains the accepted SQL-owner scan pin, rather than a claim that every production Oracle topology literally has one physical leaf. No production SQL, query owner, decoder or consumer changed in this remediation.

The prior source-backed request, SYSTEM lookup, Oracle-execution, deep-link application-statement, empty/unsupported coverage, rate-cap and resource-limit evidence remains valid. UIPERF-008-1, -2, -4, -5 and -6 remain closed. No change justifies reopening them. The existing real-server/UI journeys remain consumer-path proof; the new owner test supplies the narrowly missing aggregation proof at the cheapest credible tier, without requiring another full journey suite.

The before/after table at task lines 589–604 remains present with HTTP requests, Postgres/Bifrost statements, sequential waves and measured five-run median browser latency. Raw runs and historical commit identities remain disclosed; this test-only round claims no fresh page timings. Its H/P/B counts agree with the carried-forward assertions. The separate four-scan versus single-scan measurements remain historical supporting evidence, not a disputed conventional fix or a benchmark requested in this round.

There is no new production SQL or migration. Existing metadata bounds and tenancy remain backed by 20261125008000_rum.sql:19,24–27 (tenant/name primary key, FORCE RLS and tenant policy), and 20261125008100_rum_read_indexes.sql:19–20 (tenant/service/name index). The latter migration's lines 8–15 retain the accepted bounded artifact-history probe indexes. The accepted events application/ingested_at pruning, hourly partitioning and application Bloom key are unchanged. Browser RUM resource visibility in architecture/wyrd-security-posture.md and Oracle tenant/source authority in architecture/bifrost-design.md remain untouched. No new per-row request, cache, materialized view, framework, permission/audit bypass, durable mutation or user-journey regression is introduced by adding this test.

There is no new public or durable contract, so wyrd-spec ownership, generated projection and WyrdError requirements introduce no additional implementation work. Existing production fallible methods retain Errors rustdoc and WyrdError; the new test has intent and Panics rustdoc at sql.rs:280–288 and returns no Result requiring an Errors section.

## Execution evidence and limits

The supplied review-uiperf-008-r3-checks.log ends with exit 0. It records workspace all-feature/all-target Clippy, server binary Clippy, UI checks with zero errors/warnings and 169 passing tests, and codegen in sync. It is lint/check evidence; it does not record the focused new Rust test's runtime. That successful execution is the explicit implementation record above, checked against the actual committed assertions.

After discovering owning mise tasks, this review attempted:

    mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::rum::sql::tests::performance_takes_each_views_final_vital_exactly) or test(=components::rum::sql::tests::performance_scans_the_range_once)'

It entered a cold dependency rebuild and was interrupted with exit 130 before either test executed. This establishes neither a fresh runtime PASS nor a behavioral failure. No mise, Docker or pnpm denial was observed; no external-service journey was rerun. The recorded successful focused execution and source assertions supply the behavioral evidence. git diff --check 8a86f4a07 f88013119 passed. No benchmark was run.

No blocking finding remains and no new finding is proposed. The two preceding unsuccessful rounds converged on this one existing proof gap; the candidate closes it with a conventional owner test and accurate evidence, without production redesign or expanded expectations.
