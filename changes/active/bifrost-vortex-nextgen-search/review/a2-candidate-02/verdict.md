# TASK-003 Candidate Review 2 — FAIL

**Verdict: `FIX_REQUIRED`**

Six of eight prior findings are closed. Two remain partially open. The production fixes for literal scanning, allocation accounting and escape-loan cleanup are sound. No new production defect was confirmed.

Both independently executed test selections passed. The remaining blockers concern regression proof and repository documentation requirements.

## 1. Review subject

| Attribute | Reviewed identity |
|---|---|
| Mode | Full candidate re-review |
| Task | TASK-003 — A2 |
| Specification | `SPEC-bifrost-vortex-search-engine`, approved revision 3 |
| Requirements | REQ-005, REQ-016, REQ-017, REQ-018 |
| Base | `14178306f3bb19357a81c69aef962904a81cab11` |
| Candidate | `WORKING_TREE` |
| Vortex source SHA-256 | `8f06ca10a44de28d00597cc8e9f7c5076be3a7938c7a4a51ecd1f72bc3472ce3` |
| Task SHA-256 | `9d08fe1f8e3f06b6409baf9b54812e22962469f81b2608ac1e64c36ec74c89aa` |
| Spec SHA-256 | `387dcd445d02250be4043f1b1bfc93b748636cfec4aae293221ba39ddfeb9c10` |
| Source integrity | Unchanged throughout review |

The source checksum combines the binary tracked diff against HEAD with the untracked Vortex file checksum manifest.

The original accepted task checksum was reproduced exactly after excluding implementation evidence and restoring its proposed status. The accepted scenarios remain unchanged.

### Independent review assignments

| Reviewer | Responsibility |
|---|---|
| `behavior-rev` | Complete requirements, implementation, callers, assertions, preservation and repository rules |
| `invariant-rev` | KMP metering, resource accounting, cancellation, failure atomicity, loan and result lifetimes |
| `ponytail-rev` | Independent coverage reconstruction, finding validation and closure reconciliation |

All three completed their assignments. Additional specialists were unnecessary because this candidate introduces no distributed execution, persistent format, security decision, service recovery or cross-tier ownership change.

## 2. Acceptance matrix

Paths below are relative to `crates/vala/vala-bifrost-redux/src/vortex/`. `H` denotes `variant/history/`.

| Scenario | Requirement | Implementation and executable evidence | Result |
|---|---|---|---|
| 1. Real projected histories | 016–018 | `H/search_controls.rs:78–169`, `H/search_acceptance.rs:321–536`. OTLP projection, committed and fallback representations, complete evidence. | PASS |
| 1. Eligibility and distinct evaluation | 016–018 | `H/search.rs:598–697,805–821`, `text/mod.rs:81–124`, `H/search_acceptance.rs:537–591,824–992`. Per-occurrence restrictions before byte sharing, positive evaluation counts. | PASS |
| 1. Identity and evidence lifetime | 017–018 | `H/search_acceptance.rs:592–819`. Binary trace/span identity, reordered rows, retained decoded evidence and escape-loan reuse. | PASS |
| 1. Literal semantics | 016–018 | `H/search_acceptance.rs:993–1037`. Exact case-sensitive bytes, first range, cross-part misses and zero lexical work. | PASS |
| 2. Ranking and supplied statistics | 005, 016–017 | `H/search.rs:865–921,1011–1024`, `H/search_acceptance.rs:1040–1370`. Frequency reversal, repeated history, exclusions and field-local statistics. | PASS |
| 2. Merge and deterministic winners | 005, 016–017 | `H/search.rs:318–419`, `H/search_acceptance.rs:674–819,1040–1370`. Complete split/unsplit comparisons, both arrival orders, original ordinals and ties. | PASS |
| 2. Filter and negative-only matches | 005, 016–017 | `H/search_acceptance.rs:1040–1370`. True zero-score membership without positive ranges, filter parity and positive ranked control. | PASS |
| 3. Typed atomic failures | 005, 016–018 | `H/search_tests.rs:57–459`. Invalid statistics, malformed IDs, fallback refusal, cancellation, corruption and retries. | PASS |
| 3. Admission and retained charges | 005, 016–018 | `H/search_tests.rs:539–864`. Association and payload growth, refusal before allocation, owner-specific reservations and complete release. | PASS |
| 3. Scoring, reduction and merge interruption | 005, 016–018 | `H/search_tests.rs:359–405,699–941`. Positive interrupted work, bounded intervals, both merge inputs and recovery. | PASS |
| 3. Early escape-loan release | 016–018 | `H/search.rs:491`, `H/search_tests.rs:942–1035`. All four early rejection paths release prior loans while preserving earlier results. | PASS |
| 3. Long-pattern scan bounds | 016–018 | `H/search.rs:1100–1179`, `H/search_tests.rs:1039–1143`. Production implementation is bounded. Window observation and interruption-phase assertions remain insufficient. | **FAIL** |
| Existing component preservation | 016 | Arrow binding and history behavior retained. All 77 component tests passed in the existing binary. | PASS |
| Repository requirements | AGENTS.md, Rust guide | Remaining fallible-helper documentation and task-labelled test identifiers. | **FAIL** |
| Remediation acceptance history | SDD | Original acceptance verified. Independent acceptance of executable remediation baselines remains unverified. | **UNRESOLVED** |

