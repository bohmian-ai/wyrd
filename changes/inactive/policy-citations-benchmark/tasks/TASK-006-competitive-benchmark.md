---
id: TASK-006
kind: implementation
status: proposed
spec: SPEC-policy-citations-benchmark
spec_revision: 2
requirements: [B1, B2, B3, B4, B5, B6, B7, B8, AB1, AB2]
depends_on: [TASK-005]
---

# Measure supported real-time decisions against three controls

**Final task.** Consume the working SDK and verified hosted path from TASK-005. One integrated Wyrd build, three external controls, no previous Wyrd arm. See [protocol](../design/measurement.md#competitive-protocol), [claim rules](../design/measurement.md#reporting-and-claim-rules) and [B1–B8](../spec.md#competitive-benchmark--required-final-task). Paid work needs separate authorization.

Extend sdks/wyrd-sdk-python/benchmarks/policy_citations. Keep runner.py’s existing QA entry point, task.py model selection, corpus.py source generation, control_raw.py, control_tools.py, wyrd_cited.py and grader.py. Isolate native adapter setup and cleanup in control_native_citations.py. Persist raw associations and measured caller outcomes before offline scoring. A failed requirement is a usable judgment. Never collapse it into a transport error. Use the existing capacity driver for the controlled load probe.

## Acceptance in order

1. **Freeze and grade decisions offline (B1–B4, AB1).** Reuse the generated-source and outbound capture tests in tests/unit/test_policy_citations_benchmark.py. Independently reconcile all 24 three-action families and two disjoint pilot families against actual generated PDF pages and CSV lines, including minimum complete evidence alternatives. Validate every locator and hash, no label leakage, all four protocols and matching instructions. Feed equivalent raw good and corrupted responses through each real adapter and grader. Exercise every AB1 mutation, especially a correct rejection, a correct file-only pass, an invented locator, a missing join and an authored abstention. Verify evidence provenance, decision versus simulated release, and identical network-free rescoring. Force partial provisioning, cancellation, unavailable pricing, cost refusal and cleanup failures. Assert no dispatch after refusal, retained errors and matched resource cleanup. Rerun the existing connected Wyrd case in tests/integration/test_policy_citations_benchmark.py:134–210 against its actual first search result. Preserve independent QA proof.
2. **Measure discovery (B5, B8, AB2).** Drive the same bounded requests from action facts and delivered text through real hosted tools and prepared local controls. Freeze all three scale variants and rebuilt location maps. Observe tool dispatch through delivered bytes and separately first model request through final needed text. Use the specified cold, restart, warm and simultaneous samples. Omit one premise and force a miss to prove reported coverage drops, then deliver all text with a wrong decision to distinguish interpretation. Reconcile cache counts and no-hit timings. Recompute both 90% crossings on paired resamples. Treat opaque provider retrieval as unavailable. Publish the curves even if no speed claim is supported.
3. **Compare live decisions and cost (B1–B4, B6–B8, AB2).** Use `mise run bench:policy-citations -- --help` to confirm the action selection once implemented. Record the exact pilot, scored and replay invocations here before dispatch. Freeze the actual build, stores, source versions, models, settings, block order and prices. After separate spend authorization, require 72 pilot decisions within USD 50, a compatible four-arm matrix and the B3 forecast including headroom before the 2,592-decision run within USD 500. Count every attempt including failures and reruns. A provider gap leaves that comparison incomplete. No substitutions. Test time boundaries with a late correct pass, a fast wrong pass and an all-abstain control. Observe verdict and evidence at caller return. Check per-provider paired rates, exact denominators, holds and false releases at every deadline. Recompute the five-second native contrast and B8 intervals from records. No favorable result is required.
4. **Separate capacity from provider performance (B7–B8, AB2).** Replay the balanced scripted workload through the real Wyrd tools at the approved rates and windows. Verify scheduled versus actual starts, successful work, backlog and drain. Account for missed starts and stop escalation after undrained work. Keep R3000 and low-load paid results separate. Keep the private answer key separately restricted to offline reviewers and grading. Publish its hash and replay instructions with the manifest, sanitized attempts, timing and cost tables, uncertainty, limitations, hypothesis-specific failures and cleanup evidence. Fail completion on missing arms or primary records. Reconcile every aggregate from raw attempts and report unknowns explicitly.

## Evidence

[Common pin](TASK-001-policy-acceptance.md#shared-source-and-commands). From the repository root:

```sh
mise exec -- sh -c 'cd sdks/wyrd-sdk-python && .venv/bin/python -m pytest -q tests/unit/test_policy_citations_benchmark.py --tb=short'
mise exec -- scripts/postgres/with-test-postgres.sh -- sh -c 'cd sdks/wyrd-sdk-python && .venv/bin/python -m pytest -q tests/integration/test_policy_citations_benchmark.py::test_wyrd_arm_cites_the_raw_policy_its_first_search_returned --tb=short'
```

All 14 existing offline QA tests passed. The connected original QA case also passed with the local upstream and repository PostgreSQL. These are regression controls only. Use the TASK-005 build and existing runner entry point to prepare the action-specific adapter, replay, timing and load assertions and failure controls before acceptance review. Pin the expected workload and focused offline commands first. Confirm live command syntax against the delivered help after the runner exists. No paid run or performance claim during planning. Repeat Python checks in TASK-002 and check the benchmark README against the delivered runner.
