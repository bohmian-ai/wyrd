# Verification runtime review

## Task readiness

**READY** for [revision 1](spec.md) and [all 13 proposed tasks](tasks/README.md).
Independent review of the changes against `f27459d36` closed all findings.
This covers planning only. Implementation, CI and merge approval remain separate.

Reviewed packet digest `23fd10ede829a9940216a1f3d30a0036e390c5659ea6bafb389ba72a41bbafbc`
using `sha256sum changes/active/verification-runtime/{spec.md,design/notes.md,tasks/*.md} | sha256sum`
from the repository root.

- [006](tasks/TASK-006-graph-walk.md) supplies the evaluator and trace
  source before [009](tasks/TASK-009-scoped-dispatch.md) moves the Agent
  tests. The adapter avoids a dependency back to lifecycle. The longest
  chain has seven tasks.
- [012](tasks/TASK-012-claim-operation.md#acceptance) separates lost
  acknowledgement after acceptance from a delayed write and restart.
  It requires real judgment counts and a waiting execution to expose
  early permit release before settlement.
- The [combined source checks](#combined-source-checks) cover preparation.
  Independent workflow review also confirmed the planning description
  and shared-resource scheduling guidance were corrected.

## Combined source checks

[Preparation](../../initiatives/verification-engine/design.md#integration-activation-and-release)
used merge `34f80d56c` (parents `6a024cf58` and `293fa6c8a`, resolved tree
`29237af0684091fbc52f4d4df206f520227acc99`). Checks passed on
`f27459d36` with the published Vortex pin `173978585`. Local changes
during verification were documentation and skill instructions only.

- `mise run check:deps` passed, including its locked graph checks and
  inline-source isolation case.
- `mise exec -- cargo tree --locked -p wyrd-server -p wyrd-capacity --features bench -e normal,build --prefix none --format '{p}|{f}'`
  resolved the benchmark package combination. The server, verification
  host and recorder enable `bench`. No `test-support` or `emulator` feature
  appeared. The driver alone reaches no server or Bifrost package.
  This checks feature resolution only. No benchmark build or run.
- `mise run dev:test -- bifrost-storage 'test(witness_serialized_file_refused_without_required_successor_edition) | test(verification_tables_match_their_approved_schemas)'`
  passed both cases. Registered verification tables match their physical
  schemas and layouts. The current Wyrd edition reads all rows and verifies
  the seal. Sessions missing the required edition reject the file.
  Source inspection confirmed [Scribe recovery](../../../crates/vala/bifrost-storage/src/vortex/mod.rs#L1342-L1345),
  [Forge reads](../../../crates/vala/bifrost-forge/src/forge/managed/vortex/reader.rs#L114),
  [Forge writes](../../../crates/vala/bifrost-forge/src/forge/managed/vortex/writer.rs#L85)
  and [Oracle scans](../../../crates/vala/bifrost-execution/src/vortex_scan.rs#L864)
  use the same [registered session](../../../crates/vala/bifrost-storage/src/vortex/mod.rs#L310-L331).

## Task reviews

### TASK-001 — Direct execution (`PASS`)

- **Base:** `verification-engine` (`3bf017a56b`) · **Reviewer:** Codex `gpt-6.3-astra` medium (read-only)
- **Covered:** REQ-001, REQ-002, REQ-007, REQ-010 (all 4 acceptance items).
- **Evidence:** `dev:test -- vala-verify 'test(/^engine::/)'` (4/4), focused `server_verification` journeys (`pg_direct_execution::*` 5/5 + `pg_verification_routes` direct refusal/deadline/ingress 5/5), `dev:lint -- vala-verify`, `dev:lint -- wyrd-server-verification`, `cargo check --locked -p wyrd-server-verification --tests`, `cargo fmt --all -- --check`. Diagnostic `VerificationControl::execute` future size = `5360` bytes (`dev:test`).
- **Hot-path waits (moved/added, all matched to sanctioned bases):**
  - PostgreSQL target resolution (`VerifierCardCache::resolve_direct`): existing sanctioned read-through lookup on cache miss, shared across concurrent callers (including failures) with zero warm SQL statements.
  - PostgreSQL ingress policy: existing sanctioned cold policy read, bounded by the arrival deadline.
  - Scribe (`ScribeRecording`): nonblocking two-item reservation and synchronous staging into the existing asynchronous outbox; zero acknowledgement wait.
  - Object storage / Vault: zero added or moved waits; existing scoped executor operations unchanged.
  - Locks: zero synchronous locks held across `.await`.
- **Benchmarks:** Explicitly excluded by approved `spec.md` (`REQ-010`, *"No new baseline, verification benchmark or repository-wide gate here"*) and maintainer instruction for this change packet.
- **Remediation closed before PASS:** shared in-flight failed target lookups without caching errors (`cache.rs`), generic `ExecutionResources::scope<F, T>` (`engine.rs`, `direct.rs`, `blocks.rs`, `runner.rs`, `pg_gateway_tests.rs`), physical evidence payload assertions (`pg_direct_execution.rs`), and `MemoryResources::new` `# Panics` rustdoc (`engine/tests.rs`).
- **Limits:** Pre-existing `ui:build:spa` (`pnpm-workspace.yaml`) and 3 `citation_precision` failures in `vala-verify::blocks::engine::tests` are unrelated; local trunk commit on `verification-engine` only (CI/PR/merge approval remain separate).
