# TASK-003 A2 · ACCEPTANCE_READY

Acceptance mode releases scenarios 1–3 for internal in-memory implementation only. The proposed operation has no executable starting path. TDD is `NOT_APPLICABLE` for all three. No retained findings. See [independent validation](findings-validation.md).

## Subject

Single root `/home/thorrester/orca/workspaces/wyrd/searc`, WORKING_TREE on `14178306f3bb19357a81c69aef962904a81cab11`. Only `changes/active/bifrost-vortex-nextgen-search/review/a2-acceptance-02/` excluded. SHA-256 identities follow.

| Input | Digest |
|---|---|
| `git diff --binary HEAD` | `cf17c779e83a6829ebfd09e20ac0f5bf230819112c1f4783726d1148de1185b0` |
| `git ls-files --others --exclude-standard -z \| sort -z \| xargs -0 sha256sum` output | `001fbc6d29067b46b3725d1d5ac0b66791a055bb26e7f4d873345ec88253d030` |
| [Approved SPEC-bifrost-vortex-search-engine revision 3](../../spec.md) | `387dcd445d02250be4043f1b1bfc93b748636cfec4aae293221ba39ddfeb9c10` |
| [TASK-003](../../tasks/TASK-003-a2.md) | `c8ca565163726bc4fbffdc421572a9c5e49726716cf64dd54727c813f9291027` |

Applied the plan's A2 boundary, TASK-001 and TASK-002 handoffs, design notes §Early ownership and exclusions, Bifrost §Resource and failure invariants, and current spec-driven development §§Implementation readiness, Executable acceptance and Acceptance integrity. REQ-016's preliminary test review applies where failing tests are executable. The current transition rule covers this new composition before production edits.

## Acceptance matrix

PASS assesses decisions and scenario sufficiency. Runtime results remain outstanding. Paths are relative to the Redux crate's src directory.

| Scope | Source and proposed decision | Distinguishing observation | Result |
|---|---|---|---|
| 1 · REQ-016–018 | OTLP through tables/traces/projection.rs, vortex/variant/history/{encode,occurrences}.rs into proposed history/search.rs. Filter each occurrence before exact-byte sharing and bind distinct lexical values through text/{column,mod,exact}.rs. | Confirm committed and fallback forms. Ten winners, reversed rows, shared span IDs across traces, independent fields, restricted roles and nested kinds expose lost or leaked membership. Cross-part misses, nested ties, literal 8..14 and decoded 0..2 and 3..9 after reuse expose boundary and lifetime errors. Positive A1 counts grow while exact reads track distinct bytes including fold-equivalent spellings. Literal analysis and scoring stay zero. | PASS |
| 2 · REQ-005, 016–017 | text/{stats,eval,answer}.rs supply scores, truth and ordered ranges. Reduce and merge complete field-local winners by binary pair, score and original ordinals. | Swapped frequencies move ln(4/1.5) between parts. Repeats and excluded stronger hits cannot bias ranking. Both arrival orders must match unsplit evidence including ties, one-sided pairs and preserved slots. A true zero without a range survives. Filter parity and a positive ranked control expose hidden scoring. | PASS |
| 3 · REQ-005, 016–018 | history/{occurrences,work}.rs and text/work.rs retain separate allowances and share cancellation. Search and merge propagate typed failure atomically. | Invalid literals, IDs and statistics, fallback refusal, cancellation and late corruption cannot yield partial success. Vary association and payload growth separately with actual capacity, refusal and uncharged controls. Interrupt active scoring, literal scanning and merge within applicable 65,536-byte or 1,024-candidate bounds. Distinguish scratch, outstanding loan and live results across grants through drop, reuse and fresh-token retry. | PASS |

## Assignments and limits

[behavior-rev](task-review-behavior.md) covered producer through consumer, requirements, proof and exclusions. [invariant-rev](task-review-invariant.md) covered shared loans, ordering, merge ownership, interruption and release. Fresh ponytail-rev independently checked both and the full matrix. No additional specialist boundary arose. Existing owners remain in one crate with no cross-tier or substantial abstraction change, service recovery, new authority decision, shared concurrent execution or persistent format. Local atomic failure and retry fall within invariant coverage.

Review 01 assessed a superseded draft. The plan records 54 earlier component passes for preservation. No A2 execution, selectors, RED/GREEN, builds or benchmarks were required or run here. Candidate review must inspect actual joined tests, controls, measured work, existing Arrow and history preservation, format and lint results. No PostgreSQL, Scribe, object storage or Vault wait is added or moved. Gate G remains open. A3 owns distributed statistics, authorization, global limits and integrated discovery.
