# TASK-009 review verdict

**FIX_REQUIRED** — four independently validated blocking findings remain.

## Immutable subject and authority

Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
Branch: `change/verdict-response-mapping`.
Base: `e4267375016073e74462c74babf1c6be0b6b669a`.
Candidate: `c5f915fbcdbda461e997e9751a9779fdcdb12e3e`.
Review range: `git diff e4267375016073e74462c74babf1c6be0b6b669a...c5f915fbcdbda461e997e9751a9779fdcdb12e3e`.

Approved authority: [SPEC-tool-discovery revision 2](../../spec.md), REQ-030–035;
[original TASK-009 and execution evidence](../../tasks/TASK-009-compact-mcp-discovery.md).
Relevant owners: architecture/wyrd-design.md Agent/MCP and concurrency sections;
architecture/wyrd-security-posture.md accepted-run, exact-tool and source-revocation
sections; root/nested AGENTS, agent_docs Rust/error/surface/maintainer guides,
TESTING.md and changes/spec-driven-development.md.

The approved packet and evidence are untracked local files, identified by hashes
in [subject.md](subject.md). Six frozen packet/authority hashes, candidate HEAD
and the reviewed implementation working tree remained unchanged at completion.
Preexisting unrelated dirty files were not included as implementation changes.
The task's `ready` frontmatter was not treated as an acceptance verdict or an
implementation omission; this audit assessed the committed implementation and
its in-place evidence. No previous TASK-009 review or remediation is carried
forward in this first review.

## Independent coverage

The caller orchestrated and compiled independently validated conclusions; it did
not review its own implementation or validate findings.

- `behavior_rev`: primary assigned-requirement/scenario/implementation/proof
  audit and unassigned repository rules; [report](task-review-behavior.md).
- `domain_rev`: public and hosted permission/tenant/effect boundaries, exact
  external identity/source revocation and ToolBridge restrictions;
  [report](task-review-domain.md).
- `invariant_rev`: hosted limits/accounting, tracked-task lifecycle/concurrency,
  cancellation/failure propagation, recording/media and continuation;
  [report](task-review-invariant.md).
- `repo_rev`: cross-tier rules, shared abstraction ownership/reuse,
  docs/generated projections and SDK consumers; [report](task-review-repo.md).
- Fresh `ponytail_rev`: independently traced all proposals and coverage,
  reconciled findings and assessed specialist sufficiency;
  [validation](findings-validation.md).

Separate system and maintainer reviewers would duplicate the lifecycle and
repo specialist assignments. No production SQL or migration change warrants a
separate SQL reviewer. All selected reports are present; no expertise or
material authority gap remains.

## Reconciled acceptance matrix


This matrix uses existing requirements/scenarios, rather than adding obligations.
Execution references C1–C9 refer to the task's implementer record unless expressly
identified as the primary reviewer's focused rerun. The validator inspected actual
source/assertions and did not independently rerun runtime suites.

