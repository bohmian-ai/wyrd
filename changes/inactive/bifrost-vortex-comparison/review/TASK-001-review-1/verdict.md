# TASK-001 Review Verdict

- **Verdict:** `FIX_REQUIRED`
- **Task:** `TASK-001` (`changes/active/bifrost-vortex-comparison/tasks/TASK-001-implement-vortex-path.md`)
- **Spec:** `SPEC-bifrost-vortex-comparison` revision 8 (`changes/active/bifrost-vortex-comparison/spec.md`)
- **Remediation task:** `changes/active/bifrost-vortex-comparison/review/TASK-001-review-1/TASK-001-R1-capacity-harness-promotion-proof.md`

## Immutable subject identities

- **Wyrd repository:** `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-vortex` (branch `wyrd-vortex`)
- **Arm A (baseline):** `66269308abd8ec9c8e0366aec9fda08c0753ff62` (`Cargo.lock` sha256 `cc502db7cd6f0feaab38cd1bc7d8de50cbcbec7be947333b58ea48635f80c091`)
- **Arm C (base):** `8875e825806d44fc8907b3626cc4abb2957aaca3` (`Cargo.lock` sha256 `d096f959f2ef986fab1a7b5ec207f8f87609a72fd3b3469d2a5d17efcb38f139`)
- **Arm B (candidate code):** `f800bd481fb4dfb98415f8a7d8442becd4fdf08c` (`Cargo.lock` sha256 `3ab13587230aea0addf83e23a0f5508c79fda0bf01877b44aebc852c190688d7`)
- **Evidence commit:** `4acb12a853d8279e37305d5121a16e5c5d8d6c02` (`changes/` only)
- **Vortex fork:** `/home/thorrester/Documents/GitHub/vortex`, `7c61ab62bd0e..5c66fada0bde5d9779fa8b954cc0ac4da4e3e7b4` (77 commits over upstream 0.95.0)
- **Iceberg fork:** `/home/thorrester/Documents/GitHub/iceberg-rust`, `d1293e413e659823178ed5105c5f272165a838d8..9850dfd7161fb7f654ad6ef02625142775ad5189` (1 commit)
- **Compaction fork:** `f06b5efd0c9ba6e066eee134db5a2c1eb9b4e196` (pin update only)

## Authority references

- `AGENTS.md`, `agent_docs/maintainer-style.md`
- `architecture/bifrost-design.md#persisted-format-experiment-authorization`
- `changes/active/bifrost-vortex-comparison/spec.md` (revision 8, approved)
- `changes/active/bifrost-vortex-comparison/tasks/TASK-001-implement-vortex-path.md`
- `changes/active/bifrost-vortex-comparison/tasks/TASK-002-measure-and-report.md`
- `changes/active/bifrost-vortex-comparison/STATE.md` (binding maintainer decisions, items 1-92)
- `changes/active/bifrost-vortex-comparison/design/follow-up-vortex-compaction.md`

## Reviewer and boundary assignments

- Per explicit caller instruction ("Do not spawn subagents"), this review was executed directly by one independent reviewer covering primary behavior, Vortex/Iceberg fork boundaries, tenant/resource invariants, and finding validation in `task-review-behavior.md` and `findings-validation.md`.

## Reconciled coverage matrix

