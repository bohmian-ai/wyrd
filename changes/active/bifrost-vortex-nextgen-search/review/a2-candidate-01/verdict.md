# TASK-003 A2 — Candidate review

**Verdict: FAIL (`FIX_REQUIRED`)**

The candidate correctly produces span winners, preserves provenance, applies supplied ranking statistics and merges partial results. Acceptance fails on three implementation defects, two behavioral evidence gaps, and three repository compliance findings.

The approved specification remains sufficient. No specification revision is required.

## 1. Reviewed subject

| Property | Identity |
|---|---|
| Mode | Candidate, first implementation review |
| Repository | `/home/thorrester/orca/workspaces/wyrd/searc` |
| Base | `14178306f3bb19357a81c69aef962904a81cab11` |
| Candidate | `WORKING_TREE` |
| Scoped source SHA-256 | `ca26d028ee28040fc1d8a7763aeca88def4f75f9c3c9490fd226818dfe849a27` |
| Specification | `SPEC-bifrost-vortex-search-engine`, approved revision 3 |
| Requirements | REQ-005, REQ-016, REQ-017, REQ-018 |
| Prior acceptance | `a2-acceptance-02` — `ACCEPTANCE_READY` |
| TDD | `NOT_APPLICABLE` |

The scoped checksum covers the tracked Vortex diff followed by the four untracked search files in filename order. It remained unchanged throughout review.

I reproduced the accepted task checksum after removing implementation evidence and restoring the earlier `proposed` status. The accepted scenarios remain intact.

Pre-existing unrelated working-tree changes were excluded from implementation findings.

## 2. Acceptance matrix

Rust paths below are relative to `crates/vala/vala-bifrost-redux/src/vortex/`. `H/` denotes `variant/history/`.

| Scenario and requirement | Implementation | Verification evidence | Result |
|---|---|---|---|
| 1 · REQ-016–018 · Identity and provenance | `H/search.rs:117–133,485–570,607–705` | `H/search_acceptance.rs:311–525,664–809` exercises projected OTLP, both storage forms, repeated spans, shared span IDs and reversed rows. | **PASS** |
| 1 · Eligibility and part boundaries | `H/search.rs:117–133,501–519` | `H/search_acceptance.rs:311–525,814–982` covers occurrence-local roles, missing roles, nested tool responses and cross-part misses. | **PASS** |
| 1 · Exact-byte sharing and evaluator reuse | `H/search.rs:814–830,883–922`, `text/mod.rs:81–121` | `H/search_acceptance.rs:216–282,527–579` compares positive occurrence and evaluation counts, including distinct fold-equivalent spellings. | **PASS** |
| 1 · Literal matching and owned evidence | `H/search.rs:1033–1114` | `H/search_acceptance.rs:582–662,983–1026` verifies decoded offsets, first substring, case sensitivity and winner survival after successful work reuse. | **PASS** |
| 2 · REQ-005/016/017 · Ranking and truth | `H/search.rs:883–922,1014–1025`, `text/eval.rs:221–230` | `H/search_acceptance.rs:1030–1360` checks rarity reversal, exclusions, zero-score truth, independent populations and filter parity. | **PASS** |
| 2 · Split reduction and merge | `H/search.rs:318–419,528–583,1014–1025` | `H/search_acceptance.rs:727–809,1030–1360` compares unsplit evidence against both merge orders, ties and one-sided pairs. | **PASS** |
| 3 · REQ-005/016–018 · Typed input and reader failures | `H/search.rs:485–523,607–705` | `H/search_tests.rs:55–355` exercises invalid inputs, missing statistics, fallback refusal, cancellation and late corruption. | **PASS** |
| 3 · Merge interruption and ownership | `H/search.rs:318–419` | `H/search_tests.rs:636–770` checks both input directions, bounded interruption, fresh-token retry and release across pools. | **PASS** |
| 3 · Scratch admission and candidate growth | `H/search.rs:871,888,893,1033–1078` | `H/search_tests.rs:444–631` leaves uncharged storage and insufficiently attributable refusal proof. | **FAIL** |
| 3 · Bounded literal and ranked work | `H/search.rs:1094–1111` | `H/search_tests.rs:357–440,772–844` misses long-pattern overlap and the actual interrupted scoring bound. | **FAIL** |
| 3 · Previous escape-loan release | `H/search.rs:491–502` | Early rejection precedes loan release. Existing successful-reuse coverage does not exercise this path. | **FAIL** |
| Preservation of E1 and A1 | `text/column.rs`, `text/mod.rs`, `text/work.rs` | Existing component tests passed. Arrow validation and compilation order remain shared. | **PASS** |
| Repository compliance | Changed Rust items and task evidence | Documentation, accounting visibility and focused verification remain open. | **FAIL** |
| Integration exclusions | Entire reviewed diff | No gated integration, persistent format, public discovery or external wait introduced. | **PASS** |