| Requirement / scenario | Source, consumers and proof assessed | Result |
| --- | --- | --- |
| REQ-030 / 1 | `mcp/discovery.rs` authoritative operation catalog and exact direct shortlist; handler list/direct/facade routing; MCP discovery assertions cover ordered 10/11 tools, full eligible browse/page, exact schemas and invalid cases. C1/C6. | PASS |
| REQ-031 / 1–2 | Public envelope resolves visible operation and effect then selected-schema validation and existing typed domain adapters; facade/probes excluded from catalog. Domain reviewer traces scoped gateway/principal/verification/Experiment/query owners, tenant refusals and lifecycle. C1; accepted early refusals are documented. | PASS |
| REQ-032 / 8 | Architecture/contributor guidance chooses journey surfaces and documents generic-write approval limitation; docs/guide and Rust/Python/TS/CLI consumers use current envelopes. Real-server proof and generated checks recorded C1/C3–C7/C9. No new language bindings need exports. | PASS |
| REQ-033 / 3 | Exactly three fixed definitions or zero for no selection; real prepared-request growth test and units keep initial exposure invariant and selections searchable. C1/C2 plus primary focused rerun. | PASS for fixed exposure; result limits assessed below |
| REQ-033 / 4–5 | Run/Artifact and controlled external paths consume actual predecessors and use the same selected controls; real records/media and exact external pins covered. Available external output schema is lost. C1/C3/C7. | FAIL — FIND-TASK-009-2 |
| REQ-034 / 4–6 | Shared metadata/schema mechanics retain one Dispatch execution owner; exact identity/accepted authority/source revocation and bridge exclusions traced; one underlying record and typed delivery preserved. Existing real journeys and pure negatives C1–C3/C7. | PASS, except concurrency preservation belongs to REQ-035 below |
| REQ-035 / 6 | One spend before parse, bounded envelope/nested inputs and no doubled invocation; search/describe miss result ceiling and spawned builtins lose blocking permit retention. C2/C3 tests miss those actual boundaries. | FAIL — FIND-TASK-009-1 and FIND-TASK-009-3 |
| REQ-034–035 / 7 | Real adapter fixtures cover Anthropic, Responses, Gemini and existing OpenAI Chat path; journal continuation retains complete invocation/result/media, rediscovery and no replay; recovered publication proof retains replay anchor. C2/C3/C8. Full TASK-007 compaction remains excluded. | PASS |
| Applicable repository invariants / all | Tier ownership, generated schemas, shared mechanics and selected surfaces supported by repo report and source; explicit rustdoc gate incomplete. | FAIL — FIND-TASK-009-4 |

## Validated findings and remediation

Retained diagnoses and source evidence appear once in
[findings-validation.md](findings-validation.md):

| Finding | Classification | Boundary |
|---|---|---|
| FIND-TASK-009-1 | INCORRECT | Hosted discovery result-byte limits, REQ-035 |
| FIND-TASK-009-2 | MISSING | Available external output schema, REQ-033 |
| FIND-TASK-009-3 | INCORRECT | Spawned-call concurrency permit retention, REQ-035 |
| FIND-TASK-009-4 | VIOLATION | Mandatory rustdoc on three new test helpers |

One cohesive ready remediation task:
[TASK-009-R1 — preserve discovery contracts and limits](TASK-009-R1-preserve-discovery-contracts-and-limits.md).
The fresh validator confirmed its correction scope matches the findings.
All corrections fit the approved contract; no spec revision or redesign is
required. TASK-009 does not pass its completion gate yet.

## Verification and limits

Reviewers inspected actual assertions, cumulative source and affected unchanged
owners. C1–C9 are the implementation record, not suites rerun by this review.
The primary independently reran:

```text
mise exec -- cargo nextest run --locked -p vala-verify --test integration -E 'test(=blocks_agent::a_grown_catalog_leaves_the_prepared_request_unchanged)'
```

Result: one passed, 29 skipped; nextest run
`18bbf8e7-9f6f-4428-82b0-5d229169ea26`. The passing test asserts delivery of
an oversized page under its configured limit, corroborating finding 1; its
byte-size lower bound is source-derived, not runtime-instrumented. External
schema loss and spawned-call permit loss were independently source-validated.
The concurrency race was not deterministically reproduced at runtime. Rustdoc
was checked as a content rule. These limits do not turn source-proven defects
into claims that passing tests have covered their missing boundaries.

No full suite, benchmark, live provider or live GitHub run was performed for
this review. The approved SDK capacity-driver test deletions are preserved.
Source UI TASK-008 completion and branch integration are not prerequisites for
this remediation; integration before Experiment TASK-006 remains the separate
approved milestone. Accepted-run authority is settled under Experiment revision
16 and the security owner.

No production/test source, task evidence, approved specification, commit,
staging, merge, push or deployment was changed. Review reports and the
remediation task are the only artifacts written. Return remediation to the
caller; implementation and another review are not automatically initiated.