| Requirement | Scenario(s) | Implementation & evidence summary | Verdict |
|---|---|---|---|
| REQ-001 | 1 | Single interacting Arrow 60.2 / DataFusion 56 / Iceberg / Vortex 0.95 graph; immutable A/C/B SHAs & lockfiles; `check:deps` and `cargo tree -d` clean. | PASS |
| REQ-002 | 2 | Scribe staged/final Vortex encoding, merge, sampling, recovery, leases; zero added hot-path waits in `scribe/`; journeys `scribe` 67/67 (+1 skipped), `otlp` 21/21, `sdk` 39/39, `server` 65/65. | PASS |
| REQ-003 | 1, 3 | `VortexSeal` (C-parity fields per STATE 48-49), pre-decode tenant check and footer-cache-hit HEAD in `TenantVortexReaderFactory::validate_file`, field-ID adaptation, `RangeCache` segment caching; `check:tenant-isolation` and focused tests pass. | PASS |
| REQ-004 | 1 | `wyrd.variant.v1` and native `vortex.list` in `wyrd2026.11.0` over frozen `core2026.08.3`; selective sibling skip and full Variant reconstruction proven. | PASS |
| REQ-005 | 1, 3 | `wyrd.bloom.v1` (Parquet `Sbbf`, shared `BLOOM_FPP`, Parquet-order zone-map-first probing, Bloom-only split attribution, unreadable fallback per Rev 6, unknown edition/layout refusal). | PASS |
| REQ-006 | 1 | Shared DataFusion `VariantGetPath` in `WyrdVariantGet`; compound `Compare`/`Between`/`IN`/`AND`/`OR` typed Variant pruning with residual & lockstep ancestor-validity guards; 54-case parity test passes. | PASS |
| REQ-007 | 1, 2 | Parquet memory governance parity (Rev 5-7), `LanedVortexExecutor` lane inheritance, cancellation & one-lane progress proven (`oracle::telemetry::tests::*` 4/4 pass). | PASS |
| REQ-008 | 3 | Genuine `DataFileFormat::Vortex` promotion, absent split offsets, exact nested struct & Variant manifest metrics matching `parquet_to_data_file_builder` (list/map skipped per STATE 90), distributed `VortexPhysicalCodec` + `TenantWarehouseReads::bind`. Compaction (31 redux, 10 forge, 5 oracle) and `stage_graph` (`array_element`, 1 oracle) excluded by binding decisions. | PASS |
| REQ-009 (harness) | 3 | Published-read capacity setup lacks Iceberg promotion proof, uses `.vortex` extension-only discovery and Vortex-only readers (not format-neutral across A/C/B), and does not set `wyrd.forge.enable-compaction=false` on L1 read tables. | FAIL (`FIND-TASK-001-1`) |

## Validated blocking findings

- **`FIND-TASK-001-1`** (`MISSING`, High) — See `findings-validation.md` and `TASK-001-R1-capacity-harness-promotion-proof.md`.

## Behavioral verification vs TDD compliance

- **Behavioral verification:** `FIX_REQUIRED` due solely to `FIND-TASK-001-1` (REQ-009 capacity harness published-read setup). All core Bifrost Vortex storage, Scribe, Oracle, Forge promotion, distributed scan, and fork requirements (REQ-001 through REQ-008) passed independent source and execution verification.
- **TDD compliance:** `VIOLATED` (historical, preserved as recorded in `TASK-001` and `STATE.md` items 39-40: early scenario 1/2 production conversion preceded tests and temporarily weakened 13 C tests that were later restored; fixes from STATE 69 onward followed RED->GREEN). No production churn is required to repair historical TDD process violations.

## Independent commands executed during review

- `mise run fmt` — PASS
- `mise run lints` — PASS
- `mise run codegen:check` — PASS
- `mise run check:deps` — PASS
- `mise run check:tenant-isolation` — PASS
- `mise exec -- cargo tree -d -p vala-bifrost-redux` — no version splits in Arrow/Parquet/Variant/DataFusion/Iceberg/sqlparser/object_store/Vortex
- `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/^vortex::/) | test(/^oracle::vortex/) | test(/^oracle::telemetry::tests::vortex/) | test(/^oracle::telemetry::tests::cancelled_/) | test(/^oracle::telemetry::tests::one_lane/) | test(/^scribe::parquet_writer::tests::generation_encoding_preserves_sort_tenant_and_artifact_identity$/)'` — 44/44 PASS
- `mise exec -- cargo nextest run --locked -p wyrd-testing --bin capacity -E 'test(=query::tests::parquet_bytes_count_only_the_tables_own_objects)'` — 1/1 PASS

## Verification limits

- Single-reviewer execution (no subagents) per explicit caller instruction.
- Full Postgres-backed journey suites were verified from the recorded candidate logs (`/tmp/claude-1000/-home-thorrester-orca-workspaces-wyrd-sandtiger/7abff7f2-1120-4f52-9390-431f68f28d29/scratchpad/runs/`); `oracle 64/70` was run at `43eb604c2` and validly carried forward because subsequent commits (`f6e2b16fb`, `f800bd481`) modified only tests, `evidence::bloom_bytes`, and the capacity harness.
