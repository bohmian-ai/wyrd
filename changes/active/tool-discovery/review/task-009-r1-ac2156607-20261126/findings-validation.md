# TASK-009-R1 independent remediation validation

Recommended verdict: **PASS**. All four retained findings are closed; no new
blocking finding was proposed.

## Subject and independent scope

Candidate `ac2156607d7bc15ed1556c0a5111f4588ba0d18a`; prior candidate
`c5f915fbcdbda461e997e9751a9779fdcdb12e3e`; original base
`e4267375016073e74462c74babf1c6be0b6b669a`. Authority is approved
SPEC-tool-discovery revision 2, REQ-030–035, the original TASK-009, and the prior
validated findings/remediation task. The exact local packet identities are in
[subject.md](subject.md). Four linear commits preserve ancestry.

This fresh remediation validator inspected the actual eight-file remediation
diff, prior verdict and validation, original task/evidence, approved requirements,
root and Python AGENTS, workflow, TESTING, maintainer/Rust guides, and relevant
Agent execution and security authority. CodeGraph preceded source tracing.
Coverage includes ControlTool/Dispatch/result delivery, Remote construction and
the attempt-pinned source, Invocation spawn/blocking/abort/settlement and their
test consumers. This report is independent of the implementer's closure claims.

The skill's default one-reviewer remediation assignment is sufficient: all four
changes are bounded corrections at existing owners; concurrency expertise is
applied here using the prior invariant specialist's source-backed diagnosis.
There is no new scheduler, authorization mechanism, storage contract, SQL, or
provider transport. Prior domain, invariant and repo evidence remains applicable
outside these affected paths. A separate specialist would duplicate the scoped
closure review; no required expertise or selected report is missing.

## Prior finding closure

| Stable finding | Disposition | Source and actual proof |
|---|---|---|
| FIND-TASK-009-1 | CLOSED | `blocks/tools.rs:1415–1517`: spend remains first; search and describe both enter `found(max_result_bytes, ...)`, whose existing capped writer refuses the entire serialized value. All AgentTool exits use this answer; none can deliver the oversized value. `over_result_limit` is shared with invocation. The new unit test actually refuses an oversized page and description, asserts exactly two charges, then exact in-bound results, four charges total and no call records. Independent exact rerun passes. Growth fixture now requests five entries within the same limit; it still compares actual initial provider messages/definitions with 0 versus 200 selected tools and checks a continuation cursor. Independent exact rerun passes. |
| FIND-TASK-009-2 | CLOSED | `hosted/tools.rs:309–318,1320–1360`: Remote now owns a clone of the selected upstream output schema alongside its already-pinned input/description; absence is `null`, omitted by the unchanged describe consumer. No fresh lookup or result validation is added. The extended existing Python registered-MCP journey checks the full input/output schema, absent output schema on another tool, identical repeated describe, one tools/list, no tools/call and no underlying call record. Independent exact real-server/Postgres journey rerun passes. |
| FIND-TASK-009-3 | CLOSED | `blocks/tools.rs:1102–1118` and `hosted/tools.rs:433–449,1064–1076`: synchronous `carry_permit` takes the existing ACTIVE permit before spawning, owns it inside the task-local scope, and lets blocking work take the same permit. The caller no longer retains admission that it could prematurely release. AbortOnDrop, TaskTracker and final settlement are unchanged; no new semaphore is added. The new test actually traverses hosted builtins, sandbox bridge, spawn and blocking, abandons one read, continues the Agent, observes a second call waiting, releases the abandoned work, and asserts completion/cancellation records. Independent exact rerun passes, as do direct task-drop and extraction settlement tests and the Vala retained-permit test. |
| FIND-TASK-009-4 | CLOSED | `skald-tool/src/discovery.rs:329–380`: entry, catalog and ids have meaningful rustdoc, including the fixed catalog unique-ID panic invariant. This is content-established closure; all three catalog tests independently pass. |

The result-limit change reuses existing result accounting/refusal rather than
truncating a schema or adding a discovery record. The permit move is made while
the caller's ACTIVE scope exists, rather than when the child task is first
polled; this detail is what closes the ownership defect. Calls made without an
admitted permit, including code.run itself, carry None and retain existing
behavior. Actual blocking work owns the permit until its closure ends even if
the async waiter is aborted; the tracked task still protects workspace lifetime.

The external fixture does not mutate its declaration mid-attempt. That is an
explicit execution limit, not an unresolved binding gap: the constructor owns the
schema Value in the attempt's Remote, describes clone that value, and the journey
proves only one listing and no upstream invocation. Source ownership establishes
that a later server definition cannot mutate this accepted binding. No historical
RED is required to establish the exact schema assertion.

The FIFO test uses portable `mkfifo` available on the supported macOS/Linux
platforms, not an OS-gated production path or prohibited isolation primitive.
Reader-open handshakes establish that the two blocking reads have started. The
300 ms absence-of-completion observation is scheduler-dependent and is not a
standalone deterministic proof of a missing permit: a sufficiently delayed
regression might escape it. The recorded mutation RED, observed blocked state,
post-release completion and the independently traced ownership correction
together provide credible closure. This review did not repeat the mutation or
claim a stress/performance qualification.

