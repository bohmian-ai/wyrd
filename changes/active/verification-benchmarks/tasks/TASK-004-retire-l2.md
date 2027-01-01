---
id: TASK-004
kind: implementation
status: complete
spec: SPEC-verification-benchmarks
spec_revision: 2
requirements: [REQ-005, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-012, REQ-014]
depends_on: [TASK-002, TASK-003]
---

# Remove all live L2 execution and preserve historical readers

Require the [Gateway Fast and Full evidence](TASK-002-gateway-l1.md) and
[Verification Mac evidence](TASK-003-seven-case-sweep.md) before deletion.
The three engines share dispatch, smoke, flags and readers. Retire
[their live L2 paths](../design/notes.md#repository-wide-removal) together.
No replacement overload suite or leaderboard run belongs here.
Follow the [shared checks](README.md#evidence-shared-by-the-tasks).

## Acceptance and execution record

1. **REQ-005, 007, 009–011, 014 · before deletion.** Confirm surviving
   L1 owners for submission, drain and [Gateway pacing](../design/gateway.md#preserve-l1-diagnostics-before-removing-l2).
   Reuse 002's scheduler, memory and profile proof. Verify
   [Verification wait metrics](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/mod.rs#L708)
   with actual model phase populations and [Bifrost UI seeding](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/query/ui/seed.rs#L23)
   with real Gateway calls and their expected query answers. Link equivalent
   pre-removal results or run the missing focused controls before proceeding.
   Preserve functional protections unique to retired tests. Reuse existing
   refusal, lost-reply, restart and affected Bifrost custody journeys.
2. **REQ-005, 008, 010 · local removal.** Inspect `mise tasks ls --hidden`,
   CLI help, parser refusals and references. Remove `bench:l2:*`, the L2
   `bench:smoke`, workload dispatch, exclusive flags, fixtures, calibration
   and live-only reporting. Check [command dispatch](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/main.rs#L109-L129),
   `levels.rs`, `query/competing.rs`, client queue, Gateway, Verification
   and shared experiments. Old invocations must have no executable path.
   Update root and benchmark guidance, TESTING, runners and checks together.
   Preserve L1 smoke and the leaderboard's separate smoke selection.
3. **REQ-007, 009–011, 014 · after deletion.** Repeat both real consumer
   paths. Use these focused selections when authorized or equivalent
   proof that exercises the same producers and readers.

   - `mise run benchmark:l1:verification -- --cases direct-verify-model-c1`
     must show populated [`gateway.wait.*` readings](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/run.rs#L2270-L2298)
     for the successful model calls in the saved Verification report.
     The model journey's accounting phase alone cannot detect a lost wait.
   - `mise run benchmark:l1:bifrost-reads -- --cases ui-sql/memtable-ui-c1`
     must [issue real Gateway calls](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/query/ui/seed.rs#L68-L176)
     and [check the resulting query answers](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/query/ui/workload.rs#L369-L390).
     A checker fed constructed answers cannot detect broken seeding.

   Verify affected queue and pacing paths, including late, cancelled,
   unsent and capped arrivals, diagnostics and drain.
   Record which earlier evidence still applies and repeat the smallest
   invalidated selections.
4. **REQ-008, 010–012 · integrated readers.** Reopen saved historical
   records under their original meanings. Check report, comparison,
   history eligibility, surviving L1 entry points and ClickBench dispatch
   using existing reader and command tests. No ClickBench measurement is
   needed. Link both L1 suites' passing evidence and any replacements for
   [integrated acceptance](README.md#integrated-acceptance).

## Execution record

**Live `dist` L1 sweeps remain deferred to Linux under the maintainer
exception.** No `dist` build, full-clock sweep or ClickBench measurement ran
on the Mac. The two consumer paths ran as debug-build smoke cases: real
server, driver, Gateway calls and Postgres, with no performance claim.

**Entry 1 · before deletion.** Both consumer smokes passed on the
pre-removal tree with no change to the producers.

| Surviving concern | Owner |
|---|---|
| Arrivals: late, cancelled, unsent, capped | `gateway/schedule.rs` tests |
| Verification pacing, queue submission, drain, diagnostics | `verification/run.rs` tests |
| Gateway wait metrics | `gateway::run::WAITS`, read by Verification |
| UI seeding | `query/ui/seed.rs` |

The retired tests' functional protections already have server-side owners:

| Protection | Owner |
|---|---|
| Client queue: exactly once, full, ambiguous ACK | `wyrd-queue`, `wyrd-client` observe tests, `observe_ingest.rs` |
| Query admission refusal | `bifrost/oracle/capacity.rs`, Oracle admission tests |
| Verification refusal and same-identity retry | `pg_verification_routes.rs` |
| Lost reply and restart | `pg_durable_verifier_work.rs`, `pg_verification_runtime.rs`, `selected_progress` |
| Bifrost custody across restart | `scribe/write_read.rs`, `scribe/telemetry.rs` |

These journeys were located and read, not rerun: no production crate changed.

**Entry 2 · removal.** Gone: `bench:smoke`, `bench:l2:*`, the `l2` command,
`client_queue/`, `query/competing.rs`, `gateway/capacity.rs`, the L2 halves
of Verification and the shared runner, and their flags, calibration and
guidance. `Level::Two` stays so saved records keep their meaning. The
Verification `fixture` control still names L2 because saved records compare
by that text. L1 smoke stays in `test:benchmark:l1`; no smoke task name is
held for the leaderboard.

**Entry 3 · after deletion.** Both consumer smokes passed again, now as
permanent tests:

- `l1_smoke_verification_model` runs `direct-verify-model-c1` and fails if
  any `gateway.wait.*` population is empty in any window.
- `l1_smoke_reads_ui` runs `ui-sql/memtable-ui-c1` and fails if seeded
  Gateway calls or verifications do not come back as the known answers.

The pacing, drain and diagnostics tests listed above passed unchanged.

**Entry 4 · readers.** The pre-removal driver wrote a real L2 Gateway record
before deletion. Old and new drivers gave identical output and exit codes for
`report` on 34 records (that one plus the published L1 history), for five
`compare` pairs including L2 with L2, and for the `results` page.
`saved_level_two_records_stay_readable` keeps this, including history
eligibility and refusal of L1 against L2.
`retired_level_two_command_lines_start_nothing` pins that old commands and
flags exit 2 before anything starts. `--list-cases` still lists cases for all
four L1 tasks, and ClickBench still reaches its own argument parser.
