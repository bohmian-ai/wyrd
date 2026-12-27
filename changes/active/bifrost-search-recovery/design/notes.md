# Recover Bifrost search components on current main

Status: finalized

The maintainer selected recovery as the first change in the finalized
[Bifrost search initiative](../../../initiatives/bifrost-search/design.md).
Recover the implementation and regression coverage for 001–003, 005 and
006. A Bifrost caller supplying ordered Arrow batches, eligible rows,
statistics and finite resources can match text, reconstruct recorded
histories and query independently reopened index bytes. This change ends
at that internal boundary. Users continue to see today's SQL, trace
retrieval and verification behavior.

## First useful result

The [existing log test](../../../../crates/vala/bifrost-storage/src/tables/logs/mod.rs#L334)
passes OTLP records through `project_resource_logs`. The
[projection](../../../../crates/vala/bifrost-storage/src/tables/logs/projection.rs#L403)
stores a string in `body_text` alone and leaves a structured body in
Variant. Main has no lexical reader for that batch.

Recover [log_and_custom_phrase](https://github.com/bohmian-ai/wyrd/blob/6ddd2ebe11b4d2eb7cb64b5d89ac989768ea649a/crates/vala/vala-bifrost-redux/src/vortex/text/acceptance.rs#L98)
through this same projection. Bind `payment failed` once to `body_text`.
Of `PAYMENT_FAILED`, `failed payment`, `payment` and `failed`, only the
first row matches. Exact evaluation and positional postings must agree
with those labels and return the original ranges. On a custom `detail`
column, `Straße_PAY-MENT/01.02` and `STRASSE pay ment 01 02` match the
same phrase. Null remains unknown and punctuation alone is a nonmatch.
This catches log-only logic, cross-row phrases and offsets computed from
normalized bytes. It proves no SQL registration or file publication.

## What moves together

Use the [five ordered commit groups](../../../initiatives/bifrost-search/roadmap.md#selective-cherry-pick-inventory)
and compare the adapted result to `6ddd2ebe1`. Keep the fixes, fixtures
and negative cases with the behavior they protect. Land the working batch
path first, then recover detached histories and indexes against it. The
components share analysis, resource accounting and occurrence identity.
One acceptance decision covers their composition.

| Supplied input | Result the recovered caller must observe |
|---|---|
| Ordered text batches and bound predicates (001) | Exact and indexed truth, positions and original ranges agree. Vary supplied field statistics with identical rows and check independent BM25 scores. Filter-only reads do no scoring. Invalid operands fail before a scan. |
| Projected spans and a finite region grant (002–003) | Reconstruct native Variant and byte-exact JSON histories. Repeated prefixes, retries, branches and repeated parts retain every position. Match within one part. Split and unsplit inputs yield the same local span winners, role, ordinals and evidence under the same supplied statistics. |
| Encoded history ranges (005) | Discard source batches and builders. Recover from bytes alone across region boundaries and alternate trace-owner bindings. Check prefix endpoints, exact collision handling, absent and unknown values, and refusal without partial references. |
| Text and identity ranges (006 cases 1–4) | Reopen without original rows. Counts skip bodies, phrases read positions, scoring reads needed frequencies and lengths. Verify complete IDs after Bloom pruning. Compare trace, one-hop inbound links and conversation equality against visible rows across hours, including late arrivals and duplicates. |
| Shared text and occurrence ranges (006 cases 5–6) | At fixed unique content, repeated prompts increase occurrences without repeating indexed tokens. Compare eligible spans and excerpts against canonical evaluation. A nested tool result stays restricted even beside identical allowed text. Explicit selection and posting opt-in remain separate. Hidden occurrences cannot affect visible statistics or winners. |

The [006 record](https://github.com/bohmian-ai/wyrd/blob/9647f455888fd205c507d847d9006ff4ff384741/changes/active/bifrost-vortex-nextgen-search/tasks/TASK-006-file-indexes.md#implementation-evidence-6ddd2ebe11b4d2eb7cb64b5d89ac989768ea649a)
lists implementation checks for all six cases. Its second independent
acceptance review covered only the first four. Verify all six on the
ported source and give the final two explicit review. Historical pass
counts cannot establish coverage after a crate move.

## Fit the current owners

Selective cherry-picks preserve the reviewed code and correction history.
A branch merge also imports unrelated OLAP changes and fork revisions.
Rewriting from the specification would discard working codecs and their
regressions. Resolve conflicts against the current split as follows.

- Keep text, identity and Variant history beside the existing
  [Vortex modules](../../../../crates/vala/bifrost-storage/src/vortex).
  Reuse Bloom, reservations and the current test organization. Keep OTel
  key selection in [tables/traces](../../../../crates/vala/bifrost-storage/src/tables/traces).
  Preserve stable IDs, shape checks and exact field semantics. Do not
  introduce a new crate, compatibility facade or public SDK types.
- Retain main's workspace and Vortex pins. Reconcile direct dependencies
  at the storage owner. Confirm Unicode 17 behavior against the pinned
  folding data and boundary cases. A dependency mismatch that changes
  tokens or evidence needs resolution before acceptance.
- [Execution's private probes](../../../../crates/vala/bifrost-execution/src/fused/test_support.rs#L739)
  cannot be imported back into storage. Prefer the existing test-only
  [shared allocator](../../../../crates/shared/wyrd-dev-fixtures/src/alloc.rs)
  for storage-local observations. Its size callback alone cannot distinguish
  allocation from reallocation. Preserve that distinction wherever asserted,
  extending shared test support only as needed. A known allocation and
  reallocation must register before relying on a zero. Leave execution's
  worker and process measurements intact.

## Failure and integration boundary

Keep revision 4's [component limits and exclusions](https://github.com/bohmian-ai/wyrd/blob/9647f455888fd205c507d847d9006ff4ff384741/changes/active/bifrost-vortex-nextgen-search/spec.md#req-016--independent-components-and-integration).
Prove selective reads with positive range observations. A cold open that
walks every dictionary page, a count that reads bodies, or a successful
empty answer after corrupting a consumed page fails recovery. Missing
coverage uses exact evaluation when canonical values are supplied.
Optional history pressure closes the region and retries once before
canonical fallback. Required work that cannot fit fails. Exercise exact
fit, one byte short, long UTF-8 and checksum work, dense postings,
deadlines and cancellation. Check peak admission and release on every
exit, including the lifetime of retained results.

At integration, compare the original and ported test selections by
behavior, run the affected storage tests and Bifrost checks, and inspect
the diff for accidental activation. Only callers supplying inputs in
memory may exercise this code. No catalog reads, new waits, scheduler,
edition registration, writer wiring, Oracle routing, Forge jobs, public
operations or verification changes. Detached bytes carry no fleet
compatibility promise. There is no data migration, cutover or release
switch in recovery.

The workload map (004), global statistics and fair reduction (007),
production handoff and benchmarks remain separate. Resolve 007's metering
guard before that work starts. Recovery makes no end-to-end performance
or storage claim.
