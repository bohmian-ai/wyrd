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

### TASK-002 — Skald provider token estimation (`PASS`)

- **Base:** `verification-engine` (`625cfd22b5`) · **Reviewer:** Codex `gpt-6.3-astra` medium (read-only)
- **Covered:** REQ-008, REQ-009, REQ-010 (all acceptance items).
- **Evidence:** `dev:test -- wyrd-skald-providers 'test(accounting::) | test(count_input_tokens) | test(compact)'` (13/13), `dev:test -- wyrd-skald-runtime 'all()'` (4/4), `dev:test -- wyrd-skald-spec 'all()'` (117/117), `wyrd-skald-agent --test integration 'test(context_compaction::)'` (16/16), `dev:lint` + `cargo clippy --tests -- -D warnings` on all 4 crates, `cargo tree --locked -p wyrd-skald-spec -e normal` (no reverse edge), `cargo fmt --all -- --check`.
- **Remediation closed before PASS:** Added missing `# Errors` rustdoc sections on `openai_image_tokens`, `anthropic_image_tokens`, `DefaultCounting::send`, and `DefaultCounting::stream`.
- **Limits:** Estimator-only rebuild observation deferred to integrated review per TASK-002; local trunk commit on `verification-engine` only.

### TASK-003 — Shared checkpoint decoder (`PASS`)

- **Base:** `verification-engine` (`625cfd22b5`, after TASK-002) · **Reviewer:** Codex `gpt-6.3-astra` medium (read-only)
- **Covered:** REQ-001, REQ-004, REQ-007, REQ-009, REQ-010 (all acceptance items, first-pass PASS).
- **Evidence:** `dev:test -- vala-verify-history 'all()'` (2/2), focused Postgres journeys (`terminal_selection_and_inspection_use_run_state` + `state_format_changes_preserve_existing_custody`, 2/2), `cargo tree --locked -p vala-verify-history -e normal,build,dev` (isolated; sole Skald dep is transitive `wyrd-skald-spec`), `check:workspace-hack`, `check:deps`, `WYRD_GOVERNANCE_BASE_REF=HEAD mise run lint:workspace:governance`, `dev:lint -- vala-verify-history`, `dev:lint -- wyrd-server-verification`, `cargo fmt --all -- --check`.
- **Hot-path waits:** Zero added or moved PostgreSQL, Scribe, object storage, or Vault waits; `RunState::accepted` keeps one `latest_state` read and never-claimed shortcuts.
- **Limits:** Default governance check against `origin/main` fails only on pre-existing untouched `dev_seed.rs`; staged locally on `verification-engine`.

### TASK-004 — Provider-free block contract (`PASS`)

- **Base:** `verification-engine` (`625cfd22b5`, after TASK-002 and TASK-003) · **Reviewer:** Codex `gpt-6.3-astra` medium (read-only)
- **Covered:** REQ-001, REQ-004, REQ-006, REQ-007, REQ-009, REQ-010 (all 3 acceptance items).
- **Evidence:** `dev:test -- vala-verify-eval 'all()'` (34+ passed), `dev:test -- vala-verify 'test(fanout) | test(cancel) | test(deadline) | test(disposition)'`, `dev:test -- wyrd-server-verification 'test(state::)'` (13/13), `dev:test -- wyrd-server-github 'all()'` (14/14), `cargo tree --locked -p vala-verify-eval -e normal,build,dev` (isolated; sole Skald dep is transitive `wyrd-skald-spec`), `check:workspace-hack`, `check:deps`, `WYRD_GOVERNANCE_BASE_REF=HEAD mise run lint:workspace:governance`, `dev:lint`, `cargo fmt --all -- --check`.
- **Hot-path waits:** Zero added or moved PostgreSQL, Scribe, object storage, or Vault waits; synchronous `Checkpoints` removes async dispatch overhead; zero locks held across `.await`.
- **Remediation closed before PASS:** Replaced Tokio mutex across `.await` in `Owed::settle` (`calls.rs`) with `std::sync::Mutex<Progress>` + `Turn` drop guard + `Notify` registered before claim; completed rustdoc `# Errors` and failure dispositions in `operators.rs`, `calls.rs`, and `block.rs`.
- **Limits:** Pre-existing `citation_precision`/`allow_uncited_inconclusive` (18 tests), `gpt-test` image token bound (3 tests), `dev_seed.rs` governance line ceiling, and `ui:build:spa` failures are unrelated; staged locally on `verification-engine`.

