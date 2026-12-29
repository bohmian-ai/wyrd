# Vortex layout and writer

[Initiative](design.md) · [Sequences and message sources](telemetry.md) · [Publication](operations.md)

## Resolve once

The [crate boundary review](crates.md#integration-risks-found-in-the-current-code)
defines how to compose search with existing Bloom, OnPair, time and
sort-key strategies. Install one writer per non-overlapping physical path.
Keep table policy and the three Wyrd layouts in Bifrost storage.

Extend the existing [layout validator](../../../crates/vala/bifrost-storage/src/catalog/layout.rs)
and [writer strategy](../../../crates/vala/bifrost-storage/src/vortex/edition.rs).
Compile the [declared policy](interfaces.md#generic-table-policy) into
typed field operations once per output definition or scan input. Match
by immutable table identity, retained table version, root and nested
Iceberg IDs, physical type, cardinality and optional Variant key path,
shape, logical field and analyzer revision. Resolve old inputs under
their own definitions. A rename changes display only. Permit reuse
across versions only with equal effective binding and enabled policy.

Use one scalar text builder, one positional reader, one exact-key builder
with scalar and repeated-value adapters, and one reversible Variant sequence codec.
Keep the table-specific projections in the table owners. No per-row schema
lookup, dispatch on table names, second schema version or universal header.
Unselected ordinary fields take today's writer path with no index state,
footer tags, additional reservations or search work.

## Single object, three optional layouts

Freeze all three in `WYRD_2026_12_1`. Attach field-local layout children
through Vortex's native layout and segment references. Register
`wyrd.text.v1` and `wyrd.key.v1` as transparent wrappers and
`wyrd.variant.v2` as the Variant layout with the optional history child.
Keep `wyrd.variant.v1` unchanged. The existing footer
locates each selected field. Ordinary text and exact-key fields keep their
canonical data child. A shared history **is** the physical value for its
encoded rows. A history-aware reader reconstructs the logical Variant.
There is no second full history, sidecar, shadow table or separate commit.

```text
immutable Vortex object in final row order
  ordinary column       canonical data with current compression and pruning
  indexed text          canonical data | text directory → regions → pages
  indexed key           canonical data | exact directory → regions → pages
  history Variant       residual and row tags | canonical exceptions
                        region → parts, elements, ordered references, row endpoints
                        optional text directory → part postings, occurrences
  native footer         field layouts and checked segment references
```

Prefix sharing was selected in the [flat versus prefix comparison](../../completed/2026/bifrost-search-history.md#decisions-and-lasting-constraints).
The history child can stand alone on any declared Variant array path.
Its ordered references use flat ranges or the winning prefix topology.
Search-only occurrence mappings belong to the optional text directory.
A storage-only field needs no message parser, analyzer or occurrence index.

The layout directory identifies kind and revision, binding, analyzer where
applicable, covered row range, region descriptors, counts and segment
references. Exact and lexical acceleration are complete or absent for each
declared field in a file. Absence never means no matches. Explicitly encode
an empty but complete field. History row tags distinguish shared, canonical,
missing and null. Canonical exceptions still participate in indexing when
eligible. Record separate coverage for each operation.

Use little-endian fixed integers, unsigned LEB128 for variable counts and
low-bit-first packed unsigned arrays with explicit width and count. Use
checked u64 file offsets, byte lengths, row bases and totals. Region IDs,
local ordinals and bounded counts are u32. Split before overflow. A value
requiring wider local representation takes the canonical path and declines
any affected optional index. Long keys use length-delimited overflow
segments with full-byte comparison. Never shorten a key or truncate a list.
Validate directory and page CRC32C, counts, monotonicity, restart offsets,
ranges, child bounds and identity before using them. Check page integrity
lazily on consumption. A missing optional layout permits an exact scan.
Malformed selected state, invalid references, failed I/O or an unreadable
required layout fail the operation. A corrupt page cannot prove absence.

Each independently skippable page is its own Vortex segment. Pack adjacent
blocks of the same stream into pages targeting 128 KiB. Dictionary pages
and history payloads have smaller targets below and in the history chapter.
Use native packing without a second compression wrapper on posting pages.
Coalesce adjacent requested ranges through the existing reader. Apply the
[fork read boundaries](vortex-fork.md#two-paths-that-determine-whether-the-split-works)
at open and during range reads. Opening an ordinary child never requires
loading an index. In a selective phrase
probe, grow only the common list and require evidence that untouched
segments were never requested. An opened stream counter cannot prove this.

### Positional text

Use zero-based final row ordinals for scalar documents and region-local
distinct text IDs for parts. Read occurrence membership separately.
Start with 65,536 rows per region, 8,192 per selection granule and
128 documents per posting block. Earlier region closure follows the grant.
These are writer targets. Persist counts and restart metadata so readers
never assume the target was reached.

| Stream | Construction and access |
|---|---|
| Dictionary | Sort normalized UTF-8 bytes. Front-code within 16 KiB target pages with a full restart every 16 keys. Sparse first-key fences support binary seek and forward range walks. Record df, total occurrences and independent stream offsets. Inline singleton document ID and implicit unit frequency where possible. |
| IDs | Store first and last IDs, count and cumulative ordinal per block. Restart with an absolute ID, then bit-pack gaps minus one. Compare encoded sizes including headers and tails with a local bitmap and choose the smaller, gaps on ties. Rank set bits to recover frequency ordinals. |
| Frequencies and lengths | Pack tf minus one separately, omit all-unit blocks. Store exact length per document with independent validity so null differs from zero. Persist region token and nonempty counts, block max tf and minimum positive length for conservative score bounds. |
| Positions | Separate restart offsets per posting block and long document chunk. Store first absolute token position and packed gaps per document. Bound chunks to 8,192 positions. Stream across chunk boundaries without resetting phrase state. No original snippet or byte offset per posting. |
| Occurrences | Use endpoint intervals with prefix nodes. Use direct row and ordinal references for flat, canonical or unshared values. Bind eligibility before exposing a match. |

Build incrementally in final order. Intern a key into a bounded region
dictionary, combine repeated positions within the current document and
append to that term's block. Seal full blocks, sort distinct keys only,
emit fences and relocate buffered references at close. Use bounded sorted
runs and interruptible merges for the dictionary. Never sort one entry per
token across the field or materialize all matches to start a cursor.
Validate both sparse and dense representations against exact results.

### Exact keys

Use the same fence, block and selection machinery without analysis, scores
or positions. Sort full binary or UTF-8 keys bytewise. Verify the complete
key on lookup. Skip absent values. A repeated child contributes its owning
row once per key while canonical arrays preserve duplicates and order.
A scalar owner index and a repeated incoming-target index are different
bindings. Dictionary equality on low-cardinality dimensions needs neither
index. Keep existing min/max and Bloom filters as safe negative checks.

## Write transaction

1. Use [BifrostVortexWriter](../../../crates/vala/bifrost-storage/src/vortex/mod.rs)
   for a direct Scribe claim, each final sorted bulk part and Forge output.
   Finish ordering and survivor selection first. Preserve existing partition
   and service/time order. Never assume adjacent files are disjoint.
2. Reserve mandatory data and finalization first. Allocate optional work
   from the existing finite writer grant. Account for capacity, sort scratch,
   page buffers, offsets, dictionaries, residuals and simultaneous input
   and output before growth. Build history regions before assigning part
   IDs to text. Decline sharing for insufficient reuse or excessive overhead.
   Release construction state as each region seals.
3. Keep compressed, relocatable optional index pages charged until the
   entire field and its directory are validated. If they cannot fit,
   discard that field's optional state **before** emitting any of its
   bytes. Continue writing ordinary values and other admitted fields.
   A closed history region remains decodable independently of postings.
   No unbounded staging, extra object, uncharged second pass or new spill.
4. Emit accepted children once through the native sink. Seal, validate and
   publish through the existing immutable object and Iceberg path. Mandatory
   reservation refusal or physical write failure fails the write. Never
   reinterpret an I/O error as lack of optional capacity. Keep one object
   per direct claim and the existing bulk part boundaries.

A high-cardinality field can exhaust the grant even with bounded regions.
Expose the uncovered bytes and scan exactly. Such an output fails full
coverage qualification and cannot close a reindex job. Do not hide this
tradeoff by silently splitting a claim, increasing admission or lowering
the comparison workload.