## 3. Validated implementation findings

### FIND-003-10 — High · INCORRECT

**Literal scanning exceeds the bounded work interval.**

- **Location** — `H/search.rs:1094–1111`
- **Authority** — TASK-003:99–100,125,223–228; REQ-016 work accounting.

`scan_literal` expands every search window backward by up to `needle.len() - 1` bytes. It charges only the newly consumed suffix.

For example, take a 100,000-byte literal consisting entirely of `a` and an identical haystack.

1. The first search examines a window ending at byte 65,536.
2. The second search receives the complete `0..100000` window.
3. The second operation reports only 34,464 additional input bytes.

A single unchecked search can therefore process more than the permitted 65,536 bytes. The existing work probe cannot detect the omitted overlap.

**Required fix:** Carry bounded incremental matching state across windows. Admit any required scratch through `TextWork`. Preserve first-match semantics and decoded UTF-8 offsets.

**Closure proof:** Exercise a literal longer than 64 KiB with crossing hits and misses. Independently observe actual scan work, including overlap, and interrupt during a later interval. Require bounded progress, typed deadline failure, cleanup and successful retry.

### FIND-003-11 — High · VIOLATION

**Lexical evaluation allocates uncharged heap scratch.**

- **Location** — `H/search.rs:871,888,893`
- **Related owner** — `text/answer.rs:23–34,55–69`
- **Authority** — TASK-003:123–134; REQ-016/018; Bifrost resource and failure invariants.

Both lexical branches execute:

```rust
Ok(Self::Lexical(Box::new(answer)))
```

The five internal `Answer` buffers have reservations. The separate heap allocation holding `Answer` has none. It bypasses the grant and the capacity-growth probe.

A successful query can consequently allocate beyond its admitted storage.

**Required fix:** Keep the answer by value through scoped evaluation and shared reduction, or explicitly admit its heap storage before allocation. Prefer eliminating the allocation.

**Closure proof:** Verify filter and rank evaluation under tight grants, including admission refusal, complete release and unchanged candidate evidence. Confirm every remaining heap allocation in this path has an owning reservation.

### FIND-003-12 — Medium · INCORRECT

**Early search rejection retains a previous fallback escape loan.**

- **Location** — `H/search.rs:491–502`
- **Related owner** — `H/work.rs:236–251`, `H/occurrences.rs:109–125`
- **Authority** — TASK-002:82–85; TASK-003:134–135,229–233.

After a successful escaped canonical fallback read, reuse the same `HistoryWork` for a search with an empty literal, malformed identifiers or interrupted text work.

The search returns before `occurrences()` invokes `begin_escapes()`. The previous decoded-text reservation remains outstanding despite exclusive reuse of the work.

**Required fix:** Release the previous escape loan at search entry, before the first fallible operation. Preserve the lifetime of newly acquired loans.

**Closure proof:** Produce an actual escaped fallback loan, retain the successful candidates, then reuse the history work through early rejection. Verify the previous reservation returns to zero and the earlier candidate text and role remain readable.

## 4. Validated evidence gaps

### FIND-003-8 — Medium · EVIDENCE_GAP

**Candidate admission and scratch-release proof remains insufficient.**

- **Location** — `H/search_tests.rs:486–503,524–629`
- **Related owner** — `text/answer.rs:56–69`
- **Authority** — TASK-003:215–222; REQ-016/018.
- **History** — Carried forward from the earlier acceptance finding because the same measurement boundary remains incomplete.

The multiplicity and payload comparisons improve the original proof. Two gaps remain.

- A grant sufficient for E1 evaluation in isolation can still fail inside E1 while A2 lookup and association storage remains live.
- `refuse_next_output_reservation_for_test()` on the ranked path reaches E1's answer allocation before A2 constructs candidate output.

The current assertions accept either refusal. They do not establish refusal at candidate growth itself. Aggregate live charges also do not independently exclude retained scratch.

**Required fix:** Exercise an attributable candidate-output refusal using the existing literal or merge path, or an equivalent owner-level observation. Establish completed evaluation before refusal, no allocation following refusal, and output-only reservations while results remain alive.

Retain the existing growth bypass control, multiplicity comparison, payload comparison, cleanup and retry checks.

### FIND-003-13 — Medium · EVIDENCE_GAP

**Ranked cancellation does not prove interruption inside scoring within 1,024 candidates.**

- **Location** — `H/search_tests.rs:366–376`
- **Related producers** — `text/eval.rs:221–226`, `H/search.rs:532`
- **Authority** — TASK-003:223–228; REQ-016.

The interrupted test checks injection after one candidate and positive completed candidate work. Both scoring and subsequent reduction increment the same counter.

An implementation that scores all 2,100 distinct values without interruption and observes cancellation only during reduction could satisfy these assertions.

