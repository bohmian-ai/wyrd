# UIPERF-VERIFY remediation validation

Candidate: a73ac57124541796a19e4a798a2ed653b3975fe0. Base: 92a1d81fe7c6b4113941414f2a6420aa9f5dfa29. Approved specification: SPEC-wyrd-ui-refresh revision 6. Scope and reviewed commit selection are recorded in verdict.md.

The remediation reviewer checked the UI consumers, assertions and evidence. A separate domain reviewer checked SQL, record producers, contracts, tenancy and read authority. Each retained issue below received a separate focused source check. The supplied audit IDs and maintainer scope additions retain their identities; they are not presented as newly discovered requirements.

## UIPERF-UNOWNED-4 — standalone SYSTEM lookup remains on every inspection

Classification: VIOLATION. Validation: CONFIRMED. Closure: incomplete.

Authority: implementation-plan.md hard rule 2, the current cache-hit-zero-SQL ruling, and the original UNOWNED-4 inspection budget. The current review request explicitly asks whether this lookup violates the ruling or is outside scope.

Location: crates/wyrd/wyrd-server/src/components/verification/service/inspection.rs:549, especially the unconditional records call at 576; components/verification/service.rs:1260; crates/wyrd/wyrd-sql/src/queries/auth/service_accounts.rs:318.

Starting condition and trigger: a reader opens or refreshes a retained execution after identity/catalog/authority data are warm. Expected: no separate PostgreSQL lookup for a process-known SYSTEM identity. Actual: every retained read invokes records, which executes system_principal_id before resolving table authority. That function issues SELECT id FROM wyrd.auth_service_accounts WHERE principal_kind = 'system' AND status = 'active'. It is not a cache miss or a permission decision. The composed snapshot removes repetition between sections but retains this extra statement on every read.

Consequence: a mandatory hot-path invariant remains violated within the inspection path already covered by UNOWNED-4. The lookup is not excluded merely because its helper existed before this branch.

Smallest correction: reuse the tenant identity already resolved by its existing authority owner, or carry the necessary identity with an already required queue/authority read. Preserve tenant selection and SYSTEM authorization. Do not introduce an inspector cache, framework or materialized view. Pin the warm path's absence of a standalone SYSTEM lookup with actual statement capture, including a repeated inspection.

## UIPERF-UNOWNED-5 — review history still scans all retained input dates

Classification: INCORRECT. Validation: CONFIRMED. Closure: incomplete.

Authority: UNOWNED.md, finding 5, and implementation-plan.md hard rule 2 require bounded/prunable history and exact old pinned sets, with grouping before the set limit.

Location: crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts:1742-1769, reviewSetsSql; unit assertions at src/lib/ui-library.test.ts:4039-4047.

Starting condition and trigger: a Repository has review records spread across many daily execution_inputs partitions; the reader opens its current or an old pinned review set. Expected: bounded history acquisition, prunable exact pin lookup, and bounded member joins. Actual: the pr CTE filters origin, subject and JSON PR number/generation over every retained date without recorded_at bounds or a cursor. GROUP BY generation before LIMIT 26 correctly fixes counting sets, but does not bound the underlying scan. The pin query repeats the same all-time scan. The response still carries to_json(inputs). Dynamic member-time predicates and output timestamp equality are present, but no execution-plan evidence establishes input/output pruning.

Consequence: latency and work grow with retained history even when the response contains a few sets. The one-query composition is useful but does not close the original storage-work defect. No measurement disputes the audit target.

Smallest correction: use authoritative observation-time continuation at the existing review-history owner, with narrow header/membership fields. Where an arbitrary old generation cannot be found prunably from existing fields, use the narrow durable PR/generation projection or index described by the original audit, under the existing contract owners. Preserve old pins and missing-pin behavior; never impose an arbitrary recent cutoff. Prove grouping-before-limit, exact membership beyond 201 members, and partition/file pruning for every joined table with real dependency fixtures. Bifrost pruning is not established by a PostgreSQL index or max_rows.

## UIPERF-UNOWNED-12 — drift history still transfers full outputs

Classification: INCORRECT. Validation: CONFIRMED. Closure: incomplete.

Authority: UNOWNED.md finding 12 requires one selected-requirement score projection, latest 30 history records, no full output payloads, and explicit/proven pruning on both tables.

Location: crates/wyrd/wyrd-server/src/verification/inputs.rs:502-566, InputResolver::drift_history.

Starting condition and trigger: retained drift results have large outputs containing several requirements; the reader selects one drift requirement. Expected: SQL returns only that requirement's score fields for the exact latest 30 records. Actual: SELECT at 511 fetches o.output in full; Rust decodes that Variant at 533 and searches its requirements at 534-552. The method's narrow DriftPoint response hides the database-to-server transfer. ended_at <= through only excludes future partitions; no lower-bound traversal or physical-plan proof demonstrates a bounded older-history scan or output-side pruning.

Consequence: output transfer, decoding and older-history work scale beyond the requested scores. LIMIT 30 on result identities does not establish bounded source scans.

