# Follow-up after TASK-002: Vortex Forge compaction

Status: deferred by the maintainer until TASK-002 is complete. Not part of this
change's approved scope (spec.md:70-76, TASK-001:51-52).

## Why it is needed

In arm B the compaction core (iceberg-compaction `f06b5efd`) still reads and
writes only Parquet. 31 `forge::*` managed-rewrite tests fail on Vortex
objects. Without Vortex compaction, Forge would either fail on Vortex tables
or turn them back into Parquet, as described in PostHog/hoglake#328.

## Upstream state (2026-11-30)

- No issue or PR for Vortex in nimtable/iceberg-compaction.
- apache/iceberg-rust#2835 (spiraldb) is open with no reviews, pinned to
  Vortex 0.93. It adds an `ArrowReader` `DataFileFormat::Vortex` arm,
  Vortex delete-file loading (not Puffin DVs) and a `VortexWriterBuilder`
  implementing `FileWriterBuilder`. Its writer writes generic Vortex, without
  the Bifrost seal, Variant layouts or Bloom layouts. A maintainer wants to
  hold it until the File Format API lands.
- apache/iceberg-rust#2384 (File Format API RFC) is open and still being
  revised. Its code PRs #2479-#2482 were closed as stale without merging.
  Parquet has not been moved behind it. Vortex is planned as a later plugin.
  The Java counterpart is apache/iceberg#15915.

## Proposed approach (follows upstream; does not implement the RFC)

1. **Reads:** port #2835's Vortex reader arm into our iceberg-rust fork, on
   Vortex 0.95. The compaction core's existing `ArrowReaderBuilder` call
   (`iceberg_file_task_scan.rs:469`) then reads Vortex data files with no
   read seam in the compaction fork. Compaction reads through Iceberg's
   reader without a Wyrd tenant check, as it does on Parquet at C.
2. **Writes:** the compaction fork accepts a caller-supplied
   `FileWriterBuilder` instead of hard-wiring `VariantParquetWriterBuilder`
   with `DataFileFormat::Parquet` (`executor/datafusion/mod.rs:501-513`). The
   fork stays free of Vortex.
3. **Wyrd:** a `FileWriterBuilder` around `BifrostVortexWriter`, which
   already covers the seal, Variant layouts and Bloom layouts, with
   `DataFile`s from `evidence::iceberg_data_file`. Wire it at
   `forge/managed/policy.rs:368` and move the `rewrite_support.rs`
   output-format assertions to Vortex.
4. **Proof:** the 31 failing `forge::*` selectors (managed_rewrite,
   publication, orphan_cleanup, production_routes, compaction_admission).
5. **Migration:** when the File Format API merges, register the reader arm
   and the writer as that API's Vortex format. The seams carry over
   unchanged (`FormatWriter::close` returns `DataFileBuilder`s).

Risks:
- Rolling file sizes follow `BifrostVortexWriter::memory_size()`, not
  Parquet's estimate.
- `standard_variant_layouts_round_trip_per_file` must hold.
- Carrying the port of #2835 until upstream merges it.

Needs a spec revision approved by the maintainer before work starts.

## Interim: benchmark exclusion (TASK-002)

Forge compaction is on by default: SmallFiles, a 1 h interval from a table's
first promotion notice, with at least one pending commit
(`forge/settings.rs:141-152`, `forge/leader.rs:136-161`). The L1 setup does
not touch Forge settings, so a long reads run could compact at C and fail
without notice at B. The maintainer decided that the L1 read benchmark setup
sets `wyrd.forge.enable-compaction=false` on its tables equally in every arm
during the comparisons (design/notes.md:187-190).
