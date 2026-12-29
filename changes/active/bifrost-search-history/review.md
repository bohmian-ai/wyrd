# Bifrost search history review

## Revision 2 · Task readiness

**READY.** The independent reviewer found no open findings against
[approved revision 2](spec.md). [TASK-002](tasks/TASK-002-representation.md)
depends on [TASK-001](tasks/TASK-001-bounded-sharing.md) landing and being
verified on `main`.

The initial `REVISE_TASKS` finding concerned REQ-004. Exact replay could
pass while a retained input slice kept a second complete copy alive.
The reviewer confirmed that TASK-001 now checks residuals and backing
allocations on the existing mixed row, including whether unrelated fields
are stored once. No new fixture or test lane was needed.

Reviewed the working packet on `c93611c652e30a07acc508cb790f3f3e80443ea2`.
SHA-256 prefixes were `0458483e5cac` for the spec, `f7eaedbbebdb` for
the design, `a56b8c303ce7` for revised TASK-001 and `7feba787fc30` for
TASK-002. This review covered the plan only. Implementation, test results
and production storage acceptance remain open.

## TASK-001 · Round 1

**FIX_REQUIRED.** Independent review of `c93611c65..b663d9d79` (tested code
`89d578513`) returned seven blocking findings against approved revision 2:

1. **REQ-002 (`native.rs`):** Native validation accepts out-of-domain numerics
   (Decimal4, Decimal8, out-of-domain Decimal16, non-finite floats) and
   overlapping object field ranges that fit the aggregate room counter.
2. **REQ-006 (`mod.rs`, `replay.rs`):** Replay reconciles its reservation to
   retained output before dropping `decoder` and `scratch` and before Arrow
   output construction.
3. **REQ-006 (`build.rs`, `region.rs`, `native.rs`, `mod.rs`, `budget.rs`):**
   Caller-sized traversals (absent/null binding admission loops, residual hole
   and class linear lookups, oversized `meter.entries(...)`, and post-check
   scope cloning / Arrow output construction) bypass the 64 KiB / 8,192 entry
   interruption bound.
4. **REQ-005 (`frames.rs`, `replay.rs`):** `DecodedFrames::want` does not verify
   that a span's starting offset lies within its starting frame before reading
   across consecutive frames.
5. **REQ-007, REQ-008 (`build.rs`, `tests.rs`):** The savings comparison omits
   retained segment scope allocations (`table` and `access_boundary`) that are
   included in the retained-cost definition.
6. **REQ-002–005, REQ-007 (`tests.rs`):** Existing assertions leave five
   required seams unproved (sliced Arrow input retention, non-frame retained
   input allocations on the two-path row, class frame separation + native-vs-JSON
   identical bytes, unselected sibling assembly inside a shared frame, and
   decoding/comparing the 64 KiB ordinary control on the 16-row fixture).
7. **Repository merge rule (`tests.rs`):** Missing rustdoc (`# Errors`,
   `# Panics`) on new test helpers and tests.

Returned to the writer for focused repair and independent re-review.

## TASK-001 · Round 2

**FIX_REQUIRED.** Independent review of `ba062e237..36ba815ac` (tested code
`67bdbbc0b`) closed Round-1 findings 1, 2, 5, 6 and 7. Two blocking items
remain:

1. **B1 — REQ-006 interruption bounds (`replay.rs`, `mod.rs`, `region.rs`, `frames.rs`, `build.rs`):**
   - Arrow offset validation on >8,192 selected rows runs unchunked between
     cancellation checks (`replay.rs:103–121`, `mod.rs:330–335`).
   - Dense JSON supplied-part envelope loop (`region.rs:374–382`) can traverse
     >8,192 parts before reaching the byte threshold.
   - `frames.rs:177–187` performs an unmetered `Box::from` copy of compressed
     output (which can exceed 64 KiB on poorly compressible frames).
   - `HistoryBuilder::new` (`build.rs:28–36`) runs quadratic unmetered
     duplicate-binding checks before the token-bearing `build` call.