Smallest correction: project the selected requirement's scores in the existing server SQL read using the supported Variant operations, preserve exact latest-30 and oldest-first presentation, and use selected authoritative result times for output pruning. Add real large-output/old-partition proof; preserve old history without an arbitrary cutoff. No new cache or query framework is justified.

## Maintainer verifier_ref contract ruling — owning contract is absent

Classification: VIOLATION. Validation: CONFIRMED. This is an explicit maintainer scope addition, not a newly discovered audit finding.

Authority: the current request requires verifier_ref in architecture/bifrost-design.md and the wyrd-spec contract, projected on every shipped surface; root AGENTS.md places durable contracts in wyrd-spec. Spec revision 6 and implementation-plan.md's Verifier labels ruling define the result/input behavior.

Locations: crates/vala/vala-bifrost-redux/src/tables/fields.rs and tables/verification/{results,execution_inputs}.rs define the Arrow field; crates/wyrd/wyrd-server/src/verification/results.rs:615 constructs it; architecture/bifrost-design.md:2380 documents it. There is no corresponding result/input verifier_ref contract in crates/wyrd-spec. Occurrences there are unrelated operator-template text or graph-test locals.

Starting condition and trigger: a client or generator consumes the authoritative contract for server-written result/input references. Expected: the shape and invariants have a wyrd-spec owner and consistent shipped projections. Actual: the new durable field is defined by the Bifrost schema implementation and architecture prose alone. Dynamic Bifrost query/describe surfaces can carry it; that does not supply the required contract owner. The existing VerificationResult.verifier field and inspection SDK projections are not missing merely because they have another established semantic name.

Smallest correction: put the persisted result/input reference contract at the existing wyrd-spec verification owner and consume it from the schema/producer/projection owners. Regenerate affected projections and verify each shipped surface. Do not add unrelated duplicate fields to inspection types, aliases, a migration or a backfill. The producer paths and zero-lookup UI consumers already work structurally and should be preserved.

## FIND-UIPERF-VERIFY-1 — scoped performance and runtime proof is missing

Classification: EVIDENCE_GAP. Validation: CONFIRMED independently for the evidence record and the weak counter assertions.

Authority: the explicit review request's mandatory before/after table and pinning tests; UNOWNED.md verification requirements; root AGENTS.md Testing; revised task-review skill's evidence requirements.

Locations: changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md:1-156; crates/wyrd/wyrd-testing/tests/bifrost/server/verification_runtime.rs:8279-8425; supplied checks log.

Expected: a UIPERF-VERIFY evidence section with HTTP requests, SQL/Bifrost statements, sequential waves and measured median latency, candidate-bound focused execution evidence, and executable assertions on the actual target budgets. Actual: the task has no UIPERF-VERIFY evidence section. Its existing table measures unrelated Repository/index paths against ea8f60ea1, calls findings 3/4/5/12 open, describes superseded Card label lookups, and marks Verify/PR label latency not measured. It contains no group/inspection/drift before/after measurements. Those older records cannot prove this remediation.

The new group_inspection_reads_members_in_fixed_statements test compares only three captured vector lengths at 8419-8422. All zero counts, or equal repeated reconstruction in every case, pass. It does not assert the exact nonzero queue/authority/checkpoint/Bifrost budgets, distinguish transaction overhead, or prove the warm/cold catalog paths. UI mocks correctly pin composed operation lists and 1/50/51 paging, but cannot establish the hidden SQL work. The SDK/MCP tests one_inspection_answers_the_separate_execution_reads compare functional responses; they do not supply the missing budget assertions. No candidate-bound execution results for these focused runtime journeys are supplied. The checks log ends exit 0 and covers lints, UI checking/tests and codegen, not those live dependency scenarios.

Consequence: required performance closure and runtime behavior cannot be accepted on builds and source plausibility alone. This does not itself claim that every unexecuted path is wrong.

Smallest correction: strengthen the existing capture test to assert the target statement families/counts and its nonempty signal; add only the focused missing snapshot/pruning cases at their existing owners. Execute the narrow real-server SDK/MCP/UI scenarios affected by the contracts, with negative/tenant cases, and append honest candidate-bound results and comparable fixed-fixture measurements to the task. Existing shared machinery should be tested once at its owner; no broad suite, historical RED, benchmark lane or production change is required merely to repair evidence.

## Closed and excluded proposals

FIND-UIPERF-UNOWNED-2 is closed structurally by reading each result's own reference; low-frequency visible rows no longer depend on capped discovery leaders. UNOWNED-11 and the Verify-label portion of UNOWNED-16 use zero result-only Card lookups in Verify, Repository activity and review sets. Producer paths use resolved targets or loaded Verifier Cards, with no migration required. The remaining cards.get_by_ref/get_by_uid wave in execution.ts:147-156 loads the Verifier definition and graph; it is justified and is not a label defect.

Full UNOWNED-16 list/discovery composition, other UNOWNED findings and merged change-branch work are excluded. No new cache, materialized view or framework was introduced by the reviewed remedy. No additional correctness, tenancy, audit or durability regression was established. Missing runtime proof is retained explicitly rather than converted into a claim of such a regression.
