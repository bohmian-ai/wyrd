# Fallback occurrence admission

**CONFIRMED · EVIDENCE_GAP · FIND-002-2 / FIND-002-3, shared remaining proof**

Acceptance remediation, TASK-002 case 3, approved revision 3. WORKING_TREE at
`b6ed5d2af6a4bffbeb230ac196076a2b34bc7547`. Verified all six candidate
manifest entries, including `tasks/acceptance/a1.rs` at
`2df516ec973ca8f53d5ae0e5ff2e4748055d65a602d769a0053aa7421d60ed41`.
Compared the prior source at lines 185–236 and prior findings-validation.md
lines 29–31. Execution remains deferred because the history owner is absent.

REQ-016 assigns A1 admission to REQ-018, which requires charging scratch
before growth even transiently. The prior correction explicitly covers
fallback occurrences under read admission. The revised test checks exact
occurrences and separately proves required decode admission and refusal.

In `region_admission_and_recovery`, the 2,048-part oversized history falls
back after AB. `rollover` calls `recovered` at line 333. Lines 100–132 consume
the fallible occurrence stream, but lines 280–286 check only remaining
charges before clearing its observations. A canonical JSON reader could
grow an uncharged temporary buffer, yield every correct tuple and free it
before returning. Even a probe recording that growth would pass. Decode
uses a fresh observation interval and cannot detect it.

Reuse `accounting(&read, 32 << 20, false)` immediately after `check_labels`
and before reset. Extend the TASK-002 capacity probe contract to include
occurrence traversal and temporary buffers. Preserve the balance and
separate decode checks. A streaming reader may need no growth. When
executable, verify an uncharged temporary growth during that fallback
fails this assertion despite exact output and zero remaining charges.
