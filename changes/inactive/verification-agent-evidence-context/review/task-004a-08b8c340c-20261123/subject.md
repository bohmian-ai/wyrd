# TASK-004A immutable review subject

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping.
- Candidate: 08b8c340c4d278359625eecea382fe30f609d76d.
- Base/pre-correction: 10d1d8e3a (resolve full SHA in Git evidence).
- Implementation commits: d532aa3b3 (Python), 578ee2acd (TypeScript), 08b8c340c (cleanup/evidence).
- Task: ../../tasks/TASK-004A-standard-sdk-projections.md, committed candidate with execution evidence.
- Original task: ../../tasks/TASK-004-experiment-recording-sdks.md.
- Approved contract: spec revision 10, maintainer-directed parent/SDK-convention alignment in current working tree. The authority alignment docs remain uncommitted from the prior planning turn; their frozen SHA256 values follow. These are instructions/authority, not uncommitted implementation. Use pinned candidate for code; do not silently substitute HEAD spec revision9 for the maintainer-approved working revision10.
- TASK-004A is not the no-spec/no-TDD integration task. Normal TDD applies; benchmarks remain explicitly waived.
- Both current SDKs were rejected by the maintainer pending this correction, not by an earlier formal task-review ledger. Do not label human scope as independent findings or automatically accept conforming TS without proof.
- Other pre-existing dirty planning files and one untracked benchmark task belong to ongoing work. Leave untouched. There are no dirty implementation files at preflight.

## Navigation and scope

Read git diff 10d1d8e3a...08b8c340c. Cumulative earlier feature context is available, but this review audits all four correction acceptance entries and their dependency closure, not an unrelated whole-repository migration.

- Python SDK src/experiment.rs: PyExperimentRun native context handling, native DTOs, RunRecord/RunSummary inheritance, generic Page erasure, ParameterValue and DateTime/CardRef conversions, registration, runtime/GIL bridge, error mapping.
- Python experiment/__init__.py and authored native/public .pyi: real runtime exports/attribute access; _run.py deletion; _convert.py restricted framework conversions; tests/integration/test_experiment_tracking.py, unit/test_public_exports.py and examples/docs consumers.
- TS index.ts: trackingValue/runRead numeric conversions, generated read type overlays including expected_rows, wrappers/parameterWire and shared jsonSnapshot refusal. Native bridge remains shared-client projection.
- wyrd-spec experiment.rs skipped_option schema annotations and generated card-types.ts: match omitted optional wire fields without changing wire/durable behavior or affecting unrelated generated contracts.
- TS tests/types/experiment-tracking.test-d.ts and unit/experiment-values.test.ts: actual runtime/public type parity, fake-native scope vs real SDK journeys; full-width signed integers distinct from arbitrary JSON numbers.
- Evidence/TDD: candidate task entries, referenced available logs, commit order, tests failing before fixes, exact focused journeys and owning gates. Imported prior valid results may be carried only where assertions/dependencies unchanged.

## Assignments

- behavior-rev: all four acceptance entries, approved requirements/scenario coverage, repo conventions, shared-owner trace, consumers, evidence/TDD and non-goals; retains unassigned boundaries.
- python-rev: PyO3/native/public/stub boundary and native context/lifetime/error/closure semantics, nested DTOs and pages, no duplicate lifecycle or unnecessary framework orchestration; includes scoped failure containment.
- typescript-rev: TS generated/schema/runtime numeric/optional/JSON parity, wrapper/shared-client boundary, error-code question and caller effects; includes adjacent stable-error contract and tests.
- Fresh ponytail validator after discovery: independently reconcile all proposals and coverage, specialist sufficiency and proof. A new validator blocker needs separate focused source validation.
- No separate SQL/security/system reviewer initially: no production SQL, auth, migration or durable state change; Python lifecycle and TS boundary specialists own relevant error/recovery/resource paths. Primary owns cross-tier rules. Add only if a concrete material uncovered boundary requires it.

## Frozen authority SHA256

- `AGENTS.md`: `98b3a85b9dcf51661ce5d826360bd135904430b210737530b58f5a9785647d88`
- `changes/active/verification-agent-evidence-context/spec.md`: `fb8d54042e0a11da1bd21f7d3e113e6caa2ff5daf7a14b7b1bb267adb0c99245`
- `changes/active/verification-agent-evidence-context/tasks/TASK-004-experiment-recording-sdks.md`: `b799f727e660158d094742529f55e69c71c646183acf537b5efb1dd3da71ba95`
- `changes/active/verification-agent-evidence-context/tasks/TASK-004A-standard-sdk-projections.md`: `fadb80ef0879a26a59ea9d73a448f90f72d31fa845dc04d9af812d699dd0c69e`
- `architecture/wyrd-security-posture.md`: `fd1c79d3ffd0c8997b56bca08c56d476a696997a61f84a24a434d45165ecec20`
