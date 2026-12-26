# ACCEPTANCE_FIX_REQUIRED

Acceptance mode for SPEC-verification-engine revision 4, TASK-001 through TASK-010 and acceptance.md. The approved behavior settles the decisions needed for this review. The [validated findings](findings-validation.md) require task mechanics and proof corrections. No unresolved product contract decision, missing reviewer or source blocker remains.

## Subject and assignments

One Wyrd repository, citation-engine WORKING_TREE against HEAD `d7d81b501930508cdf38680e3ef962417d508d2a`. Verified SHA-256 of git diff --binary HEAD `3eba8286de8b29fcc62e4a685169a3a9f54d0a3ffa6646c8bfd709faff198a29` and sorted untracked file checksum manifest `7a90a130dcd262c1a7d3079f65dbcd18bb2357df5cda69e6954cc11b359036af` excluding only this review directory. The earlier acceptance-01 reports do not constitute a prior integrated verdict. No closure or remediation history assumed.

The independent primary [behavior reviewer](task-review-behavior.md) covered all requirements and remaining rules. Specialists covered [lifecycle](invariant.md) for concurrent admission, selection and claim ownership, [systems](system.md) for recovery, failure propagation and phased upgrades, [domain](domain.md) for tenant boundaries, grant identity and retention, [repository](repo.md) for cross-tier journeys and harness feasibility, and [maintainer](maintainer.md) for the capacity observer and report. The coordinator ran the supplied probes. A separate validator checked the requirements, assertions, source paths, execution logs and every proposal. The system reviewer independently checked lost settlement replies. No additional material boundary was omitted.

Authority includes the approved spec, wyrd-design.md execution, group and settlement contracts, bifrost-design.md verification storage, profile and managed visibility sections, wyrd-security-posture.md retained access, operations deployment and recovery, AGENTS.md and SQL rules, TESTING.md, benchmarks/AGENTS.md and changes/spec-driven-development.md decision and proof requirements.

## Reconciled matrix

PASS means adequate planned instructions in the named scope. FAIL identifies a gap in that design or proof. Every new task selector is planned. Source locations and correction scenarios are in the linked validation record. Each FIND reference names the corresponding entry there.

| VE | Task steps and observation | Plan |
|---|---|---|
| 01 | 002.2, 005.2 · direct reservations, held delivery, matched evaluation and loss | FAIL FIND-002-1 |
| 02–03 | 003.2–3 · S1/S2 replay, exact receipt, rollback and PR refusal races. Downstream S3/S4 activation | FAIL FIND-003-1, FIND-003-2 |
| 04–06 | 004.1–2 · W1 decoded fold, selection barrier, mixed takeover, uncertain replies and approval races | PASS for writer mechanics. Real admission fixture depends on FIND-003-1 |
| 07 | 005.1 · digest walk, hidden tail, provider ledger, preparation and drain | FAIL FIND-003-1, FIND-005-1 |
| 08–10 | 006.1–2 · selected terminal recovery, revocation, dispatch, lost replies and stale publication clear | FAIL FIND-003-1, FIND-003-2, FIND-006-1 |
| 11–12 | 002.1, 005.1 and 008 completion · B1 registry switch, vectors, malformed history and fold | FAIL FIND-002-2, FIND-010-1 |
| 13–14 | 003.1, 006.2, 010.1 · rename identity, versioned publication and two installation paths | FAIL FIND-003-2, FIND-006-1, FIND-010-1 through FIND-010-3 |
| 15–16 | 007.1 · live and retained inspection, grants, File substitution and shipped clients | FAIL FIND-007-3 |
| 17 | 007.2, 008 completion, 010.1 · disjoint projections, peers, profile access, shipped SQL and grant migration | FAIL FIND-007-1, FIND-007-2, FIND-007-4 |
| 18 | 008.1, 009.2 · first ingest, cutoff, refused membership and later source resolution | FAIL FIND-008-1 |
| 19 | 008.2 · S5 plus planned normal and cancelled identities, missing outcome restart and generation controls | PASS |
| 20 | 005.2, 006.2, 007.1–2, 009.2 · 1/50 reads, waves, plans and wait inventory | FAIL FIND-005-2 |
| 21 | 004.3, 005.2 · byte and event boundaries, concurrent reservation and capacity protection | FAIL FIND-004-1 |
| 22–23 | 009.1–2 · overflow, handoff, retry revalidation, two cohorts and retention pins | FAIL FIND-008-1, FIND-009-1, FIND-009-2 |
| 24 | 010.1 · formats 3–7, pinned conversion, lease loss and release builds | FAIL FIND-007-1, FIND-010-1 through FIND-010-3 |
| 25 | 002.2, 004.1, 009.2, 010.1 · depth comparisons, physical accounting and real recovery proof | FAIL FIND-002-1, FIND-003-1, FIND-005-2, FIND-009-2 |
| 26 | 001.1–2, 010.2 · C1/C2, paired cases, settlement windows and reported p99 | FAIL FIND-001-1 through FIND-001-3 |

## Supplied behavioral evidence

The coordinator repeated the six exact selections in [acceptance.md](../../acceptance.md) serially on this subject. Reviewed logs /tmp/ve-proof-pxnolt64/1 through 6 and assertion bodies. All 26 tests ran. The 22 controls passed. Four new probes reached expected failures.

| Selection | Observed boundary |
|---|---|
| C1 | 2 passed, 1 failed. verification/mod.rs:1015 found zero routine direct single cases. No SDK dispatch or throughput measured. |
| C2 | 4 passed. run.rs:3021 checks wyrd_tool with nested code.run and preserves source and conversation checks. |
| B1 | 1 passed, 1 failed. tables/mod.rs:1499 found six existing names versus four expected. No projection authority proved. |
| Q1 | 1 passed, 1 failed. pg_verifier_executions.rs:437 reached 42P01 for the missing renamed relation. No digest provenance proved. TASK-003:75–82 already replaces positional reads. |
| W1 | 2 passed, 1 failed. state.rs:1545 saw producer 000 repeated in flush 001. Logical entry multiplicity remains planned. |
| S1–S5 | 12 passed on repository PostgreSQL and the server. Existing direct, enqueue, group, PR, snapshot, settlement and delivery behavior only. |

**TDD and limits.** The four probes expose starting behavior. They establish no implementation history for future steps. The planned order needs the correction in FIND-001-2. No historical TDD violation is inferred. No implementation, full-suite, deployment, migration rehearsal or benchmark acceptance is claimed. Both clean sweeps remain deferred to TASK-010. Acceptance review ends here.
