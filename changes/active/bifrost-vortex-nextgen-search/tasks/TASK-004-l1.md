---
id: TASK-004
kind: implementation
status: ready
spec: SPEC-bifrost-vortex-search-engine
spec_revision: 4
requirements: [REQ-003, REQ-016, REQ-020]
depends_on: []
---

# L1 — Account for every SearchBench query before integration

Produce the offline workload mapping that L2 can bind to ordinary Oracle
SQL. Mapping is independent. Closing the lexical checks requires
[TASK-001](TASK-001-e1.md). Preserve [the approved interpretations](../spec.md#req-020--log-workload-and-leadership)
and [workload evidence](../design/workloads.md#searchbench-success-criteria).

## Current status

[Revision 4 source](../plan.md#source-and-acceptance). The case 1
contract, test, digest, selectors and pinned upstream bytes are unchanged
from revision 3. Preserve its original acceptance and do not extend it
to case 2. On `d1799b41a` the exact case 1 selection below reproduced
the intended missing-map failure at line 237 and two passing controls.
No timings or SDK extension are needed.

The task status applies to case 1 only. Case 2 is proposed.

The [acceptance verdict](../review/phase-1-acceptance-03/verdict.md)
releases case 1 only. The [reviewed test](../../../../benchmarks/searchbench/test_query_map.py)
matches the SHA-256 in the verdict. The query map is still missing. Case 2
requires the completed map, E1 and independent acceptance review.

## Ownership and implementation

The existing `benchmarks/clickbench/queries.sql` defines a different workload.
Follow the adjacent benchmark fixture convention in
`benchmarks/searchbench/queries.json`. Use a data artifact only. No new
runner, scheduler, production evaluator, corpus download or timed execution.
Pin the [SereneDB source](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/serenedb/queries.sql)
at `16739a8c4e6d75b6156128a6f0511401a9c99521`. Verified 21,400 bytes,
92 ordered IDs and SHA-256
`4d41ae7cce022b42242a8d3acf25bb1efd581961b4697caee79d737f77a9ee33`.
Use the actual source to author data independently. Never generate or import
the map from the test's expected answers.

The root has `source_sha256` and `queries`. Each query has `id`, `predicate`,
`service`, `min_severity`, `window_ns`, `witness_service`, `projection`,
`order`, `limit` and `compare`. Absent restrictions are explicit NULLs.
Predicates are nested arrays headed by the approved operation followed
by its operands. A minimum is the first integer after `has_any_tokens`.
Use UTC integer nanoseconds and inclusive endpoints. Keep bound values
separate from query syntax. Preserve ranked timestamp/service/body/score
and record timestamp/service/severity/body projections, requested grouping
keys with counts and valid nonempty distinct trace semi-join membership.
Compare unordered cases as eligible multisets, preserving multiplicity.
For cutoffs distinguish equally ranked candidates from strictly better ones.
Follow supplied ordering on ordered groups. Never special-case IDs inside Bifrost.

### Case 1 artifact contract

Read the pinned SQL bytes and verify the digest before translation.
Produce Q01 through Q92 once each. Record the operation and typed operands
from the source, applying [REQ-020](../spec.md#req-020--log-workload-and-leadership)
for adapter differences. Reject ambiguous mappings and identify the ID
and disputed operand. Preserve JSON integers for gaps, distance, severity,
limits and timestamps. A missing predicate is JSON null only for Q73 and
Q81. `window_ns` is null or an inclusive pair of UTC nanoseconds.

Use the following vocabulary for the existing Python comparison. Each
non-null `order` is one of `score_desc`, `time_desc`, `count_desc` or
`minute_asc`. The input query determines the grouping and ordering.

| Query family | Projection | Comparison |
|---|---|---|
| Counts | `count` | `exact` |
| Ranked hits | `ranked` | `ranked_ties` |
| Groups | `severity_count`, `scope_count`, `minute_count`, `severity_scope_count` | `group_ties` for limited groups, otherwise `exact` |
| Latest or unordered rows | `records` | `latest_ties` or `eligible_multiset`, respectively |
| Trace joins | `distinct_trace_count` | `exact` with the witness service |

Keep the map independent of `test_query_map.py`. The Python test is the
consumer that checks it. L2 will consume this same artifact for SQL.

### Case 2 binding and ownership

After case 1 passes, pin the map digest and E1 revision. In a test-only
child of `vortex/text`, load the real JSON once relative to the crate's
manifest directory. Keep it alive through predicate binding. Translate the
nested arrays recursively to `Predicate` in `text/query.rs`. The adapter
must dispatch on operations only. Validate arity and operand types before
binding. Reject unknown operations, numeric coercion and extra operands.

| Operation | E1 binding |
|---|---|
| `has_token`, `match_phrase` | `Token`, `Phrase` on the original string |
| `has_all_tokens`, `has_any_tokens` | `All`, `Any` over borrowed operands. Default the any-term minimum to one when absent. |
| `match_proximity` | `Proximity` with phrase and inclusive minimum and maximum gaps |
| `token_regex`, `token_prefix`, `token_like`, `token_fuzzy` | `Regex`, `Prefix`, `Like`, `Fuzzy` with the original operand and the supplied distance for fuzzy |
| `and`, `or`, `not` | `And` or `Or` with two children, `Not` with one |

Use the independent positive and negative examples in the reviewed Python
fixture as the label source. Keep expected membership separate from the
manifest reader and add the REQ-020 boundary examples below. Drive each
lexical ID through a real Arrow body column with both labels. Bind once,
build postings in row order, call `exact(None, …)` and `indexed(&postings,
None, …)` on the same input. Compare both truth vectors to the labels
before checking parity. These are membership checks even for ranked SQL.
Use the E1 observations to establish positive scan and posting work and
zero scoring. Record both nonlexical IDs without binding or evaluating them.
Drop each result and its reservations before the next fixture. Fail with
the offending ID on a missing label, binding error or skipped selection.
Keep this adapter in tests. Production SQL binding belongs to L2.

## Acceptance in order

1. **Account for all mappings (003/016/020).** At the artifact boundary,
   [test_query_map.py](../../../../benchmarks/searchbench/test_query_map.py)
   lines 10–138 hold independent predicates and match/near-miss labels.
   `_check_rows` verifies all 92 identities, queries, UTC bounds, service
   witnesses, ordering, limits, projections and comparison rules. Q73/Q81
   must supply no lexical predicate. `test_searchbench_query_map` at 235
   reads the actual artifact. `test_incomplete_mapping_is_rejected` at 243
   is the omitted-selection control. `_check_operand` (143–148) checks nested
   operands, severity, limits and time bounds before equality. At 248,
   `test_coerced_operands_are_rejected` proves ordinary equality accepts
   both a Boolean Q13 zero and rounded Q73 endpoints, then requires rejection
   by that same checker. Run from repository root:

   ```sh
   mise exec -- uv run --no-sync --directory sdks/wyrd-sdk-python python -m pytest -q ../../benchmarks/searchbench/test_query_map.py::test_searchbench_query_map ../../benchmarks/searchbench/test_query_map.py::test_incomplete_mapping_is_rejected ../../benchmarks/searchbench/test_query_map.py::test_coerced_operands_are_rejected
   ```

   **Original RED.** Both original cases selected on the [pinned base](TASK-001-e1.md#phase-1-source-and-handoff-procedure).
   One assertion failed at line 227, `missing SearchBench mapping artifact`.
   Incomplete-input control passed. Test-only SHA-256
   `f7d6ee8765fd1828e4ada52f665767fe0459412732d9aeda0d8959e433073e7b`.
   **RED after FIND-004-1.** Corrected test SHA-256
   `0685aa4906cffa81af3aa4963cc6125be3dfb885698555b9648da180e71aaca4`.
   All three selected. Both controls passed. Line 237 failed on missing
   `queries.json` before comparing rows. SDK Ruff format check and lint passed.
   On the completed map rerun the exact selection and demonstrate rejection
   of duplicate ID, changed Q24 operator and altered Q73 time bound on
   isolated copies. Preserve the original source and comparator. Verify
   affected Python with the SDK environment's Ruff format check and lint.
2. **Verify labels on actual text (003/016/020).** **Held for E1 and
   the case 1 artifact.** Use the actual map and pin its
   digest before independent review of this case. The mapped E1 consumer
   is a new test-only capability, TDD `NOT_APPLICABLE`. The implementer
   records the test source, assertions and focused nextest selector here
   after acceptance. Follow the [component lane](../plan.md#component-lane). The in-crate test in
   `vortex/text` must bind the actual manifest operands, not replay
   reconstructed expressions. Exercise both exact and posting evaluation
   against the independent positive and near-miss labels for every lexical
   ID. Require 90 lexical cases, two structured-only controls, true work
   on both paths and no scoring for filters. Q13 includes gaps 0–3 and
   reversal, recording the narrower Postgres interpretation separately.
   Q24 includes distinct tokens together versus separate rows and distances
   one, two and three. Compare lexical membership with
   independent labels. Check the mapped UTC bounds separately against the
   exact inclusive endpoints and labels one nanosecond outside them. E1
   does not evaluate time filters. Only L2 can prove SQL time filtering
   through Oracle. A changed gap, one-token conjunction or rounded mapped
   endpoint must fail.
   No RED or acceptance verdict is claimed for this dependent proof.

Append GREEN, controls and tested revisions to the applicable entry.
Independent acceptance review releases only its covered scope. Carry complete
SQL, grouping and tie correctness, joins, terminal checks and leaderboard
measurements to L2 and Q. No benchmark authorization is implied.
