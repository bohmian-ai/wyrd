# TASK-006 independent acceptance validation 01

**ACCEPTANCE_FIX_REQUIRED** under approved revision 4. The six retained findings concern scenario evidence. No implementation defect or unresolved product decision is asserted.

I checked searc WORKING_TREE HEAD `a90a6e71888a05543da10dd83d91fe22a952835d`, binary HEAD diff SHA-256 `552b819cd75e242196173e981d9a4544ca41cef2fd3a24dcd149cbc838e37508`, C-sorted untracked manifest `6e33db5a2cb86cee186a5060d1ed6012ad46c8db52eb3cb02710c6642121b9c3` excluding only this review directory, and [task](../../tasks/TASK-006-file-indexes.md) SHA-256 `9d4fd864c721326eab672979381b512d187095c5f7813f9aab4f56edf625ab8c`. The overlay is packet Markdown. Spec and four design pins match [the plan](../../plan.md#source-and-acceptance). Source paths below start at `crates/vala/vala-bifrost-redux/src`.

## Independent reconstruction and limits

Before comparing reports and tests I traced final Arrow rows through E1 binding to the proposed detached ranges, trace projection to separate typed key extraction and shared row selection, and 005 bytes through the proposed interval expansion to A2 candidates. Existing owners supply controls. None executes those joins today. Under [executable acceptance](../../../../spec-driven-development.md#executable-acceptance) TDD is NOT_APPLICABLE throughout. No executable baseline delta, new tests, suite runs, RED/GREEN claims or benchmarks. Keep the component lane's independent controls, known positive observations, charge lifetime and all exit checks. Apply named nextest, affected owner and common checks at implementation.

001 and 003 are available. The maintainer confirmation, 005 second verdict and appended evidence at HEAD resolve the older plan status. The eight focused and 121 component passes are predecessor reports only. Plan lines 15–16 still require the real 1–2 posting reader for reviewing 5–6 with 005. Those two scenarios can be assessed for gaps now and must return with that input. No stand-in can release them.

Case-level assessment for the verdict follows. PASS concerns scenario adequacy only.

| Case | Decision, owner and distinguishing evidence | Proof |
|---|---|---|
| 1 | REQ-002/003/009/013/016. Log and custom columns → text/mod.rs:147–204 → new ranges. Preserve labeled null, Unicode, block, gap, order and offset parity after builder disposal. | FAIL 1 |
| 2 | REQ-005/009/012/016. Caller statistics, frequency and length reads, changed rarity, unrounded exact parity and filter controls distinguish scoring. Preserve construction and finalization refusal, interrupted work, release and recovery using text/work.rs:562–690 and REQ-012 limits. | FAIL 2 |
| 3 | REQ-016/019/022. tables/traces/projection.rs:97–119 → spans.rs:71,166 → full binary owner lookup. Two hours, suffix differences, real ranges with case 4, positive decode control for metadata zeros, absent coverage exact parity and terminal damage distinguish Bloom pruning from equality. | PASS |
| 4 | REQ-012/016/019/022. Projected repeated targets and nullable conversations → visible row coordinates → direct owners. Preserve duplicate, indirect and missing-ID controls and refusal before growth. | FAIL 3 |
| 5 | REQ-005/009/016–018. Reopened parts → distinct lexical matches → endpoints → local A2 winners. Preserve retry scaling, real token work, original evidence, score and filter parity. Reader prerequisite open. | FAIL 4 |
| 6 | REQ-004/009/012/016–018. Supplied typed selections and visibility → exact or eligible indexed candidates. Preserve optional refusal versus terminal corruption and cancellation with released grants. Reader prerequisite open. | FAIL 5, 6 |

Behavior and domain discovery cover the material persistence, classification, visibility and grant boundaries. No additional specialist gap. The component owns no shared service lifecycle, deployment recovery, cross-tier API or production policy transition. 008 takes the three layouts into the shared writer and readers, 009 consumes postings in SQL, 011 binds managed fields and retrieval, and 012 consumes candidates. Keep registration, catalog reads, public delivery and integration probes there. This follows AGENTS, Bifrost design lines 47–79 and 688–710, design/notes.md lines 349–369 and the plan's component lane.

## Proposal reconciliation

| Proposal | Validation | Reason |
|---|---|---|
| B1 | CONFIRMED | Position reads can coexist with body scans. A non-negative error also fails exact compatibility recovery. |
| B2 | CONFIRMED | The range-only option skips the specific REQ-016 position control. |
| B3 | CONFIRMED | Midnight conversation turns do not force cross-hour inbound expansion. |
| B4 | CONFIRMED | Constant token work and one winning candidate cannot prove compact storage or preservation of overlaps. |
| B5 | CONFIRMED | The extra fields have independent inputs. The split-clause issue is grouped with D2. |
| D1 | CONFIRMED | An invisible witness alone cannot expose premature identity selection. |
| D2 | CONFIRMED | A2 filters individual occurrences. An interval reader can bypass that filter or join partial matches. |
| D3 | CONFIRMED | An intact incompatible binding and a corrupt required position exercise different outcomes. Consolidated with B1 and B2. |

## Retained findings

### FIND-006-1 · EVIDENCE_GAP · case 1, lines 30–34, 81–84

REQ-009/013/016 and Bifrost design lines 71–79. E1 text/acceptance.rs:27–61, 96–128 observes body and position work on in-memory data. A new caller could read positions then confirm every phrase against the separate originals, or reject intact incompatible coverage. On a matching covered phrase require positive position reads and zero original decodes, then force exact evaluation on those values with identical answers and positive decodes. Supply intact incompatible field or analyzer coverage over a canonical match absent from those postings and observe exact work returning the match.

### FIND-006-2 · EVIDENCE_GAP · case 2, lines 88–92

REQ-016 lines 589–595 and REQ-009. text/index.rs:356–378 changes an in-memory array only. Truncation catches range bounds errors while a readable posting with an impossible position can still silently change phrase truth. Corrupt a consumed encoded position of a known positive phrase with its containing range readable. Require terminal failure, no empty success or fallback, and release. Retain required range failure coverage.

### FIND-006-3 · EVIDENCE_GAP · case 4, lines 98–107

REQ-016 lines 579–581, REQ-019 lines 710–734 and design/notes.md lines 364–369. tables/traces/input.rs:138–155 and spans.rs:43,71,88 keep witnesses separate from ownership. File-local expansion alone loses other-hour siblings. Deriving owners before masking can add visible rows of a trace whose only witness was hidden. Put a visible U→T witness and visible unlinked U sibling in different hours. Give W only a hidden link to T plus a visible unlinked sibling. Compare reopened selection with the full visible walk, including the second U row and excluding W and indirect V. Keep per-file row coordinates and separate conversation equality.

### FIND-006-4 · EVIDENCE_GAP · case 5, lines 58–61, 108–115

REQ-018 lines 684–705. history/archive.rs:734–800 exposes endpoints and parent/part relationships. history/search.rs:536–568 reduces associations to candidates. A duplicate descendant list can coexist with counted intervals, and prematurely merging overlapping occurrences can leave the same winner. Inspect the sealed reverse mapping for common and rare hits to exclude stored descendant lists per repeated part or term. Put repeated B on one ancestor/descendant chain, include internal endpoints and retries, and compare both membership and distinct occurrences before reduction against history/occurrences.rs:121. Keep the fixed-content scaling check.

### FIND-006-5 · EVIDENCE_GAP · case 6, lines 63–70, 116–124

REQ-017 lines 603–618 and REQ-018 lines 657–671. Repo-root crates/wyrd-spec/src/vala/trace/gen_ai_span.rs:181–203 supplies separate values while history/search.rs:29–65 covers only two fields and two kinds. A nested-tool-only implementation can skip system instructions, arguments, standalone results and retrieved documents. Use labeled owner-supplied eligible text for each, checking default exclusion, explicit authorized exact matches before opt-in and matching eligible posting reads after opt-in with continued default exclusion. Include recognizable unsupported storage on the exact path and unknown parts and reference targets with no inferred hits. No new extraction grammar or policy edit is required.

### FIND-006-6 · EVIDENCE_GAP · cases 5–6, lines 56–61, 116–124

REQ-004/017/018. history/search.rs:116–132, 536–550 admits each occurrence before interning. Shared text can leak a disallowed occurrence or let it win an ordinal tie. With identical text place an earlier disallowed role and later allowed role in one span and only disallowed occurrences in another. Compare role, kind, ordinals and winners with the authorized walk under fixed supplied statistics on both exact and posting paths. Keep nested-tool and hidden-row exclusions. Run both split phrase and split all-terms requests with no eligible whole-part match. Correct phrase adjacency alone cannot catch a conjunction computed across parts.
