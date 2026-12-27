---
id: SPEC-bifrost-search-recovery
revision: 1
status: draft
---

# Recover Bifrost search on the current storage tier

Approve [recovery](design/notes.md) of the existing batch and encoded
components before OLAP integration. Given ordered Arrow batches, retained
field bindings, visible selections and finite resources, an internal caller
can find matching rows and spans, reopen the indexes from bytes alone and
recover the original evidence. The caller supplies complete authorized
field statistics when requesting rank. No deployed behavior changes.

This change preserves the component subset of [approved revision 4](https://github.com/bohmian-ai/wyrd/blob/9647f455888fd205c507d847d9006ff4ff384741/changes/active/bifrost-vortex-nextgen-search/spec.md)
under its REQ-016 boundary. References to revision 4 below preserve the
exact semantics of those operations. The [initiative roadmap](../../initiatives/bifrost-search/roadmap.md)
owns subsequent integration and qualification.

## REQ-001 — Preserve the implementation and its evidence

Selectively port the [five commit groups](../../initiatives/bifrost-search/roadmap.md#selective-cherry-pick-inventory)
for 001–003, 005 and 006, including repairs and regression coverage.
Keep the batch path working before adding detached codecs. Reuse
[bifrost-storage's Vortex modules](../../../crates/vala/bifrost-storage/src/vortex),
Bloom support and reservations. Keep OTel key mapping in
[tables/traces](../../../crates/vala/bifrost-storage/src/tables/traces).
Retain main's workspace and Vortex pins, reconciling required direct
dependencies at their owner. No new crate, compatibility facade or
dependency from storage back to execution.

**Proof.** Compare the resulting modules, dependency graph and exercised
assertions with the [implementation at 6ddd2ebe1](https://github.com/bohmian-ai/wyrd/tree/6ddd2ebe11b4d2eb7cb64b5d89ac989768ea649a/crates/vala/vala-bifrost-redux/src).
Account for moved tests by the failures they catch. Verify all six
[006 cases](https://github.com/bohmian-ai/wyrd/blob/9647f455888fd205c507d847d9006ff4ff384741/changes/active/bifrost-vortex-nextgen-search/tasks/TASK-006-file-indexes.md#acceptance-in-order)
on the integrated port, explicitly reviewing shared postings and sensitive
content in cases 5–6. Historical passes and matching test counts alone
cannot establish recovery.

## REQ-002 — Match the same text through every reader

Bind the field and validated operands before scanning. Preserve revision 4
REQ-002, 003 and 005 for Unicode 17 analysis, token and list predicates,
phrase and ordered proximity, prefix, wildcard, regex, fuzzy matching,
Boolean truth and BM25. Exact, in-memory and reopened postings must agree
on matches, positions, original source ranges and requested scores.
Invalid operands fail before evaluation. A filter performs no scoring.

**Proof.** Through the [log projection](../../../crates/vala/bifrost-storage/src/tables/logs/mod.rs#L334),
`payment failed` matches `PAYMENT_FAILED` as a phrase, never reversed
words or words split across records. Repeat on a differently named UTF-8
column. Check each predicate family against independent matches and near
misses across all three readers, including invalid operands where applicable.
Cover Unicode 17 folding data, original offsets after expansion, accents,
null, tokenless values and a phrase crossing a posting block. Vary supplied
statistics with identical rows and verify independently calculated scores.
Observe scoring on ranked input and zero scoring on the equivalent filter.

## REQ-003 — Reconstruct captured histories losslessly

For [projected spans](../../../crates/vala/bifrost-storage/src/tables/traces/projection.rs#L97),
bind the retained field ID, path and supported shape. Reject ambiguous
bindings. Within each bounded tenant-local region share equal parts and
ordered prefixes while retaining every occurrence and endpoint. Verify
equality on bytes even under hash collision. Preserve typed Variant values,
exact JSON spelling and missing, redacted, unknown and unsupported values
under revision 4 REQ-018 and 022 and the existing
[Variant contract](../../../architecture/bifrost-design.md#variant-shredding).

**Proof.** Drop the input, builder and live region. Reopen using only
encoded ranges and their original binding. Compare reconstructed values
and coordinates across branches, retries, repeated parts, region splits
and two owner-defined mappings. Inspect shared parent links and internal
endpoints. A flat sequence of copied part references or a second full
residual copy fails even when decoded values agree.

## REQ-004 — Return only eligible span evidence

Apply supplied visibility and field selection before scoring or accessing
statistics. Match within one eligible part. Preserve revision 4 REQ-017
local candidate selection, including role and kind filters, best ranked
part, earliest literal match and deterministic ties. Preserve the winning
trace, span, field, role, ordinals and original range. Keep captured input
and output as defaults. System instructions, tool arguments, tool results
and retrieved documents require explicit selection and separate posting
opt-in. Indexing never grants access.

**Proof.** Compare exhaustive occurrence matching with reopened postings
and merged split candidates under the same supplied statistics. Increasing
retries at fixed unique content must increase occurrences without repeating
indexed token work within a region. Check prefix intervals, including
overlaps, without stored descendant lists per repeated part. A phrase
or all-terms request split across parts fails. A nested tool result beside
identical permitted text stays restricted. Observe statistics keys requested
when matching visible input, output-only and hidden-only terms together.
Input ranking may request only the visible input term’s frequency. Omitting
that required frequency must fail. Check the same winners without hidden
rows. For each sensitive field, prove exact matching before opt-in, then
trace a posting through its occurrence to the same winning evidence after
opt-in. Default searches still exclude it. Unknown parts and external
references supply no inferred hits.

## REQ-005 — Read only the required ranges

Bind detached indexes to immutable ranges without access to builders,
source batches or decoded bodies. Preserve final row coordinates, field
identity, analyzer and coverage. Check complete binary or string keys
after any Bloom pruning. Keep owning trace IDs, repeated incoming link
targets and conversation equality independent. Missing or incompatible
coverage uses supplied canonical values for exact evaluation. Corrupt
consumed data fails the operation without partial success.

**Proof.** Increase unrelated rows, regions and keys. Opening work and
scratch stay constant. Record actual range reads. Covered term counts
read IDs without positions or scoring streams. Phrase counts additionally
read positions. Ranked matches read frequencies and lengths. Counts and
trace metadata selection decode zero bodies. A missing term expands zero
occurrences. A rare hit skips unrelated posting and reverse-map blocks.
Force an exact scan and observe body decoding with identical answers.
Supply incompatible postings missing a known match and require its recovery.
Corrupt an untouched page, then consume it. Only the latter read fails.
An impossible consumed position in a readable range also fails without
fallback. Compare identity selections with exhaustive visible rows across
hour boundaries, duplicates, late arrivals
and keys differing in the final byte. Include every visible sibling of a
directly linking span once. A hidden or indirect link cannot bring in a
visible sibling. Missing conversation IDs never form a group.

## REQ-006 — Respect caller grants and interruption

Apply [Bifrost resource invariants](../../../architecture/bifrost-design.md#resource-and-failure-invariants)
and revision 4 REQ-012–013 to component work. Reserve before growth,
including scratch and finalization. Retained output stays charged until
released. If a complete history cannot fit, close the region and retry
once in an empty region. On continued optional refusal or refused
finalization retain canonical input with no partial references or postings.
Required work that cannot fit fails.

Check cancellation and deadline at the first applicable bound since the
previous check, including within long inputs and through the final interval.

| Work | Maximum between checks |
|---|---:|
| Analysis input | 64 KiB |
| Postings decoded | 8,192 |
| Expansion dictionary terms examined | 1,024 |
| Candidates scored | 1,024 |

**Proof.** Measure peak charged bytes, retry count and release on success,
refusal, corruption, cancellation and timeout. Exercise exact fit, one byte
short and zero optional grant. Interrupt dense postings, long UTF-8 and
checksum work. Record maximum work deltas between checks from entry
through exit, including the final interval. Verify recovery on a subsequent
call. Preserve allocation, reallocation and byte observations with positive
controls for each asserted zero. Preserve [execution's worker and process probes](../../../crates/vala/bifrost-execution/src/fused/test_support.rs).
Confirm enabled probes observe real work. Inspect the disabled path for
zero per-block diagnostic updates, allocations, locks and clock reads.

## REQ-007 — Keep production unchanged between merges

Inspect each integrated diff and its consumers. Components operate only on
supplied inputs. They add zero HTTP requests, catalog or Bifrost statements,
remote reads and sequential I/O waves. No edition registration, production
writer, reader or planner activation, scheduling, publication or new waits.
Keep existing SQL, trace retrieval, hosted verification and
[public surfaces](../../../architecture/bifrost-design.md#public-surface)
unchanged. Detached bytes establish no deployed file compatibility promise.

There is no activation or data migration in this change. Offline workload
mapping, global statistics and fair reduction, the 007 metering guard,
distributed execution, Forge integration and benchmark qualification
remain outside approval. Component evidence establishes no performance
claim or production handoff.