### TASK-005 — Typed Drift judgment (`PASS`)

- **Base:** `verification-engine` (`625cfd22b5`, after TASK-002 through TASK-004) · **Reviewer:** Codex `gpt-6.3-astra` medium (read-only)
- **Covered:** REQ-001, REQ-006, REQ-007, REQ-009, REQ-010 (all acceptance items).
- **Evidence:** `dev:test -- vala-verify-eval 'all()'` (37/37), `dev:test -- vala-drift 'test(window::)'` (50/50 drift suite + window tests), `dev:test -- vala-verify 'test(drift)'` (1/1), `cargo tree --locked -p vala-verify-eval -e normal,build,dev` (no Arrow/`vala-drift`), `check:deps`, `WYRD_GOVERNANCE_BASE_REF=HEAD mise run lint:workspace:governance`, `dev:lint` on all 4 crates, `cargo check --locked -p wyrd-server-verification --tests -p wyrd-testing --test server_verification`, `cargo fmt --all -- --check`.
- **Hot-path waits:** Zero added or moved PostgreSQL, Scribe, object storage, or Vault waits; single scoring pass; eliminated JSON round-trip and report deep copy.
- **Remediation closed before PASS:** Changed `DriftChecks::judge(&mut self, ...)` to move `DriftReport` by value via `self.scores.remove(requirement)` with zero cloning or locks; tightened scoring assertion at `window.rs:291`.
- **Limits:** Staged locally on `verification-engine`.

### TASK-006 — Isolated graph walk (`PASS`)

- **Base:** `verification-engine` (`625cfd22b5`, after TASK-002 through TASK-005) · **Reviewer:** Codex `gpt-6.3-astra` medium (read-only)
- **Covered:** REQ-001, REQ-004, REQ-007, REQ-009, REQ-010 (all acceptance items, first-pass PASS).
- **Evidence:** `dev:test -- vala-verify-eval 'all()'` (97/100; 3 failures are pre-existing `AgentCheck` schema drift in `wyrd-spec`), `dev:test -- vala-verify 'test(engine::) | test(drift)'` (4/4), `dev:test -- vala-verify 'test(blocks::tests::)'` (4/4), `cargo tree --locked -p vala-verify-eval -e normal,build,dev` (isolated), `check:workspace-hack`, `check:deps`, `WYRD_GOVERNANCE_BASE_REF=HEAD mise run lint:workspace:governance` (largest new file 1,019 lines), `dev:lint` on all 4 crates, `cargo check --locked -p wyrd-server-verification --tests -p wyrd-testing --test server_verification`, `cargo fmt --all -- --check`.
- **Hot-path waits:** Zero added or moved PostgreSQL, Scribe, object storage, or Vault waits; trace cache releases mutex before awaiting shared fetch; single graph path for both modes.
- **Limits:** Pre-existing 3 `citation_precision` schema-drift tests preserved without weakening; staged locally on `verification-engine`.

### TASK-007 — Queued admission (`PASS`)

