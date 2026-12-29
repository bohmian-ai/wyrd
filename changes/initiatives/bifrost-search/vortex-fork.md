# The Wyrd Vortex fork

[Initiative](design.md) · [Bifrost crates](crates.md) · [Stored layouts](storage.md) · [Reader readiness](operations.md)

**Use the existing Vortex crates for the first release.** We own the
fork and can change its internals. Give the fork responsibility for
reading fewer bytes, bounding decompression memory and preserving reusable
column encodings. Keep the meaning of a word, a message and an authorized
match in Bifrost. This lets a codec change benefit every table while a
ranking change leaves Vortex and the writers alone.

## What already exists

Every crate in the diagram exists on both revisions. The proposal adds
**zero crates**. `encodings/*` is a directory of 15 individual encoding
crates on both revisions. The diagram shows a subset of them.

| Status | What it includes |
|---|---|
| In Wyrd's pin `ca4c38922` and the inspected fork branch | All the crates below, the dictionary reader, writer and front coding, flat segment reads and writes, and Zstd decoding. |
| In the fork branch `wyrd-vortex` at `173978585` only, relative to the pin | Dictionary index and verbatim length modules, block compression and integer preprocessing in `flat/zstd_wrapper.rs` and `flat/intpre.rs`, optional segment isolation and governed decode. These are available for integration review. Wyrd does not consume this branch tip. |
| Proposed inside the fork | Separate costing and code remapping from the dictionary writer. Divide the two flat codec files into smaller private modules. Extend read coalescing only if the accepted OLAP base needs it. |
| Proposed in Wyrd | Implement the text, key and shared-history layouts in `bifrost-storage`. Connect selective reads and memory grants to the integrated fork. |