## 3. Prior finding closure

| Finding | Original severity | Disposition | Assessment |
|---|---|---|---|
| FIND-003-10 | High | **PARTIALLY CLOSED** | KMP implementation correct. Regression proof remains insufficient. |
| FIND-003-11 | High | **CLOSED** | Stack-local answers and shared `reduce_matches` remove the uncharged boxed result. |
| FIND-003-12 | Medium | **CLOSED** | Escape release precedes validation and interruption checks. All four rejection cases covered. |
| FIND-003-8 | Medium | **CLOSED** | Scratch and output accounting, attributable candidate refusal, merge ownership and release established. |
| FIND-003-13 | Medium | **CLOSED** | Ranked cancellation demonstrates positive, incomplete scoring within the candidate bound. |
| FIND-003-14 | Medium | **PARTIALLY CLOSED** | `Won` and `Cost` corrected. Remaining control-helper documentation and test identifiers violate repository requirements. |
| FIND-003-15 | Low | **CLOSED** | All four `Charged` methods restored to `pub(super)`. |
| FIND-003-16 | Low | **CLOSED** | Behavioral RED, exact 16-test selector, 77-test component selector and gate results recorded. |

**Closure total — 6 closed, 2 partially closed, 0 newly retained finding IDs.**

## 4. Validated remaining findings

### FIND-003-10 — Long literal regression accepts absent observations

**Classification** `EVIDENCE_GAP`  
**Validation** REVISED · Production defect closed

**Authority**