- **Base:** `verification-engine` (`625cfd22b5`, after TASK-002 through TASK-006) · **Reviewer:** Codex `gpt-6.3-astra` medium (read-only)
- **Covered:** REQ-001, REQ-003, REQ-007, REQ-010 (all 4 acceptance items).
- **Evidence:** `dev:test -- vala-verify 'test(engine::)'` (6/6), focused `server_verification` journeys (5/5 including strengthened `failed_handoffs_retry_without_consuming_source_work` and new `pg_queued_admission::an_enqueue_abandoned_after_staging_is_recovered_by_its_key`), focused `server_registry` PR journeys (3/3), `cargo nextest run -p wyrd-testing --test scribe 'test(queued_inputs_stay_off_the_history_lane)'` (1/1), `dev:lint -- vala-verify`, `dev:lint -- wyrd-server-verification`, `WYRD_GOVERNANCE_BASE_REF=HEAD mise run lint:workspace:governance`, `cargo fmt --all -- --check`.
- **Hot-path waits:** Zero added PostgreSQL, Scribe, object storage, or Vault waits; existing acknowledgement and admission-reply waits remain sanctioned by REQ-003; zero locks across `.await` and zero extra payload clones.
- **Remediation closed before PASS:** Strengthened `failed_handoffs_retry_without_consuming_source_work` to assert exact original `(binding_id, generation, due_at)` survival across both failure boundaries and once-only admission per source; executed and verified `--test scribe` `queued_inputs_stay_off_the_history_lane`.
- **Limits:** Staged locally on `verification-engine`.

### TASK-008 — Live claim state and snapshot drain (`PASS`)

- **Base:** `verification-engine` (`625cfd22b5`, after TASK-002 through TASK-007) · **Reviewer:** Codex `gpt-6.3-astra` medium (read-only)
- **Covered:** REQ-001, REQ-004, REQ-005, REQ-006, REQ-007, REQ-010 (all 4 acceptance items).
- **Evidence:** `dev:test -- vala-verify 'test(state::) | test(engine::)'` (18/18), `dev:test -- wyrd-server-verification 'test(state::)'` (5/5), `dev:lint -- vala-verify`, `dev:lint -- wyrd-server-verification`, `cargo check --locked -p wyrd-server-verification --tests -p wyrd-testing --test server_verification -p wyrd-testing --test scribe`, `WYRD_GOVERNANCE_BASE_REF=HEAD mise run lint:workspace:governance`, `check:deps`, `cargo fmt --all -- --check`. Diagnostic future sizes (`dev:test`, macOS arm64): `Writer::flush` = 976B, `Writer::write_next` = 952B, `ScribeRecording::reserve_checkpoint` = 360B, `ScribeRecording::record_checkpoint` = 816B, `RunState::persisted` = 104B, `runner::flush` = 520B.
- **Hot-path waits:** Zero added PostgreSQL, Scribe, object storage, or Vault waits; synchronous live mutations with short mutex never held across `.await`; existing outbox reservation, bounded CPU encoding lane, and Scribe acknowledgement waits preserved.
- **Remediation closed before PASS:** Documented Tokio runtime `# Panics` precondition on all synchronous mutation methods and `Checkpoints` callbacks in `vala-verify/src/state.rs`; measured and recorded REQ-007 diagnostic enclosing future sizes in `TASK-008-claim-state.md`.
- **Limits:** Hosted File lost-reply journey deferred to integrated review per TASK-008; staged locally on `verification-engine`.

### TASK-009 — Scoped dispatch and lazy Agent binding (`PASS`)

- **Base:** `verification-engine` (`625cfd22b5`, after TASK-002 through TASK-008) · **Reviewer:** Codex `gpt-6.3-astra` medium (read-only)
- **Covered:** REQ-001, REQ-006, REQ-007, REQ-009, REQ-010 (all 3 acceptance items).
- **Evidence:** `dev:test -- vala-verify-agent 'all()'` (19/19), `cargo nextest run -p vala-verify-agent --test integration` (33/33 filtered; 34/40 unfiltered with 6 pre-existing `citation_precision` schema-drift failures), `dev:test -- vala-verify 'test(dispatch) | test(engine::) | test(state::)'` (25/25), `cargo tree --locked -p vala-verify-agent -e normal` and `-p vala-verify -e normal` (REQ-009 isolated), `check:workspace-hack`, `check:deps`, `WYRD_GOVERNANCE_BASE_REF=HEAD mise run lint:workspace:governance` (max new file 1,389 lines), `dev:lint` on all 3 crates, `cargo check --locked -p wyrd-server-verification --tests -p wyrd-testing --test server_verification`, `cargo fmt --all -- --check`. Diagnostic future sizes (`dev:test`): Dispatcher action/check = 1952/2080B, `code_check`/`pull_request`/`publish` = 768/40/376B, server `run_code`/`extract`/`extract_pull_request` = 6248/6176/7648B.
- **Hot-path waits:** Zero added PostgreSQL, Scribe, object storage, or Vault waits; shared `PreparedSchemas` for code and Agent; single boxed future for code/extraction blocks; zero locks across `.await`.
- **Remediation closed before PASS:** Eliminated `PublicationName` clone through publication dispatch (`hosted/tools.rs`, `dispatch/publication.rs`); documented Tokio runtime `# Panics` preconditions (workspace freeze + background flush) across publication contracts and implementations.
- **Limits:** Pre-existing 6 `citation_precision` schema-drift tests preserved; live authority journeys deferred to integrated review per TASK-009; staged locally on `verification-engine`.

