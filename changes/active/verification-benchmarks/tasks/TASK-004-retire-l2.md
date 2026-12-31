---
id: TASK-004
kind: implementation
status: proposed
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