## Reconciled acceptance coverage

Existing references below are the original task's scenarios and execution C1–C9;
unchanged rows reuse prior validated source-backed evidence, not new requirements.

| Requirement / scenario | Reconciliation at this candidate | Result |
|---|---|---|
| REQ-030 / 1 | Public catalog and MCP dispatch unchanged by all four remediation commits. Prior exact 10/11 catalog, browse/paging, schemas, invalid cases and C1/C6 remain applicable. | PASS |
| REQ-031 / 1–2 | No public operation/domain adapter or authority change; prior permission/effect/tenant, query/cancellation and domain journey proof remains valid. | PASS |
| REQ-032 / 8 | No change to journey-selected surfaces, guide/docs, SDK/CLI envelopes or generated projections; prior C1/C3–C7/C9 retained. | PASS |
| REQ-033 / 3 | Fixed three controls, empty selection, authoring and selected catalog unchanged; corrected in-bound five-entry growth test preserves the initial-exposure comparison and independently passes. | PASS |
| REQ-033 / 4–5 | Internal evidence paths unchanged; exact external schema now retained at the pinned binding and tested through the real Python external-MCP journey. Finding 2 closed. Existing exact identity/revocation proof remains valid. | PASS |
| REQ-034 / 4–6 | Selected identities, validation, permissions, media, records, source revocation and bridge exclusions unchanged. Schema retention introduces no permission or execution path. Permit transfer preserves the existing shared execution owner. Prior C1–C3/C7 remains applicable. | PASS |
| REQ-035 / 6 | Existing request/envelope/input/deadline/cancellation semantics retained; discoveries now enforce the result limit, and the actual spawned blocking path retains admission. Findings 1 and 3 closed with focused new and affected tests. | PASS |
| REQ-034–035 / 7 | No journal/provider/media/call-ID/replay-anchor change. Prior adapter and continuation seam evidence C2/C3/C8 remains valid; full TASK-007 compaction remains excluded. | PASS |
| Repository invariants / all | Existing owner/re-export shapes reused, no added dependency or durable wait, no generated-contract change; mandatory helper docs fixed. New tests use existing harnesses. Finding 4 closed. | PASS |

## Independent execution and limits

All runtime commands ran through mise against this candidate, sequentially;
the server and Python journeys used the repository-managed Postgres lifecycle.
No production or test source was edited.

1. `mise exec -- cargo nextest run --locked -p vala-verify --lib -E 'test(=blocks::tools::tests::discovery_answers_past_the_result_limit_are_refused_whole)'`
   — 1 passed, 103 skipped, run `fa15e09e-5872-410f-859b-75cefac447fb`.
2. `mise exec -- cargo nextest run --locked -p vala-verify --test integration -E 'test(=blocks_agent::a_grown_catalog_leaves_the_prepared_request_unchanged) | test(=blocks_agent::interrupted_blocking_work_keeps_its_permit)'`
   — 2 passed, 28 skipped, run `9e145053-b93f-4db7-9b01-cddeba1259f7`.
3. `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && mise exec -- cargo nextest run --locked -p wyrd-server --lib --test integration -E "test(=pg_hosted_artifacts::held_blocking_work_keeps_its_admission_after_its_call_drops) | test(=verification::hosted::tools::pg_tests::extraction_settles_before_workspace_release) | test(=verification::hosted::tools::pg_tests::a_dropped_call_stops_its_task)"'`
   — 3 passed, 1307 skipped, run `354d2de7-83b5-4da5-b5b0-41a9bc5878fa`;
   setup migration also passed.
4. `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && cd sdks/wyrd-sdk-python && mise exec -- uv run python -m pytest -q -m "integration and not identity and not local_dev" tests/integration/test_verifier_building_blocks.py::test_a_reviewer_consumes_an_external_run_through_its_registered_server'`
   — 1 passed in 9.75 s; setup migration also passed.
5. `mise exec -- cargo nextest run --locked -p wyrd-skald-tool --lib -E 'test(=discovery::tests::search_ranks_deterministically_and_pages_everything) | test(=discovery::tests::search_refuses_foreign_cursors_and_bounds) | test(=discovery::tests::validation_names_paths_not_values)'`
   — 3 passed, 29 skipped, run `8f0670c0-cf08-4678-8023-c7026acee9c4`.

One earlier catalog command used incorrect exact names and nextest returned exit
4 with zero selected tests; it supplies no proof. Names were then read from
source and the corrected exact selection above passed. No source correction was
needed. `git diff --check c5f915fbc ac2156607` passes. Implementer-recorded
134-test Vala, six hosted, two Python, format/clippy/Python checks remain evidence
in C-R1–C-R4; those full counts/checks were not independently reproduced here.

No full suite, paid provider call, live GitHub run, benchmark, macOS execution,
source mutation RED, commit, merge, push or deployment was performed. None is a
new requirement of this remediation. The review is bounded to finding closure
and affected behavior; unchanged first-review evidence is explicitly carried
forward. No second unsuccessful remediation round or expanding-expectation
assessment is needed: this first correction round closes the original four gaps.