### TASK-010 — Agent session recovery (`PASS`)

- **Base:** `verification-engine` (`625cfd22b5`, after TASK-002 through TASK-009) · **Reviewer:** Codex `gpt-6.3-astra` medium (read-only)
- **Covered:** REQ-001, REQ-004, REQ-006, REQ-007, REQ-010 (all acceptance items, first-pass PASS).
- **Evidence:** `dev:test -- vala-verify-agent 'all()'` (20/20), `vala-verify-agent --test integration 'test(sessions::)'` (4/4), `dev:test -- vala-verify 'test(session) | test(dispatch) | test(state::)'` (20/20 including `a_resumed_agent_keeps_its_compaction_attempt_and_remaining_calls`), `dev:test -- wyrd-spec 'test(verification::state)'` (3/3), `scripts/postgres/with-test-postgres.sh -- dev:test -- wyrd-server-verification 'test(session) | test(state::)'` (6/6), `cargo tree --locked -p vala-verify-agent -e normal`, `dev:lint` on all 4 crates, `cargo check`, `check:deps`, governance, `fmt`. Diagnostic future sizes (`dev:test`): `recent` = 32B, `append` = 216B.
- **Hot-path waits:** Zero added PostgreSQL, Scribe, object storage, or Vault waits; short state lock never held across `.await`; direct calls carry no queued session.
- **Limits:** Hosted compaction journey deferred to integrated review per TASK-010; staged locally on `verification-engine`.

### TASK-011 — Claim recovery, retries, and waiting decisions (`PASS`)

- **Base:** `verification-engine` (`625cfd22b5`, after TASK-002 through TASK-010) · **Reviewer:** Codex `gpt-6.3-astra` medium (read-only)
- **Covered:** REQ-001, REQ-004, REQ-005, REQ-006, REQ-007, REQ-010 (all 4 acceptance items).
- **Evidence:** `dev:test -- vala-verify 'test(claim) | test(decision) | test(classify) | test(state::)'` (23/23), `dev:test -- wyrd-server-verification 'test(state::tests::)'` (5/5), focused Postgres journeys (`target_loading_spends_the_claimed_deadline`, `pg_approvals::`, `publication_is_matched_retained_and_resumes_the_waiting_execution`, `task_input_waits_are_reported_while_an_independent_step_runs`, 15/15), `dev:lint` on both crates, `cargo check --locked -p wyrd-server-verification --tests -p wyrd-testing --test server_verification`, `WYRD_GOVERNANCE_BASE_REF=HEAD mise run lint:workspace:governance`, `check:deps`, `fmt`. Diagnostic future sizes (`dev:test`, macOS arm64): `Claim::decide` (hosted) = 12,112B, `VerifierRunner::execute` = 12,736B, `conclude` = 1,624B, `flush` = 520B.
- **Hot-path waits:** Zero added PostgreSQL, Scribe, object storage, or Vault waits; single failure classifier in Vala; no locks across `.await`.
- **Remediation closed before PASS:** Derived `defer_unlanded_traces` from Vala's attempt-limit decision (`Claim::decide`), removing the runner's `run.attempt < run.max_attempts` check; borrowed `ClaimFacts` metadata and deferred `Arc<RunState>` until dispatch; added `# Panics` rustdoc on test helpers in `claim/tests.rs`.
- **Limits:** Wider retry/deferral journeys deferred to integrated review per TASK-011; staged locally on `verification-engine`.