2. **B2 — REQ-005 / REQ-006 oversized selected frame length (`frames.rs:305–308, 436–448`, `budget.rs:306–308`):**
   - A damaged `raw_len` > 65,536 reaches `Meter::bytes`'s `debug_assert!`
     (panicking in debug builds) or sizes an oversized buffer instead of
     returning `HistoryError::Corrupt`.

Returned to the writer for focused repair of B1 and B2 and independent
re-review.

## TASK-001 · Round 3

**FIX_REQUIRED.** Independent review of `38d5252c4..c89a9212d` (tested code
`607e811cb`) closed B2 and all four prior B1 sites. Two sibling REQ-006
interruption paths remain:

1. **B1a (`json.rs:87–93, 245–266`):** Reporting threshold drift on multi-byte
   escapes (`\u0061`) lets an escaped string cross 64 KiB without checking
   cancellation.
2. **B1b (`frames.rs:308–317`):** `FrameDecoder::decode` meters `raw_len` once
   before both zero-initializing via `resize` and decompressing, allowing two
   64 KiB passes between cancellation checks.

Returned to the writer for focused repair of B1a and B1b and independent
re-review.

## TASK-001 · Round 4

**FIX_REQUIRED.** Independent review of `62619e59e..5ec4b45f0` (tested code
`38b2da837`) closed B1b and the `native.rs` sibling fix. Only B1a remains:

- **B1a (`json.rs:88–94, 253–263`, `budget.rs:306–312`):** Escape lookahead
  plus un-peeked 4-byte `\uXXXX` advancement can allow 65,540 bytes between
  consecutive cancellation checks (4 bytes over REQ-006's 65,536-byte bound;
  reproducer: 131,063 ASCII `a` + `\u0061` + 20 `a`).

Returned to the writer for focused repair of B1a and independent re-review.

## TASK-001 · Round 5

**PASS.** Independent review of `c93611c65..f836c9f5f` (repair range
`f15b53ccc..f836c9f5f`, tested code `c8edfe22a`) closed B1a with no new
blocking findings. All REQ-001–REQ-008 obligations scoped to TASK-001 have
credible evidence (37 passing Variant tests including 21 new scoped inline
tests, Clippy, format, dependency, tenant-isolation, file-lines and diff
hygiene checks; 16-row fixture retains 51,278 bytes flat shared vs 295,756
bytes for the 64 KiB ordinary control). Ready for PR publication and
maintainer merge.

Landed on `main` via PR #335 (`47e4696b6`, verified byte-identical to reviewed
`0c35520aa`). TASK-001 is `complete`; TASK-002 is `ready`.

## TASK-002 · Round 1

**FIX_REQUIRED.** Independent review of `47e4696b6..3f49970e6` (tested code
`d6a5d98e4`, flat measurement `ee3d76a69`) passed all prefix identity,
isolation, rollback, iterative traversal, corruption rejection, interruption
bound, rustdoc, and selection-rule checks. Two REQ-007 measurement defects
remain:

1. **B1 (`tests.rs:1683,1702–1709,1726–1730`):** The 16-row comparison builds
   directly from `&values` without releasing a `tracked` input copy and
   proving its backing is dropped before accounting and cold replay.
2. **B2 (`replay.rs:240–246,318–336,563–576,605–611,624–650`, `tests.rs:1745–1748`):**
   `references_visited()` counts only reconstruction visits and omits
   frame-discovery visits (including the first parent-chain walk).

Returned to the writer for focused repair of B1 and B2 and independent
re-review.

## TASK-002 · Round 2

**PASS.** Independent review of `47e4696b6..f8015829e` (repair range
`08584565e..f8015829e`, tested code `4d49ccff5`) closed B1 and B2 with no new
blocking findings. Prefix representation is selected under REQ-007 (50,990 B
native / 51,011 B JSON vs 51,278 B / 51,907 B flat and 295,756 B / 295,644 B
ordinary 64 KiB control; both-pass replay references 544/816 native and
848/1,120 JSON; 38 passing Variant tests, Clippy, format, dependency,
tenant-isolation, file-lines and diff hygiene checks). Ready for PR
publication and maintainer merge.
