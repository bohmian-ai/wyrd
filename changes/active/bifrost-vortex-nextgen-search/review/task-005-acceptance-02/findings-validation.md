# TASK-005 independent remediation validation

**ACCEPTANCE_READY** for both proposed component cases under approved revision 4. All three prior evidence gaps are closed at scenario level. No new finding.

Reviewed searc WORKING_TREE at `d1799b41a48a895090f9a4d02b1d1b2d3a762a75`. Verified SHA-256 identities below, excluding only this round's directory from the C-sorted untracked manifest.

```text
552b819cd75e242196173e981d9a4544ca41cef2fd3a24dcd149cbc838e37508  git diff --binary HEAD
d947037875c6f2a8624e8e22afa5599a83ccace3d7ef46b6814344a415afebc5  untracked manifest
0328590351701206c6ff231246d108042daf98a41bbc3cf9d776de2b728b1254  tasks/TASK-005-history-bytes.md
7e07e27fdb198d02bc2ae7554429087ac4e2f78ebecb18b2d047a198b0b939f9  spec.md
4402149d7828fcbad1a300a635fea6f455287ffe83f7230b43d9040ae8aa6dd6  plan.md
```

I compared the current packet to the preserved first-round inputs and checked the cumulative tracked and untracked scope. Changes since that review affect the scenarios, plan status and task pin, plus the prior review records. The approved contract, design and Rust baseline remain unchanged. I checked the prior behavior, domain, validation and verdict reports against Bifrost “Variant shredding”, design/notes.md lines 327–348, plan source and component rules, and the workflow's readiness and executable acceptance criteria.

## Case 1 · PASS · REQ-016, 018, 022

Under crates/vala/vala-bifrost-redux/src, tables/traces/projection.rs:97 and tables/traces/spans.rs:84 supply canonical sensitive Variant attributes. In vortex/variant/history, encode.rs:349–420 currently retains Arrow columns and can retain the full canonical source. TASK-005:19–56 requires independent recovery after dropping these owners. Separately supplied ordinary columns rejoin at decode.rs:134–155. Independent typed originals and exact JSON comparisons cover dictionary meaning and spelling beyond the JSON comparator at acceptance.rs:58–75. Missing, opaque and malformed values, tool restrictions and unchanged default entry points remain explicit.

**FIND-005-1 closed.** TASK-005:58–67 moves the uniqueness observation across serialization. The collision check at region.rs:470–489 and local count at acceptance.rs:136–165 alone would miss a copy introduced while sealing. Four physical parts, positive comparisons, reopened B references including both ABB slots, the actual AB parent and separate BD branch distinguish payload reuse from prefix reuse. Occurrences preserve retries and repeated positions. A flat list or full residual copy fails.

**FIND-005-2 closed across both cases.** TASK-005:69–80 and 87–90 exercise two simultaneous candidate paths per logical field, a missing selection and an earlier binding after a switch. Today plan.rs:184–213 and occurrences.rs:143 select fixed keys. Canonical and committed occurrences independently label fields at occurrences.rs:391,428. Search filters those identities at search.rs:36–43,118. The independent multiset comparison patterned on acceptance.rs:100–131 catches first-present, union, wrong-field, missing and duplicate results on admitted and forced canonical paths. Both source spellings survive without changing tool classification.

## Case 2 · PASS · REQ-012, 016, 018, 022

TASK-005:82–103 follows encode.rs:363–401 through seal, one retry in an empty region after overflow, and canonical fallback. Existing accounting and staged refusal controls at acceptance.rs:249–259,305–335,373–431 support checking actual finalization peaks, rollback and independent reopen. Required write exhaustion, cancellation and damaged required references have distinct error paths. The undamaged control and validated parent traversal at region.rs:785–815 distinguish corruption from an empty result.

**FIND-005-3 closed.** work.rs:37–51 separates retained output and working grants. Admission precedes growth at work.rs:525–537,663–673. Required reconstruction spends working bytes at decode.rs:84–112. TASK-005:93–101 applies the positive peak and one-byte-short control from acceptance.rs:435–473 to a real reopen and decode with output held constant. Actual refusal before growth, Resource without partial output, restored temporary accounting and successful same-byte retry exclude a writer-only check. A positive live charge through failure and retry followed by release on drop detects premature release as well as leaks.

## Limits

The prior domain review remains applicable to storage, grant lifetime and restricted content. No shared lifecycle, service recovery or tier boundary changed. TASK-006 cases 5–6 consume reopened occurrences. TASK-008 owns rollout and TASK-011 owns integrated writers, readers and rewrites. These remain outside this release.

TDD is NOT_APPLICABLE for both new byte journeys. TASK-002 records the missing original candidate report. The plan's earlier component runs cover in-memory behavior only. No new tests or candidate were submitted. I ran no tests or benchmarks. Actual inline assertions, positive controls, exact selectors and component results remain due at implementation and candidate review.
