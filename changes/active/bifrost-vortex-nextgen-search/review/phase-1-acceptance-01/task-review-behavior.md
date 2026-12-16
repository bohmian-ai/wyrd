# Acceptance discovery · behavior

I reviewed approved revision 3 of SPEC-bifrost-vortex-search-engine, TASK-001 E1, TASK-002 A1 and TASK-004 L1 case 1 only. The findings below concern the proof. No production defect is asserted.

## Subject and checks

The single Wyrd root is WORKING_TREE at `b6ed5d2af6a4bffbeb230ac196076a2b34bc7547`. I reproduced diff SHA-256 `c13413cf16b9939784fe20515c4749ee225371cd2e4858ebaed62d28709ee3e0` and untracked manifest hash `f1a45aba97976e62d51c27195566918d767d6a0ad740eb1401d4748074959ff2` excluding this packet’s review directory. I verified the TASK-001 checksums for revision 3, the original tracked patch and untracked manifest at `fb8bee73d29b05c4dd378f3d2a5b0aea3ca43fe8`, and every manifest entry. Comparing the saved dirty patch with the current cumulative binary diff by file isolated the plan change and concurrent OLAP work. No changed projection, Vortex owner, allocation helper or Cargo input remained in that comparison. Current git diff HEAD contains no search runtime edit. The three new test sources match their tasks’ hashes.

I applied AGENTS.md, benchmarks/AGENTS.md, changes/spec-driven-development.md §§ Executable acceptance through TDD execution, agent_docs/maintainer-style.md, TESTING.md and architecture/bifrost-design.md §§ Storage format and Variant, built-in tables. Test ownership and helper reuse fit the component boundary. No new public surface, persistent layout, production wait or benchmark run is part of this delta.

Both Rust destinations lack executable entry points. The five E1 and three A1 selectors match the proposed modules and names. RED deferred and TDD NOT_APPLICABLE are appropriate for these eight only. Each corrected source still needs independent review, byte comparison at installation, its exact task selection and live failure controls when callable. No earlier acceptance decision was found. A2, L1 case 2 and all integration work remain held.

## Coverage for reconciliation

| Scope | Evidence and limit | Result |
|---|---|---|
| E1 1–2 · 002/003/016 | tables/logs/projection.rs:120 projects OTLP bodies to body_text. e1.rs:19–165 covers a custom decoy, null/tokenless values, offsets, folding, predicate examples, invalid binds and positional corruption. See B1. | FAIL |
| E1 3 · 005/016 | e1.rs:170–199 varies N correctly for indexed results. See B2. | FAIL |
| E1 4–5 · 012/016 | e1.rs:203–287 targets four interruption dimensions and uses the existing thread allocator in oracle/fused/test_support.rs:697 with a positive allocation. See B3 and separate lifecycle assessment. | FAIL |
| A1 1–2 · 016/018 | tables/traces/projection.rs:97,357–390 keeps raw Variant attributes. a1.rs:55–179 checks logical reconstruction, AB parent reuse, retries, B multiplicity, opaque strings and collisions. See B4. | FAIL |
| A1 3 · 016/018 | a1.rs:184–237 checks reconstruction after refusal, split, corruption and cancellation. See B5 and separate lifecycle assessment. | FAIL |
| L1 1 · 003/016/020 | Checked 92 ordered SQL cases against the pinned 21,400-byte upstream.sql with matching SHA-256. Predicates, Q13/Q24 interpretation, UTC origin, service, severity, windows, projection families, ordering, limits and trace witnesses correspond. Q73/Q81 have no predicate. See B6. | FAIL |

## Proposed findings

**B1 · EVIDENCE_GAP · REQ-002/003/016, TASK-001 cases 1–2.** At e1.rs:26–44, 80–103, 178–185 and 227–236 every index serves only the predicate used to build it. An index retaining only its query’s matches can pass. The only large dictionary expansion is cancelled. An implementation truncating successful prefix matches after the first buffer can also pass. Build once, bind a different predicate against that same field and index, and compare exact truth and coordinates for previously unrequested terms. Complete a constrained multi-batch expansion with a last eligible term or assert typed failure on genuine exhaustion, with a successful full-result control. Check the reader actually consumes postings without decoding bodies.