**Required fix:** Assert that the interrupted invocation observed between 1 and 1,024 actual `scored_candidates`, below the uninterrupted count. Verify candidate intervals through operation exit and retain typed cancellation, cleanup and fresh-token retry assertions.

No production scoring defect was established by this finding.

## 5. Repository compliance findings

### FIND-003-14 — Medium · VIOLATION

**Mandatory Rust documentation is incomplete.**

- **Locations** — `H/search_acceptance.rs:23–32`, `H/search_tests.rs:446–448`
- **Additional references** — `H/search.rs:37,72,74,139,843,870,882,940`
- **Authority** — `AGENTS.md:156–164`, `agent_docs/rust.md:235–246`.

The new `Won` and `Cost` fields lack required rustdoc. Changed comments also reference implementation-stage shorthand such as A1 and E1.

**Required fix:** Document the new fields' provenance, measurement meaning and lifetime. Replace task shorthand in changed code with permanent owner terminology.

The pre-existing traversal helper's documentation is excluded from mandatory remediation unless that helper is materially changed.

### FIND-003-15 — Low · DRIFT

**The accounting API exposes operations unused by its sibling.**

- **Location** — `text/work.rs:164,187,246,251`
- **Authority** — TASK-003:128–129.

The candidate widens four `Charged` methods that the search implementation never calls directly.

- `reserve`
- `reserve_exact`
- `clear`
- `truncate`

**Required fix:** Restore `pub(super)` on these four methods. Preserve the sibling-visible operations actually required for search and verify the component and lint lanes.

### FIND-003-16 — Low · EVIDENCE_GAP

**The verification record lacks the required focused named selection.**

- **Location** — `changes/active/bifrost-vortex-nextgen-search/tasks/TASK-003-a2.md:259`
- **Authority** — `AGENTS.md:191–192`, `TESTING.md:91–108`, `changes/spec-driven-development.md:504–509`.

The recorded component regex successfully selects the expected tests. The repository additionally requires focused, exact verification for named cases.

**Required fix:** Record a combined exact-name nextest selection covering the named cases, including remediation regressions, alongside the component run. Related tests may share that selection.

This procedural gap does not invalidate the observed 75 passing tests.

## 6. Verification and independent review

| Check | Result |
|---|---|
| Approved specification checksum | PASS |
| Accepted scenario identity | PASS |
| Tracked diff and untracked source inspection | PASS |
| Candidate checksum stability | PASS |
| `git diff --check` | PASS |
| Existing library test binary, independently executed | **75 passed, 0 failed, 1,894 filtered** |
| Implementer-reported nextest component run | 75 passed |
| Implementer-reported formatting | PASS |
| Implementer-reported workspace lints | PASS |
| Exact named verification record | FAIL |

I independently ran the existing compiled library test binary through `mise`, confirming the selected test inventory and results. I did not rebuild, rerun formatting or execute workspace Clippy in the read-only environment.

### Reviewer assignments

| Reviewer | Boundary |
|---|---|
| `behavior-rev` | Requirements, scenarios, actual producer-to-consumer paths, assertions and repository rules |
| `invariant-rev` | Work limits, reservations, escape loans, cancellation, merge ownership and cleanup |
| `maintainer-rev` | Existing owners, abstraction scope, borrowed binding, visibility and documentation |
| `ponytail-rev` | Fresh independent coverage reconciliation and validation of every retained finding |

All selected reviewers completed their assignments. No additional security, distributed recovery or cross-tier reviewer was needed for this in-memory component.

### Hot-path wait audit

| Dependency | Added or moved waits |
|---|---:|
| PostgreSQL | 0 |
| Scribe | 0 |
| Object storage | 0 |
| Vault | 0 |

No benchmark was requested or run. Production integration remains gated under REQ-016. A3 retains ownership of distributed statistics, authorization, global ranking, limits and integrated discovery.

## 7. Remediation scope

**TASK-003-R1 — Restore bounded search work and complete candidate evidence**

One cohesive remediation should address the eight validated findings.

1. Correct literal scanning, lexical scratch ownership and previous-loan release at their existing owners.
2. Add discriminating regression coverage for those three defects.
3. Strengthen candidate-growth attribution and interrupted scoring observations.
4. Complete the bounded documentation and visibility corrections.
5. Run and record exact named tests, the complete text/history component selection, formatting, whitespace checks and lints.

Preserve the accepted matching semantics, scoring population, comparison order, existing Arrow behavior and merge ownership. No new public discovery surface, resource pool, persistent format or architecture change is needed.

The original acceptance-ready decision remains valid. The new capability's TDD classification remains `NOT_APPLICABLE`. Executable defects identified by this review require independently accepted regression proof against the reviewed candidate before correction.

**Final disposition: FAIL — eight validated findings, including two high-severity implementation defects. TASK-003 is not complete.**

No files were written, edited, staged or committed. This response constitutes the inline verdict, findings-validation record and remediation specification requested for the read-only review.
