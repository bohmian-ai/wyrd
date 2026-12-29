# Bifrost search history

**Completed** on 2026-12-29 for `SPEC-bifrost-search-history` revision 2 at
`main` `334132db5` (PRs
[#335](https://github.com/bohmian-ai/wyrd/pull/335)–[#336](https://github.com/bohmian-ai/wyrd/pull/336)).
Both implementation slices (`TASK-001` and `TASK-002`) passed independent
read-only Codex `gpt-6.3-astra` medium review across `REQ-001`–`REQ-008` and
matched their exact landed trees on `origin/main` (`334132db5`) during
`$wyrd-change-review`. The maintainer directed retiring the packet into this
historical record while noting a pre-existing unrelated CI failure on `main`
(see [Acceptance evidence](#acceptance-evidence)).

`bifrost-storage` now owns a bounded in-memory Variant sequence-sharing
component that deduplicates repeated ordered elements and common prefixes
across declared native Variant arrays and embedded JSON-array strings, while
reopening any selected row exactly after the input and builder are dropped.
No production table writer, reader, persisted Vortex layout, migration, or
public API activates it in this change.

## Decisions and lasting constraints

- **One storage owner and narrow exports (REQ-001).**
  Private implementation lives under
  [`crates/vala/bifrost-storage/src/vortex/variant/history/`](../../../crates/vala/bifrost-storage/src/vortex/variant/history/mod.rs),
  exposed through ten narrow `History*` types re-exported from the
  [`bifrost-storage` crate root](../../../crates/vala/bifrost-storage/src/lib.rs).
  The only manifest addition is workspace `zstd`. No new crate, Vortex fork
  change, catalog lookup, process-wide state, search/execution dependency, or
  production wiring was introduced. Callers explicitly declare bindings by
  field ID, literal object key path (empty path for root, single literal key
  for dotted OTel names), and encoding (`Native` vs `JsonText`); undeclared
  paths and scalar text resembling JSON under a native binding stay ordinary.
- **Exact logical replay and Variant validation (REQ-002).**
  Selected rows replay byte-identically for embedded JSON strings (preserving
  escapes, whitespace, separators, key order, and number spelling) and
  directly by Variant type, value, nesting, outer validity, and rebuilt
  dictionary metadata for native values. Unbound fields share one residual
  per row with no second retained copy of shared values. Malformed JSON and
  unsupported shapes fall back to ordinary storage; invalid Variant storage
  (including out-of-domain decimals, non-finite floats, and overlapping
  object field ranges) fails with `HistoryError::InvalidVariant` before
  committing.
- **Physical isolation and tool evidence (REQ-003).**
  Each builder fixes one tenant, table, output, and access boundary with no
  cross-builder sharing. Within a region, references are isolated by field,
  literal path, representation, security class, and ordered part boundaries.
  Unclassified bytes default to restricted and never enter ordinary text
  frames. Identical bytes across incompatible part splits, classes, paths, or
  encodings cannot merge.
- **Prefix sharing selected over flat references (REQ-004, REQ-007).**
  Four-way measurement on the frozen 16-row growing fixture (each call
  appending one distinct 4 KiB varied element, Zstd level 3, 64 KiB target
  frames) selected **prefix sharing** as the single shared representation
  (no dual production format or second public selection API):

  | Representation | Native (bytes) | JSON text (bytes) |
  |---|---:|---:|
  | Ordinary, 64 KiB frames | 295,756 | 295,644 |
  | Whole-segment Zstd (diagnostic) | 50,871 | 50,916 |
  | Flat references (`ee3d76a69`) | 51,278 | 51,907 |
  | **Prefixes (selected, `4d49ccff5`)** | **50,990** | **51,011** |

  Prefixes qualify under `REQ-007` on retained bytes: strictly below the 64 KiB
  equal-granularity ordinary control (~5.8x smaller) and smaller than flat
  references (-288 B native, -896 B JSON) with lower peak scratch
  (1,552,396 B native / 1,544,780 B JSON vs 1,552,844 B / 1,546,252 B flat).
  Cold replay decodes identical uncompressed bytes (1,014,891 B individual /
  67,296 B batch native; 1,015,180 B / 67,315 B JSON) while visiting more
  references across frame discovery and reconstruction (816 vs 544 native;
  1,120 vs 848 JSON). Prefix savings grow with call count on growing,
  unchanged-prefix histories; non-prefix workloads remain protected by
  `REQ-008` ordinary fallback.
- **Selective decoding and corruption refusal (REQ-005).**
  Payloads pack into independent 64 KiB Zstd frames with large tool-result
  and restricted parts isolated. Replay discovers required frames once per
  batch, skips unreferenced frames, never assembles unselected siblings, walks
  parent chains iteratively over charged scratch, and enforces strictly
  decreasing parent IDs plus frame-start/length invariants so out-of-range
  references, oversized frame lengths, truncated frames, and cycles return
  `HistoryError::Corrupt` without partial output.
- **Fixed capacity, cancellation, and deterministic fallback (REQ-006, REQ-008).**
  Canonical output is reserved first under the caller's existing memory
  reservation. Temporary scratch and Arrow output construction stay charged
  until released; replay returns consecutive bounded Arrow arrays (at most
  4,096 rows per array over shared buffers, zero `unsafe`) so cancellation is
  enforced within 64 KiB of variable-width work or 8,192 fixed-width entries
  everywhere, including exact per-byte JSON scanning and separate frame
  zero-init/decompression metering. Rollover undoes the tentative row, closes
  prior rows, and retries once in declaration order. Sharing activates only
  when full retained cost (including segment scope allocations counted once)
  is strictly below the ordinary compressed cost (`<`, not `<=`).
- **Out of scope / deferred.**
  Persisted Vortex layout, Scribe/bulk/Forge writer and reader activation,
  gateway/trace managed declarations, authorized SQL predicates, Forge
  rewrites, whole-file savings, and production latency qualification remain
  gated on the first production storage integration milestone.

## Landed work

| Work | PR | `main` commit |
|---|---|---|
| `TASK-001` — Bounded in-memory Variant sequence sharing, flat baseline, isolation, selective decoding, capacity/cancellation bounds, ordinary fallback | [#335](https://github.com/bohmian-ai/wyrd/pull/335) | `47e4696b6` |
| `TASK-002` — Four-way 16-row comparison, prefix-node encoding replacing flat references, iterative parent traversal and cycle rejection | [#336](https://github.com/bohmian-ai/wyrd/pull/336) | `334132db5` |

## Acceptance evidence

- **Independent reviews:** `TASK-001` passed Codex `gpt-6.3-astra` medium
  Round-5 review (`c8edfe22a`, PR #335), and `TASK-002` passed Round-2 review
  (`4d49ccff5`, PR #336). Independent `$wyrd-change-review` on `origin/main`
  (`334132db5`) confirmed exact tree parity for both squash merges and passed
  `REQ-001`–`REQ-008` on integrated source review with zero defects.
- **Verified local checks on `4d49ccff5` (`334132db5` code tree):**
  - `mise run dev:test -- bifrost-storage 'test(/^vortex::variant::/)'`: 38
    passed (22 scoped inline history tests covering declared shapes, tracked
    input-buffer release, residual backing inspection, tool loop isolation,
    collision verification, branching selective frame reads, corruption/cycle
    rejection, 20,001-element iterative walk, reservation lifetimes,
    cancellation boundaries, and the 16-row four-way comparison + negative
    fallback controls).
  - `mise exec -- cargo clippy --locked -p bifrost-storage --lib --tests -- -D warnings`,
    `mise run fmt:check`, `mise run check:deps`, `mise run check:tenant-isolation`,
    `mise run lint:bifrost:file-lines`, and `git diff --check`: all passed.
- **Known CI status recorded at retirement:** On PR #336
  ([run 52448704286](https://github.com/bohmian-ai/wyrd/actions/runs/52448704286/job/162249430182)),
  `ci (verify:bifrost)` stopped during `check` on a pre-existing unrelated
  failure on `main` (`lint:workspace:governance`: missing
  `[lints] workspace = true` in `examples/quickstarts/rust/Cargo.toml` at base
  `c93611c65`) before running `test:bifrost`. The maintainer directed packet
  retirement under this pre-existing CI failure.

## Authorities

- [Bifrost storage format and Variant](../../../architecture/bifrost-design.md#storage-format-and-variant)
- [Bifrost resource and failure invariants](../../../architecture/bifrost-design.md#resource-and-failure-invariants)
- [Tenant and data isolation](../../../architecture/wyrd-security-posture.md#tenant-and-data-isolation)
- [Principal model and nonblocking capture](../../../architecture/wyrd-design.md#principal-model)
- [Bifrost search initiative design](../../initiatives/bifrost-search/design.md)
- [Bifrost search roadmap](../../initiatives/bifrost-search/roadmap.md)
