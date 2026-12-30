# Verification engine closeout

**Completed** on 2026-12-30 for `SPEC-verification-engine-closeout` revision 1
at `main` `3ae3a8f55` (PRs
[#352](https://github.com/bohmian-ai/wyrd/pull/352) at `b512c18e2` and
[#353](https://github.com/bohmian-ai/wyrd/pull/353) at `3ae3a8f55`).
`TASK-001` (Entries 1–4) and the post-merge Board UI test-fixture repair
([#353](https://github.com/bohmian-ai/wyrd/pull/353)) both passed independent
read-only Codex `gpt-6.3-astra` medium review, and final `$wyrd-change-review`
returned **PASS** on `3ae3a8f55` across `REQ-001`–`REQ-007` (731 of 731
integrated journeys passing). This record is separate from the October
[verification closeout](verification-closeout.md).

This closeout confirms that the rebuilt verification engine (changes 1–4:
[runtime](verification-runtime.md), [replay](verification-replay.md),
[storage](verification-storage.md), and
[retirement](verification-retirement.md)) delivers consistent caller typing,
truthful admission guidance, reliable stalled-settlement verification, clean
single-owner live paths, and end-to-end execution identity from submission
through restart, settlement, publication, and queue-row retirement across all
supported surfaces. Zero production runtime, wire, schema, migration, or
benchmark changes were introduced.

## Decisions and lasting constraints

- **Python status wire parity (REQ-001).**
  `ExecutionState` in
  [`sdks/wyrd-sdk-python/python/wyrd/verify/__init__.pyi`](../../../sdks/wyrd-sdk-python/python/wyrd/verify/__init__.pyi)
  declares optional `result_id: NotRequired[str]` and
  `verifier_card_uid: NotRequired[str]` matching
  [`crates/wyrd-spec/src/verification/execution.rs`](../../../crates/wyrd-spec/src/verification/execution.rs).
  Both keys remain optional on the wire and in Python typing; completion alone
  does not imply a visible result.
- **Admission and direct-recording contract in caller guidance (REQ-002).**
  [`how-verification-works.mdx`](../../../docs/src/content/docs/understand/how-verification-works.mdx),
  [`act-on-verdicts-in-production.mdx`](../../../docs/src/content/docs/build-and-verify/verify/act-on-verdicts-in-production.mdx),
  [`docs/src/lib/diagrams/verification.ts`](../../../docs/src/lib/diagrams/verification.ts),
  [`docs/public/llms-full.txt`](../../../docs/public/llms-full.txt), and
  [`crates/wyrd/wyrd-server-verification/src/runtime.rs`](../../../crates/wyrd/wyrd-server-verification/src/runtime.rs)
  align with
  [`architecture/wyrd-design.md`](../../../architecture/wyrd-design.md#verification-progress-and-settlement):
  - Queued `submit` stages inputs on the Scribe outbox, awaits every input
    frame acknowledgement, commits the queue row selecting revision 0, and
    only then returns HTTP 202. Same-key retries recover the original
    execution ID while active and for five minutes after settlement; different
    content under the same key returns HTTP 409.
  - Inline `verify` stages inputs and the result on the Scribe outbox before
    replying without waiting for durable storage; asynchronous Scribe writes
    can land before or after the reply.
  - PostgreSQL (`wyrd.verification_queue`) coordinates live jobs only; Bifrost
    retains execution history and published status after retirement.
- **Stalled-settlement verification without revision-count assumptions (REQ-003, REQ-004).**
  `stalled_writes_keep_decisions_leases_and_claim_slots` in
  [`settlement.rs`](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/settlement.rs)
  verifies running status, unchanged initial revision-zero pointer and digest,
  same-token PostgreSQL-clock lease renewal past initial expiry, a due third
  job staying pending at zero attempts, pre-release decision timestamps on the
  worker process clock, and attempt-one completion matching selected-history
  `answer-is-one` settlement, verdict, and row `result_id`. Compute release
  and single-settlement guarantees remain covered by the complementary
  `vala-verify` one-permit, hosted compute-release, and lost-reply settlement
  tests.
- **Single-owner live paths and post-retirement public SQL (REQ-005, REQ-006).**
  Live-path trace confirmed one Vala `VerificationEngine` and
  `Dispatcher::graph` shared by direct and queued paths, all producers
  entering `submit_history`, lease-fenced queue settlement, `PublishedReader`
  published-end-first inspection with queue fallback, and no active legacy
  dual writes, cumulative readers, independent result retries, or reliance on
  retired queue rows.
  `settled_jobs_drain_and_what_was_decided_stays` in
  [`retirement.rs`](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/retirement.rs)
  and [`visibility.rs`](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/visibility.rs)
  now compares caller-authorized public SQL (summary, output, and progress
  terminal identity with empty `waiting` set, excluding the stored losing
  `Waiting("answer")` branch) against status after queue-row removal, while
  confirming denied callers see zero rows and receive HTTP 403.
- **Focused journey runner and Board UI test fixtures (REQ-007).**
  `mise run dev:journey -- <target>` defaults `[filter]` to `all()` while
  preserving explicit filters and required targets
  ([`mise.toml`](../../../mise.toml), [`TESTING.md`](../../../TESTING.md)).
  [`examples/quickstarts/rust/Cargo.toml`](../../../examples/quickstarts/rust/Cargo.toml)
  declares standalone workspace lints for workspace governance compliance.
  PR [#353](https://github.com/bohmian-ai/wyrd/pull/353) repaired two Board UI
  test fixtures: granting `verify.summary` via `verifyFixture()` in
  `Verify population authorization and restoration` (with `"Verify "` prefix
  startup in `identity_ui_e2e.rs`) and retaining `BoardReviews`'s publishing
  runtime and local mock provider root across restart through `shutdown()`
  with an exact post-drain local call count assertion.

## Acceptance evidence

All Entries 1–4 checks passed on the reviewed candidate (`b512c18e2`, diff
SHA-256 `fc1111489883ae773f8cefda685be7092050c8758d5c50ac9571c15d4da1424c`),
including Python typecheck/lints/stubs and negative probes, `docs:check`,
`docs:typecheck`, Chromium playback inspection, an independent fresh-reader
check over the two rendered HTML pages, focused settlement/compute/lost-reply
and Vala one-permit tests, Clippy (`-D warnings`), `cargo fmt --all --check`,
and `lint:workspace:governance`.

Integrated Entries 5–7 passed on `main` at `3ae3a8f55` (combining the
unchanged non-Board runs on `b512c18e2` with the post-PR #353 Board UI run on
`3ae3a8f55`; `b512c18e2..3ae3a8f55` modified only three Board test files,
SHA-256 `4b944ebdb9662e372edb6c0ca1f674b7bcc6c1fde607b2431136c23a14c7a5ba`):

| Surface / selection | Revision | Result |
|---|---|---:|
| `dev:journey -- server_verification` (all 15 modules; 2 credentialed Operator smokes skipped) | `b512c18e2` | 284/284 |
| `wyrd-sql --test integration` (`pg_migration` 25, `pg_verification_progress` 7) | `b512c18e2` | 32/32 |
| Rust SDK (`wyrd-ai --test integration`, 8 stories) | `b512c18e2` | 95/95 |
| Python SDK (`pytest`, 8 stories) | `b512c18e2` | 105/105 |
| TypeScript SDK (`vitest`, 8 stories) | `b512c18e2` | 84/84 |
| `dev:journey -- server_registry` (5 GitHub/PR modules; 1 passing test marked leaky) | `b512c18e2` | 83/83 |
| `wyrd-cli --test cli` (deferred evidence, report upload, approval; serial) | `b512c18e2` | 3/3 |
| `wyrd-mcp --test mcp` (`verification::` module) | `b512c18e2` | 32/32 |
| Board UI (`WYRD_UI_BOARD_FILTER='^(Execution\|Verify\|Reviews) ' mise run test:board:ui`, Chromium, `MODEL_ERRORS=0`) | `3ae3a8f55` | 13/13 |
| **Total integrated journeys** | `3ae3a8f55` | **731/731** |

Every `REQ-006` boundary (installation and idempotent/refused migrations,
direct calls, queued admission stalls, five-minute manual retry window and
conflicts, restart/settlement/cancellation, and post-retirement authorized
status and public SQL with denied-reader isolation) mapped directly to passing
cases in those runs.

## Landed references and disclosures

- **PRs:** [#352](https://github.com/bohmian-ai/wyrd/pull/352) (`b512c18e2`),
  [#353](https://github.com/bohmian-ai/wyrd/pull/353) (`3ae3a8f55`).
- **Unverified / separate:** Build and performance benchmark evidence remain
  unverified (tracked separately under the verification benchmark work); the
  two credentialed Operator smokes stay in the release lane; hosted CI
  workflows on `b512c18e2` and `3ae3a8f55` were queued at closeout and
  contributed no proof.
- **Disclosures:** Withheld `verifier_card_uid` omission is proven via Python
  types only (no authorized runtime path withholds it). One passing GitHub
  delivery test (`a_resumed_check_cites_the_pull_request_it_pinned`) was
  marked leaky by Nextest. A pre-existing sentence in
  [`docs/src/content/docs/understand/technical-questions.md`](../../../docs/src/content/docs/understand/technical-questions.md#L54)
  outside REQ-002's named pages remains an advisory docs follow-up.
