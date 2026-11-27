---
id: TASK-004A-R1
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 10
requirements: [REQ-001, REQ-003, REQ-006, REQ-007, REQ-008, REQ-009]
original_task: ../../tasks/TASK-004A-standard-sdk-projections.md
review_base: 10d1d8e3a8d27650892d54aec05251efc1f4dac0
review_candidate: 08b8c340c4d278359625eecea382fe30f609d76d
findings: [FIND-TASK-004A-1, FIND-TASK-004A-2]
---

# Preserve supported mappings and prove populated limitation reads

## Outcome and diagnosed scope

A scientist can continue using documented Python Mapping arguments, including
read-only mappings, while reading real native result objects. A Run read with a
hardware limitation returns the promised native limitation and data rather than
merely exporting a class that no test ever exercises.

Use approved spec revision 10, TASK-004A and its validated findings. The exact
diagnoses are in [findings-validation](findings-validation.md). This task fixes
settled behavior; it adds no input convenience, read API or sampling capability.
Input is candidate `08b8c340c`; preserve unrelated working-tree documentation.

- FIND-TASK-004A-1: the deleted facade used `dict(labels)` and `dict(layout)`.
  Native decode now sends non-dict mappings through a dict-only JSON converter,
  which stringifies them. `MappingProxyType({'team': 'growth'})` therefore fails
  start validation; layout has the same source-backed cause.
- FIND-TASK-004A-2: real hardware journeys produced no limitations on this host.
  Registration/stub/export and empty-list checks do not execute the newly changed
  populated nested projection. The projection appears correct; proof may be the
  only change needed for this finding.

## Correction boundary

Normalize the documented Mapping arguments at the SDK-local PyO3 input boundary
before decoding canonical records. Reuse an existing suitable mapping extraction
or normalization mechanism; keep domain validation in the shared Rust owner.
Handle start labels and table layout consistently. Check the adjacent advertised
set_labels path to preserve its supported Mapping contract, without alleging it
fails before testing its actual extractor. Do not broaden arbitrary JSON input
policy, edit the global shared JSON serializer, or restore `_run.py` and another
public facade merely to recover these normalizations. Unknown fields, malformed
layout and invalid values must continue to be refused before enqueue/publication.

Prove limitation projection deterministically in the Python Experiment test
owner. Reuse the existing local `ThreadingHTTPServer` token-exchange/read-response
fixture mechanism demonstrated by
`sdks/wyrd-sdk-python/tests/unit/state/test_observe_surface.py:197–245`; do not
modify that unrelated observation test. Supply a canonical RunRecord response
containing hardware limitations, drive public `get_run(..., client=...)` with the
real WyrdClient/native binding, and inspect the returned native objects. This is
a boundary projection test, not a substitute for the real-server journeys that
already establish experiment durability and hardware sampling.

No production fault hook, public test constructor, platform-specific failure,
Postgres mutation, synthetic host load, sampler change or benchmark is needed
to obtain this read-response fixture. Keep fixture scaffolding local and small.

Preserve the native ExperimentRun/context protocol, immutable DTOs, generic Page,
CardRef/datetime/integer semantics, GIL/runtime bridge, conversion-only helper,
original-error/cleanup handling and shared publication/lifecycle owners. TS is
unchanged: retain its generated/overlaid types and shared exact-JSON400; do not
add an experiment422 remap or rewrite conforming wrappers.

## Ordered closure and evidence

1. **Read-only mappings work through the real SDK** (FIND-TASK-004A-1;
   REQ-001/003/006 and original correction acceptance 1–2). Extend the existing
   Python experiment journey with start labels supplied by MappingProxyType;
   readback must equal the corresponding dict's labels. Publish a small table
   with an existing valid layout expressed as a non-dict Mapping, and read its
   ordinary resolved output/content. Check adjacent set_labels with a supported
   non-dict Mapping. Preserve invalid/unknown-field refusal and no false
   association/publication assertions. Record exact focused pytest selectors
   before the missing-behavior RED, then the smallest native-boundary correction
   and GREEN. Evidence: commit `40c8f51db`; recorded in TASK-004A acceptance 1, "Remediation TASK-004A-R1 / Mappings" (RED for start, layout and set_labels; journey 7 passed).
2. **A populated limitation projects correctly** (FIND-TASK-004A-2;
   REQ-007–009 and correction acceptance 1). Through the deterministic read
   fixture described above, return representative limitations with producer_id
   present and absent. Assert native HardwareRecording/HardwareLimitation
   identity, preserved producer/measurement/reason, optional `None`, and an aware
   observed_at equal to the supplied instant. The public read must exercise the
   real native conversion, not instantiate a fake result class. Retain the real
   hardware journey. Record the exact selector/result; if existing correct code
   passes the new coverage immediately, report that honestly without fabricating
   RED or production changes. Evidence: commit `37da297ee`; `tests/unit/test_experiment_reads.py::test_a_run_read_returns_native_hardware_limitations` 1 passed on first run, no RED and no production change; recorded in TASK-004A acceptance 1.
3. **Record bounded closure.** Update TASK-004A's affected evidence entries with
   assertions, focused results, starting/final revisions and remaining platform
   limits. Preserve historical review verdicts and TDD limitations. Existing TS
   and unrelated native DTO/lifecycle evidence remains applicable only where
   dependencies/source are unchanged. Evidence: TASK-004A acceptance 1 updated in place, start `08b8c340c`; TS untouched; Linux x86_64 only.

## Verification and handoff

Rebuild the Python extension with `mise run py:setup` before runtime tests.
Use existing Python experiment/public-export owners and record exact newly added
selectors. The existing journey runner, from repository root, is:

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py'
mise exec -C sdks/wyrd-sdk-python -- uv run python -m pytest -q tests/unit/test_public_exports.py
mise run fmt
mise run lints
mise run py:format
mise run py:lints
mise run py:typecheck
git diff --check
```

Run the new limitation fixture by its exact focused unit-test selector through
the same mise/uv environment; it requires no external credentials or Postgres.
Do not invent a selector before creating the test. Use focused checks while
iterating and the owning experiment journey once the boundary is corrected.
No full gate, broad TS rerun, paid provider or extra platform run is required.

Return implementation/evidence to the caller. The maintainer initiates the
focused remediation review. No automatic commit, push or new approval workflow
is part of this handoff. A genuinely new contract/material owner decision
returns to the caller rather than being silently added to this correction.