- TASK-003 scenario 3
- [Executable proof](changes/spec-driven-development.md#executable-proof)

**Locations**

- [search.rs:1172](crates/vala/vala-bifrost-redux/src/vortex/variant/history/search.rs#L1172)
- [search.rs:1216–1240](crates/vala/vala-bifrost-redux/src/vortex/variant/history/search.rs#L1216)
- [search_tests.rs:1050–1077](crates/vala/vala-bifrost-redux/src/vortex/variant/history/search_tests.rs#L1050)
- [search_tests.rs:1081–1143](crates/vala/vala-bifrost-redux/src/vortex/variant/history/search_tests.rs#L1081)

**Confirmed behavior**

`LiteralMatcher` charges its prefix table, incrementally meters pattern construction and consumes fresh haystack chunks without overlapping window rescans.

The regression measures the maximum literal window separately for successful and unsuccessful searches. Both measurements initialize to zero. Both assertions accept zero.

Disconnecting the window recorder therefore leaves the upper-bound assertions green. The aggregate `completed_units` observation cannot independently establish either window sample because it includes both requests and their prefix-table construction.

The build interruption assertion also permits expiry during haystack processing if long-pattern construction stops being metered. Its aggregate progress comparison cannot reliably distinguish those phases.

**Consequence**

The regression can pass after losing the measurement or bypassing an intended interruption boundary. This violates the explicit requirement to reject absent observations.

**Smallest correction**

Reuse the existing recorder and require:

- Positive hit and miss window maxima, each within `1..=65_536`.
- Positive bounded prefix-build progress with no haystack window during build interruption.
- A positively observed haystack window during scan interruption.
- Existing typed deadline, cleanup and exact retry assertions to remain intact.

No production redesign is warranted.

### FIND-003-14 — Remaining mandatory Rust documentation violations

**Classification** `VIOLATION`  
**Validation** CONFIRMED · Partially remediated

**Authority**

- AGENTS.md, Code
- [agent_docs/rust.md:235–247](agent_docs/rust.md#L235)

**Locations**

[search_controls.rs:758–765](crates/vala/vala-bifrost-redux/src/vortex/variant/history/search_controls.rs#L758) defines `traversal_result`, which propagates initialization and occurrence traversal failures through `Result<usize, HistoryError>` without the required `# Errors` section.

Six test identifiers retain task-stage labels.

| Line | Identifier |
|---:|---|
| 368 | `a1_order_and_forms` |
| 420 | `e1_probe_controls` |
| 497 | `e1_expected_evidence` |
| 624 | `a1_escaped_loan_and_shared_bytes` |
| 735 | `a1_failures_after_items_and_short_reads` |
| 772 | `e1_long_value_interruption` |

These controls existed before the latest remediation. They remain part of the cumulative untracked candidate.

**Smallest correction**

Document the setup and traversal errors on `traversal_result`. Replace the six stage prefixes with permanent history and text terminology. Preserve all assertions and rerun the renamed controls.

## 5. Verification

| Check | Result | Evidence |
|---|---|---|
| Remediation RED | PASS — recorded | `1d4554e6-1869-492e-ac12-7bd9c39d2fba`, two expected behavioral failures |
| Named nextest selection | PASS — supplied | 16 passed, 0 failed |
| Component nextest selection | PASS — supplied | 77 passed, 0 failed |
| Independent named selection | **PASS** | 16 passed, 0 failed, 1,955 filtered |
| Independent component selection | **PASS** | 77 passed, 0 failed, 1,894 filtered |
| `git diff --check` | **PASS** | Independently executed against the reviewed Vortex diff |
| `mise run fmt` | PASS — supplied | Exit 0 |
| `mise run lints` | PASS — supplied | Exit 0 |
| Source immutability | **PASS** | Initial and final checksums identical |

The independent executions used the existing compiled Rust test binary through `mise`, with exact test names extracted from the recorded selector and component inventory. All 16 names resolved within the 77-test selection.

The read-only constraint prevented a fresh Cargo build, nextest compilation, formatting or Clippy execution. Existing-binary results corroborate the supplied evidence without independently establishing build provenance.

## 6. Acceptance and TDD history

| Scope | Assessment |
|---|---|
| Original A2 acceptance | **PASS** — [ACCEPTANCE_READY](changes/active/bifrost-vortex-nextgen-search/review/a2-acceptance-02/verdict.md) |
| Original capability TDD | `NOT_APPLICABLE` |
| Remediation behavioral RED | **PASS — recorded** |
| Independent remediation baseline acceptance | **UNRESOLVED** |

The two recorded RED failures demonstrate the intended behavioral defects. The prior candidate source snapshot, Candidate Review 1 verdict and independent remediation baseline acceptance were unavailable in the review packet.

The cumulative source and supplied finding descriptions supported independent closure review. Historical independent test authorship and pre-fix acceptance could not be established.

Apply the [TDD recovery rules](changes/spec-driven-development.md#tdd-execution) through the existing acceptance record if available, or an independent late acceptance audit. Preserve the recorded RED history.

## 7. Hot-path and scope audit

| External wait | Added or moved |
|---|---|
| PostgreSQL | None |
| Scribe | None |
| Object storage | None |
| Vault | None |

The candidate remains an in-memory component. Existing authorization, persistence, distributed statistics, global limits, Oracle integration and public discovery boundaries remain unchanged.

No benchmark was requested or required under the applicable repository instructions.

## 8. Bounded remediation — TASK-003-R2

| Finding | Required work | Closure condition |
|---|---|---|
| FIND-003-10 | Strengthen existing long-pattern observations and distinguish interruption phases. | Missing samples fail. Hit and miss windows are positively bounded. Build and scan interruption are independently demonstrated. |
| FIND-003-14 | Complete `traversal_result` rustdoc and rename six controls. | Mandatory documentation and permanent terminology requirements satisfied. |

Rerun the affected exact selectors, the 77-test component selection, formatting, whitespace and lint checks. Resolve the independent remediation acceptance history under the recovery procedure.

**No production changes are indicated by this review.**

The candidate is close to acceptance, but the task completion gate remains closed until these two bounded corrections and the outstanding acceptance-history check are resolved.

No files were written. All reports and remediation instructions are provided inline as requested.
