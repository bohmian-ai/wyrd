---
id: TASK-007
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-search-engine
spec_revision: 4
requirements: [REQ-005, REQ-006, REQ-007, REQ-012, REQ-016, REQ-017]
depends_on: [TASK-001, TASK-002, TASK-003]
---

# Compute corpus statistics, rank matches and reduce results

[Approved revision 4](../spec.md) · [Statistics and reduction](../design/notes.md#exact-statistics-and-result-reduction-e2-e4-and-a3) · [Discovery](../design/engine.md#agreed-discovery-behavior) · [Source and acceptance](../plan.md#source-and-acceptance)

At `6ddd2ebe11b4d2eb7cb64b5d89ac989768ea649a` a caller can score with
hand-supplied counts and merge two sets of span winners. It cannot compute
exact population statistics or turn complete field contributions into one
bounded, fair result. Deliver those pure operations for 009 and 012 under
REQ-016. Paths below start at `crates/vala/vala-bifrost-redux/src/vortex/`.

The [first review](../review/task-007-acceptance-01/verdict.md) requested
stronger observations. References below identify the
[validated findings](../review/task-007-acceptance-01/findings-validation.md)
for renewed review against the same source.

## Release and execution order

Obtain one maintainer-initiated `ACCEPTANCE_READY` covering **all four cases
together** before either slice. All four journeys are new operations, TDD
`NOT_APPLICABLE` under [executable acceptance](../../../spec-driven-development.md#executable-acceptance).
Write the corresponding tests alongside each capability, starting with its
observations. Preserve existing E1 and A2 behavior. If a change to an
executable result becomes necessary, stop that change for independent
baseline tests, genuine behavioral RED and renewed acceptance before editing
production. Never count missing symbols as RED.

Before production edits, integrate both maintainer-requested repository
gates from the separate worktree. Record their commit and actual mise commands.
Require `lint:bifrost:file-lines` to enumerate local `src/vortex/**/*.rs`
alongside Oracle, storage and fork checks. Require a narrow local Vortex
source check rejecting raw `std::str::from_utf8`, `crc32c::crc32c*` outside
metered owner wrappers and optional mutable TextWork or IdentityWork.
Verify clean execution and isolated negative controls for each rule,
including a 2,501-line local file. No broad exemptions. These gates are
absent at the planning pin. Block implementation until landed. Repin the
integrated base and renew affected acceptance if gate work changes reviewed
behavior or proof.

- **Slice A** owns cases 1–2 in its own worktree and PR. Own stats,
  history contribution adapter, shared metering and table changes here.
  Obtain independent Astra candidate PASS and integrate before starting B.
- **Slice B** owns cases 3–4 in a separate worktree and PR based on A.
  Own answer reduction, span winner adaptation and evidence. Repeat A on
  the combined candidate and obtain Astra PASS. Keep each Rust file at
  most 2,500 lines, including tests.
- Count unsuccessful Astra candidate rounds per slice. After two without
  PASS freeze edits. Before round three require an independent Astra
  `$5why` audit tracing the trigger, owning invariant, missed proof and
  smallest correction with evidence. Record the diagnosis, uncertainties
  and targeted regression before resuming through review remediation.

No SQL, catalog, authority decisions, publication, new waits, cache,
scheduler, transport, wire types or benchmark runs. Oracle later supplies
one complete authorized view and terminal handling. 012 validates public
requests, cancels sibling work and measures the actual encoded response.

## Shared ownership and failure contract

Use synchronous internal Rust operations. Borrow supplied inputs through
reduction. Hold output charges until the last result using their storage
drops. Use one finite caller grant and cancellation/deadline context across
partitions and phases. History decoding retains its existing HistoryWork
and escape lifetime. Never retain a borrowed occurrence past that lifetime.

Every new variable-length scan, hash, comparison, probe walk, merge,
copy and excerpt operation requires `&mut TextWork` end to end. No optional
meter or unmetered convenience path. Use `text/work.rs` input_room and
advance with WorkUnit::InputBytes **before crossing** the remaining room.
Accumulate actual raw bytes visited across calls, including both compared
inputs, repeated passes and short fragments. Split on scalar boundaries
when slicing strings. No whole-value equality, hashing, sorting comparator,
prefix count or copy followed by retrospective charging. Poll on entry,
at the first REQ-012 limit (64 KiB input, 1,024 candidates, 8,192 postings,
1,024 expansion terms where applicable) and before success. Count fixed
work in long probe/merge loops too. Propagate interruptions immediately.

Borrow validated `&str` or retain `ChargedString` plus checked ranges.
Use `Charged<T>` for growing buffers. Admit capacity before growth, including
simultaneous old/new tables, scratch and output. Check sizes, offsets,
counters and sums for overflow. Refusal or exhausted grants return
`SearchError::Resource`, malformed requests `Invalid`, cancellation
`Cancelled` and expiry `Deadline`. Preserve upstream failures including
`CandidateError::{History, Search}`. On failure discard all partial state
and release this operation's charges. Caller-owned inputs remain charged
until dropped. Never retry with approximate counts or fewer groups.

## Slice A — From authorized contributions to E1 scoring

Extend `text/stats.rs`. One accumulating owner per authorized source and
logical field fixes ordinary versus distinct-content semantics at creation.
Its fallible operations take a partition's borrowed values and mutable work,
then consuming finish returns one immutable `FieldStats` for that field.
Consume each supplied partition once. A failed contribution invalidates the
whole operation. Do not expose a finishable partial accumulator on error.
Choose filter versus rank before creating the accumulator. Filters pass
`None` to BatchText and agent filters use Mode::Filter. Literal skips scoring.

The internal caller selects the population once. Give it a fallible
filter/rank operation over supplied partitions and a separate consume-once
statistics operation returning `Result<FieldStats, SearchError>` for ordinary
values or `Result<FieldStats, CandidateError>` at the history boundary.
The rank route invokes that same operation once per field before evaluation.
The filter route must bypass the input iterator for statistics entirely.
Keep errors on the existing typed paths. No public request type is needed.

1. For ordinary fields use the same bound Arrow column as
   `text/mod.rs::BatchText` over real log/custom batches. Access
   `column.rs::TextColumn::value` through the binding. Stream non-null
   values through `text/analyzer.rs::Tokenizer::analyze` with a Tokens sink.
   Per document use the exact returned token length and one increment per
   distinct normalized key (a last-seen document ordinal suffices). Ignore
   zero length. Accumulate checked u64 documents, tokens and df across
   partitions, including identical rows separately. Keep every normalized
   term needed by E1, including expansion keys. Empty input yields zero
   counts and no positive score.
2. In `variant/history/` walk `HistoryRegion::occurrences` from
   `occurrences.rs` for the supplied authorized field before any winner
   filter. Match Field::name for input/output and use the same field
   classification as search, keeping typed tool results separate. For an
   explicitly supplied sensitive field reuse the bound path and
   `sensitive.rs::extract_field_occurrences` callback used by
   `search_sensitive_rows` before request-specific filtering. Do not
   infer field eligibility from raw JSON or indexing. Release escape
   scratch after dropping the iterator on all exits. Route each decoded
   text by field and hash across **all** input
   partitions. Use the same distinct set across regions for that field.
   On a hash match compare exact decoded UTF-8 before analysis. Equal bytes
   skip tokenization. Keep unequal collisions separately, including distinct
   originals normalizing to one key. Retain a charged copy once per distinct
   text when region borrows expire. Ignore role, conversation and local ID
   for identity. Feed first occurrences through the ordinary counting sink.
   Never sum partition-local distinct counts or derive counts from winners.
3. Reuse `variant/history/search.rs::SlotTable` at its owner. Its slots
   already store hashes. Extend the shared probe with fallible metered
   comparison for variable keys and propagate errors through resize and
   insertion. Boolean `find` alone cannot express interruption. Rehash from
   stored entries only. No parallel hash array or caller resize callback.
   Keep history-private types behind the adapter. Share only the minimum
   Vortex-internal visibility needed for common table operations.
4. Preserve `FieldStats::try_new` for supplied counts. Its boxed copies
   and unmetered sort cannot finalize a charged corpus. Share validation
   and the existing BM25 calculation. Transfer admitted key storage and
   counts into FieldStats with lifetime-bound reservations and metered
   lookup through both `text/eval.rs` calls to FieldStats::score (including
   expansion selection). Avoid cloning the corpus or rebuilding
   it per batch. Use the same finalized reference in `BatchText::exact`,
   `indexed` and `HistoryRegion::search` with `Mode::Rank`. Apply service,
   time, role and kind restrictions only to eligible winners.

## Slice B — From field winners to evidence

Extend `text/answer.rs` with a sibling reducer as needed. Take ordered
sources and fields, replayable complete partition results or their errors,
total K (default 20), shared execution row allowance, selected-byte grant
and mutable work. Reject K below the source count before scanning. Keep
the result limit distinct from the execution allowance. Charge each input
candidate against the supplied row allowance on ingestion, including
duplicates. Meter revisits as work. Exhaustion fails the operation.

- Adapt true rows from `Answer::truth/scores/source_ranges/positions` with
  original borrowed values, source-local record identity, optional logical
  tie key, authorized locator, coverage and supplied selected-value cost.
  For ordinary literal input take the supplied original match range (no lexical Answer required).
  A view-local opaque coordinate can associate fields of a keyless record.
  Never use physical order for durable identity or expose that coordinate.
  For spans use `Candidates::iter` and the winner comparison behind
  `Candidates::merge` in `variant/history/search.rs`. Share RankKey::beats
  with the bounded fold. The existing consuming merge copies complete
  winners, so use it for split/whole parity, never to build an unbounded
  intermediate in the reducer. Retain references to the winning occurrence.
- For each field scan every partition into a bounded best K+1 **distinct**
  record set. Update a retained span by highest unrounded score then earliest
  message and part, or earliest ordinals for literal. Rank spans by descending
  score then binary trace and span IDs, literal by IDs. Ordinary ties and
  literals use stable logical key when available, otherwise matched field
  and original value bytes. Indistinguishable ties may choose any tied
  member with its own evidence. Never compare scores across populations.
  Keep only charged coordinates and ranks. Compare tied bytes lazily.
- Order only retained entries. Visit local rank first then declared field
  within each source, keeping each identity at its first appearance. A
  deeper entry already has K+1 distinct predecessors in its own field,
  sufficient for selection and one extra witness. Duplicate occurrences
  cannot consume these slots. Across sources take one distinct hit per
  nonempty group per round in request order until K or exhaustion. Return
  every group and its coverage. Report more only with an additional distinct
  eligible record beyond that group's allocation. Finish checking all
  inputs even if the limit appears filled.
- Replay borrowed coordinates for selected records to collect **all**
  authorized matching fields in request order, including ranks outside
  the retained prefix. Keep primary field, score, terms, evidence and
  location together from first appearance. Use original positive ranges
  and positions to mark terms visible in the excerpt per
  [Match](../design/engine.md#agreed-discovery-behavior). Preserve the
  full winning match and score independently of that display. A2 exposes only
  the first range. For selected lexical parts lacking ranges, bind the
  original predicate to the winning borrowed text via PreparedText::prepare
  and bind_strs, then call exact without scoring. Do this only for selected
  parts. Keep this work separate from excerpt extraction controls.
  Preserve the complete first phrase span from first through last token.
  Literal uses its original range and no score. No cross-part matching.
- For a match of m scalars up to 512, take floor((512−m)/2) before it,
  the remaining context after it, shifting unused room to the other side
  at either edge. For a longer match take its first 512. Walk backward
  and forward from validated original byte boundaries, stopping once
  bounded. Never traverse the entire prefix to count scalars. Preserve
  original UTF-8. Size from the selected ranges before copying. Sum each
  selected primary's supplied value cost once plus actual excerpt UTF-8
  bytes with checked arithmetic. Admit the complete selection before
  materializing it. Account memory separately from this logical byte sum.
  Return grouped coordinates, authorized evidence and consumed counts.

## Acceptance in order

Use inline Rust owner tests in `vala-bifrost-redux`. Cases 1–2 exercise
the actual accumulator and scoring calls. Cases 3–4 drive the production
reducer with those results plus controlled boundary inputs. Independent
references may exhaustively enumerate the small fixtures only in tests.

1. **Rank ordinary records (REQ-005, 006, 016).** A caller ranks
   both log `body_text` and custom `detail` columns for `c` over
   `a c`, `b c`, `d d`, null and punctuation only. Split
   1+4 and compare reversed and unsplit contributions. Require N=3,
   tokens=6, df(c)=2, df(d)=1 and two ln(1.6) scores through exact and
   postings with identical truth, ranges and positions. Repeat c in one
   row and check changed length and tf with unchanged df against REQ-005.
   Service exclusion of one matching row preserves the other's score.
   Removing that row from the supplied population gives N=2, df(c)=1
   and ln(2). Exercise empty/tokenless input and filter-only parity.

   **FIND-007-1.** On both bindings run prefix `a` over partitions
   [`aa ab`, `aa x`] and [`aa ab`, `zz zz`] and again as one batch.
   Use the computed field statistics throughout. Require N=4, tokens=8,
   df(aa)=3 and df(ab)=2. In both exact and indexed results the two
   separate `aa ab` records each score ln(2) from the rarer expansion
   `ab`, ahead of `aa x` at ln(5/3.5). `zz zz` misses with no score.
   Check original positions and byte ranges for both expansions on
   each duplicate and only `aa` on `aa x`. Ranking here compares scores,
   preserving E1 row order. Hand-supplied counts bypass this check.

2. **Rank distinct agent content (REQ-005, 006, 012, 016, 017).** An
   investigator searches ten distinct spans repeating decoded `red fox`
   across regions in native and escaped forms. Include `RED fox` and
   `blue dog` in the same field, the latter excluded by role, and repeat
   `red fox` independently in another field. Require first-field N=3,
   tokens=6, df(red)=2 and second-field N=1, tokens=2, df(red)=1.
   Compare E1/A2 scores and every eligible span with independent decoded
   sets through permutation and repartition. In separate role and kind
   variants put an earlier equal-scoring duplicate of `red fox` before
   the eligible part of one span. Admit both first, then exclude only
   the earlier role or only its part kind within the same authorized
   population. Assert the winning ordinals and provenance switch, all
   ten repeated spans still match and counts and scores stay fixed.
   Use only authorized kinds for that field. Exercise the explicit
   sensitive-field adapter with repeated decoded content in its own
   population. A competitor outside the supplied view contributes nothing.
   Force equal hashes through the real table, resize, then probe
   both unequal keys and duplicates. Exercise a failed contribution,
   refused growth and cancellation during equality. No partial stats.

   **FIND-007-4.** Separately add a unique nested tool response `green owl`
   beside ordinary input text in the first field above. Query `red` with
   text-only winners. With text-only supplied population scope require
   the same counts, scores, IDs, ordinals, winning A2 text and first
   match byte range as physically removing the tool response (N=3,
   tokens=6, df(red)=2, ln(1.6)). Slice B checks rendered excerpts in
   case 4 through the real reducer.
   Explicitly supply both kinds for the population and keep the winner
   restriction unchanged. Require N=4, tokens=8, df(red)=2 and ln(2)
   per matching part, with no tool evidence. Use the real nested occurrence
   walk. A separate sensitive column cannot expose this field/kind error.
   Oracle still decides the authorized scope.

3. **Discover across sources (REQ-005–007, 012, 016).** A caller supplies
   1,000/2/0/100 eligible records. Require 9/2/0/9 at 20 with empty group,
   retained coverage and correct extra witnesses. Compare complete groups
   to independent exhaustive field ranking, interleaving, collapse and
   round allocation, including a partial last round and invalid small K.
   Add a late partition winner, duplicate-heavy prefixes hiding a distinct
   next hit and one record first in field two but below K+1 in field one.
   Require both fields in request order with field two's score, terms,
   locator and excerpt despite incompatible score scales. Check distinct
   equal-text records, keyed and keyless cutoff ties, literal order and
   unchanged results across splits except interchangeable tied members.
   An exact fill plus duplicates alone has no more hits. One additional
   eligible identity changes that answer. A failed last source fails all.

   **FIND-007-3, shared with case 4.** Use K=2 and six true candidates
   in two ordered sources. Supply three ordinary hits A/B/C, then span
   hits X/Y/X across partitions with the last X a weaker duplicate.
   A and the first X win. Keep replay active for matching fields. With
   six rows available require both winners, exactly six debits and zero
   additional debits on replay. With five require Resource on the final
   X at ingestion, before collapse, even though both slots can already
   be filled. Keep other grants ample. Verify no partial groups and full
   release. Each source fits alone, so resetting the allowance per source
   or charging only distinct identities must fail this control.

4. **Open the winning evidence (REQ-007, 012, 016, 017).** An investigator
   opens repeated parts of one span across partitions. Compare whole,
   merged A2 and bounded reduction for a later higher score, tied scores,
   literal earliest ordinals, binary trace/span ties and multi-field overlap.
   Assert exact IDs, field, role, message, part, terms and original slices.
   Replay case 2’s nested tool variants through the reducer. Require
   identical original excerpts for removal and text-only scope, and
   no tool evidence with the expanded population and text-only winners.
   Check a phrase split across parts misses. Exercise first versus later
   matches, phrase extent, multibyte and decomposed text, near both edges,
   a middle match after >64 KiB, and a >512-scalar literal. Compare exact
   slices to a scalar reference. For an all-terms query with `red` and
   `fox` separated by 600 spaces in one part, require both contributions
   in the E1 score, a first window starting at `red` and only `red`
   marked within it. For two winners costing 7 and 11 bytes
   with excerpts `é` and `猫`, 23 bytes succeeds and 22 fails Resource
   with identical ample memory and row grants. Use case 3 for shared row
   exhaustion. Separately exercise deadline and cancellation. Never trim groups or leak a partial answer.

## Hot-path complexity and bounded-work controls

Measure actual operations independently of reported counters. Enable probes
only in tests, prove positive controls first and include the final interval
through exit. For `count_thread_allocations` comparisons use deterministic
`FairSpillPool` directly, never bounded_memory_pool or TrackConsumersPool.
Hold setup and input ownership outside measured closures.

**FIND-007-5, cases 1, 2 and 4.** Use the actual component grant binding.
Record the caller's pre-existing input charges. In A keep a finalized
ordinary FieldStats live while reading a second field through canonical
escaped history. Demonstrate positive escape scratch and retained counts
independently. Choose a finite grant under which each operation succeeds
alone and the overlap exceeds remaining room at required scratch growth.
Require the owner's typed resource failure before capacity grows. Keep
the first result usable and charged until dropped. Repeat with enough
space for both, score with the retained statistics and observe scratch
release. Two unrelated equal ceilings would incorrectly accept the
constrained run. In B observe the selected storage charged through last
use even after reducer scratch drops. Check owner and shared pool balances
while live, after each drop and on failure, returning to the caller's
baseline with inputs intact. The logical 23/22-byte test cannot prove
physical admission.

1. Compare the filter route with direct unscored E1 on the same bound
   input. Require zero stats construction, zero stats/score allocations,
   no score buffer, zero scored candidates and zero term scores via
   `count_scores_for_test`. Ranked control must exercise each probe.
   Separate normal truth and evidence allocation from scoring overhead.

   **FIND-007-2, cases 1 and 2.** At the actual filter/rank dispatch
   independently observe pulls of statistics partitions, including the
   first peek, separately from evaluation reads. Cover any separate agent
   dispatch. With the same contributions require zero stats visits for
   filtering, exactly one per supplied partition per field for ranking
   and the same matching records. Demonstrate evaluation ran in both
   modes and that a required evaluation failure still propagates. Direct
   unscored E1 and A2 calls alone bypass the decision under test.
2. At 1× and 10× repetitions per field keep **stats-phase** analyzed tokens,
   distinct documents and df flat while occurrence visits grow. Force a
   collision with >64 KiB equal prefix and unequal tail. Arm cancellation
   inside comparison after hashing and a successful first chunk. Measure
   raw bytes inspected through exit, including many short comparisons.
   Require ≤64 KiB between checks, no later tokenization and full release.
   Refuse the next table growth after successful inserts, before capacity
   changes. Check pool and owner balances against entry on every path.
3. With fixed K, fields, sources, winners and grant increase trailing losers
   10×. Count candidates visited, retained slots, peak scratch, payload
   reads and copied bytes. Visits grow, retained ranks stay within K+1 per
   field, group scratch stays bounded by sources, fields and K, and output
   copies stay flat. No losing payload gathering. Isolate unavoidable
   keyless tie comparisons. Include a final winning replacement to expose
   early stop.

   **FIND-007-6, cases 3 and 4.** In separate runs interrupt ingestion
   and replay of more than 1,024 candidates each. Include a long run of
   duplicates that never enter the retained set. Also interrupt an actual
   keyless tie comparison on equal scores with original strings sharing
   more than 64 KiB before differing. Confirm the successful ordering
   first. Arm inside each target after successful work. Count actual
   visited candidates, including duplicates, and raw bytes inspected on
   both sides independently of the work meter. Through exit require a
   cancellation check by the first applicable limit of 1,024 visits
   or 64 KiB cumulative input. Fail polling only on insert or at exit.
   Require Cancelled, no subsequent gathering, no partial result and
   full release. Replay consumes work without spending the row grant again.
4. Compare 1×/10× long multibyte prefixes with fixed match coordinates
   relative to the suffix. Require identical excerpts, bounded context
   visits and zero whole-prefix copy or revalidation. Interrupt inside
   the active scalar walk, after the
   entry check with little input room left from earlier work,
   so the cumulative check fires within 64 KiB even for a short window.
   Supply valid ranges directly to isolate extraction from matching.

## What the results establish

Cases 1–2 show why one match scores higher and whether repeating a
conversation or hiding content changes the ranking. Cases 3–4 check
that a small source remains visible and the selected field, location
and original excerpt identify the winning occurrence. Compare these
to independent expected answers. Agreement between two readers alone
can preserve the same ranking error.

The scaling controls measure work and memory at fixed output. A complete
scan still visits every supplied candidate. These checks cannot establish
wall-clock speed or whether people prefer BM25's ordering for broad
questions. [012](TASK-012-discovery.md#acceptance-in-order) repeats the
journeys through real clients and workers. After the
[benchmark hold](../plan.md#benchmark-hold), [013](TASK-013-log-search.md)
qualifies log search and [014](TASK-014-agent-qualification.md) compares
agent search with exact evaluation on the same capture. Keep judgments
of relevance separate from latency and answer parity as described in
[discovery design](../design/engine.md#agreed-discovery-behavior).

## Verification

Use domain names such as `stats_acceptance.rs`, `reducer_acceptance.rs`
and `fair_discovery_*`. Never name Rust tests or files for tasks or case
numbers. Follow the [component lane](../plan.md#component-lane) sequentially
per journey, including both prerequisite gates. Preserve
`text/acceptance.rs` supplied statistics, predicate and bounded-work proof,
`variant/history/search_acceptance.rs` span, literal and role proof and
detached posting parity. Repeat affected earlier cases before advancing.

For **each** cancellation and refusal, prove execution reached the target
with other limits ample, run the successful neighbor, then locally remove
only that check and verify the same assertion fails for the intended reason.
Restore immediately and rerun clean. Record the mutation and observed failure.
An earlier gate, compile failure or later generic error cannot satisfy it.
Record exact selectors, commands, tested revisions, observations, release
balances and limitations against this single list. No benchmarks or profiles.
