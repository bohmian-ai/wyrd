---
id: TASK-003
kind: implementation
status: proposed
spec: SPEC-verification-benchmarks
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-012]
depends_on: [TASK-001, TASK-002]
---

# Activate the seven-case Verification sweep

Combine [001's hosted controls](TASK-001-direct-and-queued.md) with
[002's shared clocks and readers](TASK-002-gateway-l1.md). Add the two engine
cases and Mixed. The [launcher](../../../../scripts/benchmarks/l1.sh#L51-L54)
currently builds both addons for every Verification run. Make preparation
follow the selected cases. Switch the default, help, history and reports
together. The engine-only proof is independent of the hosted cases.
The combined default needs both inputs. Follow the [shared checks](README.md#evidence-shared-by-the-tasks).

## Acceptance and execution record

1. **REQ-001, 005–007 · focused engine proof.** Run the [empty Verifier](../design/notes.md#engine-speed)
   on one shared engine with c1 and c64 on 16 workers, bounded memory and
   no hosted dependencies. Check one execution per task at a time, normal
   planning through result construction, distinct identities, consumed
   inconclusive results and recording counts. Reuse the [engine](../../../../crates/vala/vala-verify/src/engine/tests.rs)
   and [empty-graph control](../../../../crates/vala/vala-verify-eval/src/graph/tests/inputs.rs#L446).
   Report executions/s, c1 elapsed and p99, c64 CPU/execution and matched
   scaling. Separate engine CPU from driver saturation and hosted units.
2. **REQ-002–004, 007, 008 · Mixed.** Verify simultaneous direct Rust at
   3,000/s and paced queued Rust on one server, up to 64 outstanding each.
   Compare with direct alone. In every direct window check invocation to
   usable result and scheduled arrival to usable result each at p99 < 2 ms,
   and outer HTTP arrival to encoded handoff at p99 < 500 µs. A delayed
   start can miss only the scheduled goal. Check admissions, settlements,
   opening and closing outstanding work,
   job and Scribe trends and reconciliation by stream. Exercise misses,
   refusals, errors and loss. Final drain cannot rescue sustained growth.
   Inconclusive trends leave the rate unproven.
3. **REQ-004, 008, 012 · reference.** Use unequal counts and durations to
   check [half the solo depth-64 rate](../design/notes.md#mixed-load-baseline)
   from summed durable work and time. Check source and rate in the record.
   A first result, missing independent variation evidence or a repeat
   below the independently established range stays provisional and outside
   comparisons and history. A slow repeat cannot widen its own tolerance
   to qualify. Confirm within the independent range on
   the unchanged build. A slower later build must face the original pace.
   Reject diagnostic and mismatched sources. Mixed alone needs a matching
   saved reference. Reusing a reference cannot promote it to confirmed.
   Without a matching reference or valid preceding solo run, report
   Mixed unmeasured.
4. **REQ-005–007, 010 · launcher.** Check build-free listing, early refusal,
   actual order and [both clocks](../design/notes.md#one-registry-two-clocks).
   Default to seven Fast cases with Queued before Mixed. Full adds 001's
   queued Agent and original direct Agent cases. Exercise explicit order,
   targeted controls, extra engine concurrency and queue depth. Preserve
   mutable isolation and deadlines. Inspect resolved features and rebuilt
   units for one optimized server and driver build, no test contamination
   and no engine dependency in the driver. Check Rust-only, either SDK and
   both, including profiling. Build each selected addon once per invocation
   and start only the runtimes each case uses.
5. **REQ-007, 008, 011, 012 · reports and history.** Reuse 002's shared
   refusal and lifecycle checks. Exercise Verification-specific records
   with a missed slot, excessive lateness, inadequate samples on just one
   stream and a failing window hidden by pooling. Distinguish INVALID,
   NOT RUN and a missed goal. Verify the [history decision](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/sweep.rs#L277-L320)
   accepts only an otherwise eligible Verification Full sweep on the
   designated Linux host with a confirmed matching reference. Refuse Mac
   Full history, Mac calibration for Linux and incompatible workloads or
   references. Verify these restrictions leave Gateway and Bifrost unchanged.
   Reuse 002's history checks with representative Verification Full records,
   including Mixed and Agent histograms. Confirm each file fits 1 MiB
   with its required evidence intact.
6. **REQ-002, 008, 012 · shared rate.** With controlled records match
   independent Full repeats per SDK and rate. From those reports bracket
   the highest confirmed pass across all three SDKs with the next tested
   failure on the same build and resources. Check intervening passes,
   missing confirmation, mismatched higher points, limiting resource and
   first missed goal. Driver saturation leaves the server ceiling unknown.
   Keep equal-load comparison strict. A [documented reading of saved reports](../design/notes.md#highest-shared-sdk-rate)
   suffices without an official rate search.
7. **REQ-009–011 · diagnostics.** Reuse 002's collector checks. Inspect
   [role-specific evidence](../design/notes.md#diagnostics-for-verification-and-gateway)
   on Verification selections and sweeps across both clocks. Verify
   symbolized CPU, per-window CPU and cost per completion, RSS, sampled
   cumulative and live bytes and objects with their capture scope. Distinguish
   engine, server, driver, selected SDKs, native modules and Python workers.
   Check Python tracemalloc and Node V8 evidence. A missing capture cannot
   establish support.
8. **REQ-001–009, 011 · macOS before merge.** Run
   `mise run benchmark:l1:verification` on the candidate. Require seven VALID
   cases and 21 windows, 30,000 scheduled calls per direct window, real
   overlap in Mixed, effective resources and placement, exact reconciliation,
   cleanup and regenerated reports. Record wall and phase times separately
   from 4 min 40 s of scheduled traffic. A measured goal miss or provisional
   first Mixed result is acceptable. Separately confirm Full selection
   and real direct and queued Agent fanout and retention with focused
   evidence. Reuse 001 where equivalent. Keep the task open until this
   [Mac proof](../design/notes.md#task-acceptance-on-macos) passes.
