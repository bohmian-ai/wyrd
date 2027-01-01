---
id: TASK-005
kind: implementation
status: complete
spec: SPEC-verification-benchmarks
spec_revision: 2
requirements: [REQ-015, REQ-016, REQ-017, REQ-018, REQ-019]
depends_on: []
---

# Run the same document workload through four gateways

Provide `mise run benchmark:gateway:leaderboard` and its local `--smoke`
mode for the [public comparison](../design/gateway.md#public-gateway-leaderboard).
The [current provisioner](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/workload.rs#L66-L102)
allows every model and configures no provider credential. The existing
[upstream](../../../../crates/shared/wyrd-dev-fixtures/src/gateway_upstream.rs#L251)
and [response checks](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/workload.rs#L471-L586)
cover parts of the exchange. Reuse compatible behavior while keeping L1's
immediate upstream intact. The comparison needs a common schedule, measured
provider control, scoped access and persisted logs across products.
Use synthetic callers, documents and test credentials with the simulated
provider. Exclude live tenant data, real provider secrets and billable
traffic. Keep it opt-in and independent of L2. Follow the [shared checks](README.md#evidence-shared-by-the-tasks).

## Acceptance and execution record

1. **REQ-015, 016 · first working comparison.** Drive Wyrd and the
   provider-only control with the same [synthetic document sequence](../design/gateway.md#one-document-question-two-ways-to-receive-the-answer)
   on reused connections. Verify the 8,000-token target, exact messages,
   tokenizer, bytes and 300-token answer. Check buffered release at 1.18 s
   and first streamed content at 200 ms plus 49 chunks spaced 20 ms apart,
   finish, usage and `[DONE]`. Observe scheduled send through usable answer,
   first content and completion. Exercise delayed sends, partial frames
   and bad usage. Keep warmup separate and verify provider receipts.
   Use pinned production builds for every product in both modes, including
   Wyrd's [shipped build without `bench`](../../../../benchmarks/README.md#L232-L243).
   Record the actual build identity. Keep profiling and allocation
   diagnostics in L1.
2. **REQ-015, 016 · real product parity.** Exercise Wyrd, LiteLLM Proxy,
   Maxim Bifrost and Kong AI Gateway using [each product's approved configuration](../design/gateway.md#equal-work-is-required-to-rank).
   Deny invalid and valid-but-unauthorized keys before upstream dispatch.
   Verify each permitted ID has one correct provider call with the provider
   credential and no caller secret. Check normal accounting and audit,
   disabled shortcuts and tracing, and exactly one persisted metadata-only
   record per success within 60 s of load ending. For Wyrd keep capture
   [server-owned](../../../../architecture/wyrd-security-posture.md#L77-L91)
   and verify persisted calls through [authorized readback](../../../../architecture/bifrost-design.md#L2643-L2650)
   after Scribe drains. Internal counters alone cannot prove retention.
   Reconcile caller, model, outcome, timing and per-key usage. Verify absent bodies, including in
   Kong's collector. Disclose mandatory work and asynchronous loss risks.
   Use the real smoke below for these positive and denial checks.
3. **REQ-015, 018 · pilot support.** With controlled schedule and resource
   inputs verify both modes on all five paths, sequential stacks,
   cross-mode drain and memory carryover. Check the Linux plan uses
   separate driver, gateway and provider hosts in one zone, unprofiled,
   with all product services sharing 16 vCPUs and 32 GiB. Confirm the fixed
   200/s schedule has concurrency headroom, 10 s warmup and 6,000 measured
   calls in 30 s. Record time through reporting against the 10 min estimate.
   Exercise missed arrivals, the 99% within 5 ms boundary, exhausted driver
   or provider, unstable warmup and logging backlog. Require a common
   validated rate before freezing the method. Only capacity can trigger
   a common half-rate retry before freeze. Retain the pilot decision.
   Refuse per-product retuning and pilot rankings.
4. **REQ-018, 019 · Linux memory collection.** Implement
   [peak sampled stack PSS in MiB](../design/gateway.md#what-the-website-shows)
   using read-only `/proc/<pid>/smaps_rollup`. During each mode's measured
   window, collect the gateway, workers, databases, caches and required
   log services together. Exclude the driver and simulated provider.
   Record the source, process coverage, sampling interval, units and
   carried memory. Sum PSS once per process at each sample, then take
   the highest complete total. Summing
   separate process peaks or using the [child RSS sum](../../../../crates/wyrd/wyrd-capacity/src/release_server/os.rs#L238-L264)
   can overstate the result.

   Include a focused collector check. Run it at the separately authorized
   Linux pilot after packet close, before qualifying any memory result.
   Exercise the real collector with several processes touching the same
   known shared mapping or equivalent proof of shared residency. Verify the
   resident increase counts once within measurement precision. Check a
   private allocation adds to the total and incomplete process coverage
   cannot produce a qualified memory figure. Reuse this proof across
   products with the same collector and verify membership for each stack.
   On the Mac verify aggregation with controlled inputs, including process
   peaks at different times. Record Linux collection as unverified until
   the real check runs.
5. **REQ-015, 016, 018, 019 · saved results.** Use controlled eligible records
   with known timings to check both [rankings](../design/gateway.md#what-the-website-shows).
   Subtract matching control means at buffered completion and streamed
   first content. Check client and control p50/p99 and stream completion.
   Verify sortable peak sampled stack PSS in MiB, CPU,
   errors and logged percentage including required services. Reload the
   records with one fault at a time. A missing or duplicate log, failed
   parity, missing or mismatched control, failed matching control, dropped
   scheduled call, unvalidated rate or unsupported feature must leave
   affected entries visibly unranked in the regenerated tables.
   Separate method, workload and rate changes. Require reversed-order
   confirmation for close results or leave them inconclusive. Retain one
   command, sanitized configurations, pinned versions and image digests,
   hardware, fixture details, measurements and failures for reproduction.
6. **REQ-015–019 · macOS before close.** Run
   `mise run benchmark:gateway:leaderboard -- --smoke` on one Mac.
   Use the same driver, fixtures, configurations, provider and checks as
   Linux. Run one real stack at a time. Reconcile between modes and verify
   teardown before the next stack. Require all ten runs at 5/s, each with
   10 warmup and 25 measured calls. Record total elapsed separately from
   70 s of traffic. A skipped product, failed control, incorrect call,
   logging gap or unconfirmed cleanup leaves acceptance open. Regenerate
   both tables locally from records. Mark official memory measurements
   unavailable in smoke. No Mac memory collector or efficiency claim is
   required. Verify smoke cannot rank, enter
   history or support performance claims. Keep competitors out of everyday
   builds, L1 and CI performance gates. Defer the actual Linux pilot,
   official measurements and publication.

## Execution record

**The macOS smoke passes. The Linux pilot, official runs and live memory
collection are deferred to their separately authorized run.** No `dist`
build, 200/s load or L1 sweep ran on the Mac. Wyrd was the shipped
`scripts/build.sh` bundle with the `release-fast` profile and only the
`cloud` feature. No production crate or L1 rule changed.

The driver is its own `leaderboard` binary of `wyrd-capacity`, so
`capacity/main.rs` is as it was on `main`. Outside it, the open-loop schedule
moved unchanged in behavior to `capacity/schedule.rs` for both binaries,
`capacity.rs` adopted the two Clippy complexity lints and split one overlong
test, and `LocalServer::terminate` keeps its child owned until it is reaped,
so a cancelled stop still kills it.

**Entry 1 · comparison.** `leaderboard/corpus.rs` generates 20 questions
whose messages and answer have known `o200k_base` counts (500, 1,500, 5,500
and 500 in, 300 out); `check_tokens.py` counted the saved documents with the
real tokenizer and agreed on all 20. The corpus digest is pinned in code.
`a_load_is_timed_from_its_schedule` runs the real driver and provider on
loopback, stalls the driver as the window opens and requires the delay to
appear in its latency, kept in nanoseconds. A stream is read as SSE: an event
counts only once its blank line arrives, so first content is timed there.
`partial_frames_are_read_whole`, `a_misframed_stream_is_refused` and
`an_unusable_answer_is_refused` cover split and misframed events and wrong
text, finish and usage. Each call keeps its schedule and question index, each
receipt is bound to the question it carried, and every path is held to the one
sequence, so a control that asked other questions is refused.

**Entry 2 · parity.** The smoke deployed all four real products. Each refused
a wrong key with 401 and a working key without the model with 403, with no
provider receipt. Each answered call joined one provider receipt carrying the
provider credential and no caller key, and one persisted record with the right
caller, model, outcome, duration and tokens and no body. Wyrd's records came
through an authorized `bifrost.gateway.calls` query.

Each mode is reconciled before the next starts, and a fault stops that path
there (`a_mode_must_reconcile_before_the_next`). Logs are due within 60 s of
the scheduled load ending, on one clock: the driver times from that stop until
it holds the agent's answer, so delivering the command and returning the logs
count. The agent is only told how long to wait.
`logs_are_due_on_one_clock_through_delivery` passes exactly 60 s and refuses a
nanosecond more, and refuses 59.8 s before sending, 300 ms of delivery and
50 ms of work. Wyrd must also report no active call and an empty
Scribe outbox before that readback. Logs that arrive late are told apart from
logs that never arrive.

Choices a reviewer should weigh:

| Choice | Reason |
|---|---|
| Kong Gateway Enterprise 3.17, unlicensed | Open-source 3.9 estimates a stream's tokens (12,960 in and 0 out for 8,000 and 300), so its records cannot be reconciled |
| nginx TCP proxy in front of Wyrd | The server refuses a plaintext bind beyond loopback; the proxy is counted in Wyrd's stack |
| Wyrd native, others in containers | All use the host network, so none crosses a Docker bridge |
| Request ids are UUIDv7 | Wyrd replaces any other id |

**Entry 3 · pilot support.** Controlled records check each decision.
`a_pilot_decides_one_common_rate` covers missed arrivals, exhausted driver or
provider, unstable warmup and logging backlog. Only timeouts, 429, 503,
slowing and late logs count as capacity and earn the one half-rate retry; any
other failure, a plain 500 included, sends the pilot to repair, also when the
same path shows both. `one_send_in_a_hundred_may_be_late` holds 60 late sends
of 6,000 at 200/s and refuses 61.
`the_driver_and_provider_keep_cores_to_spare` measures headroom against the
host's own CPUs and refuses a driver or provider host with fewer than 8.
`no_product_is_retuned_after_the_pilot` binds an official run to its pilot's
method, clock, questions, builds and configuration. `a_pilot_hides_its_times`
keeps rankings out. Driving agents over `ssh` on separate hosts, and the
10 min estimate, are untested.

**Entry 4 · memory.** **Linux collection is unverified.** With a synthetic
`/proc`, `a_sample_covers_every_process_of_the_stack_or_is_refused` and
`the_peak_is_one_instants_complete_sum` check coverage and process peaks at
different times. The collector check (shared mapping counted once, private
allocation added, incomplete coverage refused) runs on the gateway host
once at the start of every run; `unproven_memory_is_withheld` proves that a
figure without it is withheld. The Mac reports memory unavailable.

**Entry 5 · saved results.** `gateways_rank_by_mean_added_time` uses known
timings. `one_fault_unranks_its_gateway_and_says_why` and
`a_fault_of_the_control_or_run_unranks_everything` reload a record with one
fault at a time, including an unapproved clock, method or rate.
`unlike_records_never_share_a_board` separates boards.
`a_close_result_needs_an_agreeing_reversed_pass` requires two distinct passes
whose visited paths are truly in opposite orders, on matching builds and
hardware. `the_experiment_reader_refuses_a_leaderboard_record` covers
`capacity report` and `compare`.

**Entry 6 · macOS smoke.** `mise run benchmark:gateway:leaderboard -- --smoke`
on commit `e04ff1b1d` exited 0 and saved
`target/benchmarks/leaderboard/20270101T181904Z/`. It made ten runs at 5/s,
each 10 warmup and 25 measured calls, none missed. Every gateway logged 100%
in both modes and both tables are unranked. `record.json` holds
`elapsed_seconds` 227.78, which includes writing the record and tables, against
70 s of scheduled traffic. No container, volume or process of the run was
left. `-- --report` on that record reproduced `tables.md` byte for byte. The
record says `dirty` only because this file was uncommitted; the commit after
it changes this file alone. The Round 2 review accepted the earlier `20270101T180552Z` smoke of
`2c660ffff`; `capacity report` and `capacity compare` were run on that record.

No automated test interrupts the removal of a real stack.
`a_command_is_abandoned_only_when_its_driver_goes` covers the agent's side.

Earlier smokes failed and exited 2, each unranking only the product at fault.
The causes, all fixed in configuration or the driver, were Wyrd's plaintext
bind, missing wrapping key, role name, log query and request id version, a
malformed rather than wrong test key, and Kong's body limits and streamed
token counts.