**B2 · EVIDENCE_GAP · REQ-005/016, TASK-001 case 3.** e1.rs:180–191 checks only indexed unit-frequency, mean-length hits. Lines 193–198 check a different exact expression and only its zero score. An exact scorer that assigns zero to every hit, or both scorers returning only IDF, passes. Lines 27–44 check zero scoring only after resetting for indexed reads. Run both paths on identical scored and filter inputs including projected logs and custom rows. Compare truth, evidence, absent/zero and positive scores to independent expectations at both populations with fresh counters per operation. Include unequal lengths, repeated hits, shared clauses and a tied expansion overlapping one explicit term so the winner and deduplication affect the sum. Prove positive scoring on request and zero on both filters.

**B3 · EVIDENCE_GAP · REQ-012/016, TASK-001 cases 4–5.** e1.rs:231–244 accepts any positive intervals below the ceilings, even a check per hit. No deadline is exercised. At 267–286 a reader that records counters on every block then returns None for observations passes the diagnostic check. Use the same in-batch work path with controlled deadline expiry and positive progress, compare actual polls for fixed chunks with different hit counts, and observe diagnostic operations independently with enabled and disabled controls. Keep planner, I/O and worker proof behind integration.

**B4 · EVIDENCE_GAP · REQ-016/018, TASK-002 cases 1–2.** a1.rs:24–27 supplies only input messages. Lines 77–121 and 143–179 use one part per message, never assert the source field and check only that some tool occurrence exists for a scalar response. A constant input field and part zero, or an additional ordinary occurrence of nested tool text, would survive and mislead the A2 consumer. Project input and output, multiple parts, absent and differing roles and a recognized nested text part in a tool response. Compare the complete occurrence tuples, including field, role, kind, message, part and decoded text. Require no ordinary duplicate of tool content. Retain round-trip checks for original spelling and typed evidence.

**B5 · EVIDENCE_GAP · REQ-016/018, TASK-002 case 3.** a1.rs:193–223 inspects endpoints and decoded values on fallback but never the occurrence iterator. An encoder can retain canonical bytes and omit all searchable occurrences on refusal. A2 explicitly consumes eligible fallback occurrences. Compare the admitted occurrence tuples with those available from canonical fallback under the read grant, including one-byte-short, zero optional grant and finalization refusal. Require each eligible position once and no dangling optional reference. The split also needs positive evidence of both admitted branches after retry, since a retry counter plus successful canonical decode permits discarding the second encodable history.

**B6 · EVIDENCE_GAP · REQ-016/020, TASK-004 case 1.** test_query_map.py:149,164,228 uses default JSON float conversion and numeric equality for integer operands and nanosecond bounds. In the task’s SDK Python environment I reproduced `json.loads("[1758585600000000001.0, 1758587399999999999.0]") == [1758585600000000000, 1758587400000000000]` as True. A Q73 window narrowed at each end by one nanosecond therefore passes this comparison. Likewise `[False, 2] == [0, 2]` accepts a Boolean Q13 gap. Enforce actual JSON integers before equality for these numeric operands and endpoints. Demonstrate rejection of the rounded Q73 and Boolean gap examples alongside the planned controls.

## Executable evidence

I repeated the exact TASK-004 case 1 command on the pinned current tree.

```sh
mise exec -- uv run --no-sync --directory sdks/wyrd-sdk-python python -m pytest -q ../../benchmarks/searchbench/test_query_map.py::test_searchbench_query_map ../../benchmarks/searchbench/test_query_map.py::test_incomplete_mapping_is_rejected
```

Two cases ran. The missing artifact assertion failed at line 227 as expected and the empty selection control passed. This establishes artifact RED. It stops before the actual mapping comparison. The planned duplicate, operator and endpoint mutations still need a complete map. No Rust execution, integration, benchmark or performance claim follows.