GitHub recorded the last push to the inspected `bohmian-ai/vortex`
branch `wyrd-vortex` on December 24, 2026 at 2:08 p.m. EST.
The [revision comparison](#build-and-integration-decisions) explains why
the branch tip and Wyrd's pin must be reconciled.

## Existing dependency structure

These are selected direct normal dependencies in Wyrd's locked Oracle
build. An arrow means “imports”. The lower layers can operate without
DataFusion. In particular, the layout crate already imports the scan
crate. A scan operator that imports a concrete layout would create a cycle.

```mermaid
flowchart TD
  df["vortex-datafusion"] --> api["vortex"]
  api --> file["vortex-file"]
  api --> variant["vortex-parquet-variant"]
  file --> layout["vortex-layout"]
  file --> scan["vortex-scan"]
  layout --> scan
  layout --> blocks["vortex-btrblocks"]
  layout --> io["vortex-io"]
  scan --> io
  scan --> mask["vortex-mask"]
  blocks --> compress["vortex-compressor"]
  blocks --> enc["vortex-onpair / vortex-fastlanes / vortex-zstd"]
  enc --> array["vortex-array"]
  compress --> array
  variant --> array
  io --> array
  array --> mask
  mask --> buf["vortex-buffer"]
```

| Responsibility | Fork owner and boundary |
|---|---|
| Values and compression | `vortex-array` owns logical types and base arrays. Put independently decodable array encodings under `encodings/*`. Keep generic compression machinery in `vortex-compressor` and sampled scheme selection in `vortex-btrblocks`. |
| Layout composition | `vortex-layout` owns `layouts/table.rs`, structural readers and writers, segment identity and ordered emission through `segments/sink.rs`. A concrete layout supplies its plan to the scan interfaces. |
| Object access | `vortex-file` translates footer references into ranges. `vortex-io` schedules reads, respects range boundaries and coalesces eligible requests. It never interprets field IDs or index kinds. |
| Execution | `vortex-scan` owns generic planning and scheduling of scan work. `vortex-mask` represents selections. Keep expression machinery in `vortex-expr` and reusable scalar functions in `vortex-functions`. Keep retained cursors and DataFusion conversion in `vortex-datafusion`. |
| Registration | `vortex-session` and `vortex-edition` provide registries and component versioning. `vortex` is the public facade. Bifrost registers the Wyrd edition, verifies seals and decides when writes can start. |

No fork dependency on Wyrd crates, product-specific Cargo feature,
duplicate public facade or new top-level search package. Keep schemas and
generated bindings with the type owner. Use private modules and the
existing public entry points when reorganizing code. A module move cannot
change a layout ID, serialized bytes, version checks or which readers can
open a file.

## Proposed module changes inside existing crates

Use this structure when touching the relevant owners. The branch already
contains the dictionary and flat codecs. Extract the private cost, remap,
framing and transform modules as part of work on those codecs. Avoid a
repository-wide file move.

```text
vortex-layout/src/layouts/
  table.rs                  structural dispatch and override validation
  dict/
    writer.rs, reader.rs    stream lifecycle, child composition and reads
    cost.rs, remap.rs       slice pricing, sorting and code remapping
    front_code.rs           sorted value restarts
    indexed.rs, index_codec.rs, verbatim.rs
                            dictionary and raw-value length layouts
  flat/
    writer.rs, reader.rs    array serialization and segment access
    zstd_wrapper/           WZB framing, block ranges and reconstruction
    intpre/                 integer transforms, trials and bounded scratch
```

Split the dictionary writer at the existing cost calculations and fused
sort/remap operation. Keep a single pass over the values and one owner of
the scratch buffers. In `flat` keep array handles and cache integration at
the boundary. Internal transforms operate on borrowed bytes and caller
scratch. Keep the block table parser shared by range and whole-segment
reads. WZB wraps serialized segments. It belongs with the flat layout
even though `encodings/zstd` also uses Zstd for arrays.

The fork branch's `wyrd.dict.v2` length index and front-coded values
support reading ordinary columns. They carry no term positions. A sorted
string prefix cannot recover a call's ordered history. Keep the
[three search layouts](storage.md#single-object-three-optional-layouts)
in `bifrost-storage`, including their directories and integrity rules.
The generic sequence codec stays with Variant in Bifrost. A missing
general physical primitive is the only reason to extend the fork for
history. Keep provider interpretation and table selection in Wyrd.
Reuse ordinary compression for eligible data children. Posting pages
already have their own packing. Do not wrap them again.

Two existing prototypes have different contracts. `vortex-index` describes
standalone index files. `vortex-layout/src/layouts/indexed` wraps a data
child with optional locating indexes and can skip unknown kinds. Neither
provides this design's positional streams, required history reconstruction
or coverage contract. Use the existing layout and segment interfaces
directly. Do not create a second registry or publisher.

## Two paths that determine whether the split works

**A covered phrase count.** Bifrost resolves the field and requests the
dictionary, intersecting IDs and necessary positions. A cold file open
must avoid reading a neighboring body or optional payload just because
it sits next to the footer. Bound the initial tail read to the end marker,
load required seal metadata and defer unrelated optional metadata.
The fork branch exposes `with_isolated_segments` for segments that must
be read alone. Identify them from the footer without fetching their
contents. Keep adjacent requested ranges eligible for merging where
the layout allows it. The branch reads an isolated segment individually,
so blanket isolation of every posting would force one read per page.

For streams that need both selective reads and batching, merge only
touching requested ranges within the stream. Never bridge an unrequested
page or widen a read into another stream. If the integrated reader cannot
express this, extend the existing `vortex-io` coalescer with that rule
and pass the range boundaries through `vortex-file`. Prove the rule with
ordinary neighboring ranges. Apply the same open policy to
[direct scans](../../../crates/vala/bifrost-execution/src/vortex_scan.rs)
and the DataFusion opener. Check physical byte ranges on a cold object
including footer reads. A counter of decoded bodies misses overfetch.

**A waterfall followed by one span.** Read dimension and trace-key
segments first. Only the selected detail needs history nodes, residuals
and referenced parts. Bifrost chooses those segments and reconstructs
the captured value. Vortex decodes the requested blocks. For any WZB2
child, charge the output and the integer decoder's temporary allocations
before allocation. The [current cache adapter](../../../crates/vala/bifrost-execution/src/vortex_scan/segments.rs)
calls `zstd_unwrap_segment`. The branch's convenience path supplies
no scratch admission and no cancellation check. If adopting WZB2, use
`zstd_unwrap_segment_governed` with the attempt's reservation and
cancellation callbacks on cache fill and uncached decode. Release scratch
on every exit. A cache hit keeps its existing owner. Verify denial before
growth and cancellation between blocks without publishing a partial value.

## Build and integration decisions

At Wyrd `024900da9`, Oracle resolves 38 packages from the Vortex fork.
Count distinct other fork packages reachable through reverse normal edges
in the output of `mise exec -- cargo tree --locked --offline -p bifrost-oracle --edges normal`.

| Edited package | Other fork packages downstream |
|---|---:|
| `vortex-buffer` | 31 |
| `vortex-array` | 28 |
| `vortex-scan` | 8 |
| `vortex-btrblocks` | 4 |
| `vortex-layout` | 3 |
| `vortex-file` | 2 |
| `vortex-datafusion` | 0 |

These counts exclude Wyrd callers. They describe dependencies, not compile
times. Moving a private parser into another module improves reviewability
without changing Cargo's compilation unit. Extracting a byte codec today
would leave `vortex-layout` and its consumers downstream and add an API.
Revisit a separate byte codec crate if another owner needs those transforms
without depending on layouts, or measured edit times justify the boundary.
Compare the fork's private edit loop separately from updating Wyrd's Git
pin. Keep the same targets, features and release link in each comparison.

The [workspace pin](../../../Cargo.toml) is `ca4c389223eb0ae7ec461559721854708b900b9f`.
The inspected `bohmian-ai/vortex` branch `wyrd-vortex` was
`1739785854799f07c22cc2dfa426be68b6c5ef5f`. The histories diverge by
three commits unique to the pin and 31 unique to the branch. No Cargo
manifest differs between these snapshots. The branch capabilities above
are integration candidates. The pin has its own nullable-struct child
statistics correction. Preserve that behavior when reconciling revisions.

Start supplied-buffer work on the pin. At the [functional handoff](roadmap.md#functional-handoff--open)
check the merged OLAP source for equivalent behavior. Carry only missing
mechanisms into the accepted fork baseline. Keep one Arrow and DataFusion
dependency family. Follow the [pin and peer update](crates.md#where-the-fork-stops)
and verify all readers on the integrated build. No new fork crate or
branch switch is a prerequisite for the first search change.