### TASK-012 — Claim operation through fenced settlement (`PASS`)

- **Base:** `verification-engine` (`625cfd22b5`, after TASK-002 through TASK-011) · **Reviewer:** Codex `gpt-6.3-astra` medium (read-only)
- **Covered:** REQ-001, REQ-004, REQ-005, REQ-007, REQ-010 (all 3 acceptance items).
- **Evidence:** `dev:test -- vala-verify 'test(claim) | test(engine::) | test(state::)'` (39/39), `dev:test -- wyrd-server-verification 'test(state::)'` (3/3), focused Postgres+Scribe journeys (`pg_claim_delivery` 3/3 + `pg_verification_runtime` 25/25), `dev:lint` on both crates, `WYRD_GOVERNANCE_BASE_REF=HEAD mise run lint:workspace:governance`, `check:deps`, `fmt`. Diagnostic future sizes (`dev:test`, macOS arm64): `Claim::run` (in-memory/hosted) = 4,704B / 14,936B, `HostedLease::attempt` = 16,160B, `SubmissionQueue::settle` = 2,344B, `ScribeRecording::record_result` = 584B.
- **Hot-path waits:** Zero added request-path waits; existing background waits (state flush, outbox capacity, result receipt, fenced settlement + backoff) preserved; zero locks across `.await`.
- **Remediation closed before PASS:** Restored lease-loss fence before result capacity reservation/staging (`a_lease_lost_while_building_the_result_delivers_nothing`); hoisted `HostWork` outside cancelled `conclude` so started work drains before returning `Stale` or releasing capacity (`an_interrupted_claim_waits_for_its_started_host_work`, `pg_claim_delivery::a_lost_lease_keeps_its_slot_until_started_host_work_ends`); replaced `OnceLock<Settling>` with plain `Option<Settling>` via `&mut Lease`.
- **Limits:** Staged locally on `verification-engine`.

### TASK-013 — Worker supervision and fresh-worker restart (`PASS`)

- **Base:** `verification-engine` (`625cfd22b5`, after TASK-002 through TASK-012) · **Reviewer:** Codex `gpt-6.3-astra` medium (read-only)
- **Covered:** REQ-001, REQ-003, REQ-004, REQ-005, REQ-007, REQ-010 (all acceptance items).
- **Evidence:** `dev:test -- vala-verify 'test(worker) | test(restart) | test(claim) | test(engine::)'` (32/32 including `a_restart_resumes_a_dependent_graph_from_stored_values_alone` and `an_expired_unreclaimed_lease_cannot_renew_or_settle`), focused Postgres+Scribe journeys (`renewal_keeps_a_long_run_and_a_taken_token_cancels_it`, 3 shutdown journeys, `pg_claim_delivery` 3/3, and `crashed_runner_restarts_and_reclaims_without_duplicates` 1/1), `dev:lint` on both crates, `cargo check --locked -p wyrd-server-verification --tests -p wyrd-testing --test server_verification`, `WYRD_GOVERNANCE_BASE_REF=HEAD mise run lint:workspace:governance`, `check:deps`, `fmt`.
- **Hot-path waits:** Zero added PostgreSQL, Scribe, object storage, or Vault waits; single supervised `VerificationEngine::run_worker` path with no duplicate claim loop; zero locks across `.await`.
- **Remediation closed before PASS:** Enforced unexpired ownership (`Queued::held_by`) during in-memory renewal and settlement with paused-clock regression (`an_expired_unreclaimed_lease_cannot_renew_or_settle`); replaced `Arc::new(run)` on late release with borrowed `VerificationQueue::Late<'a>` (`LateRelease`).
- **Limits:** Staged locally on `verification-engine`.
