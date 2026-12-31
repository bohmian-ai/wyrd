---
id: TASK-005
kind: implementation
status: proposed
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
