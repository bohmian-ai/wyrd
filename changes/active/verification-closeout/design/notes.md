# Close out the verification engine rebuild

Status: finalized

The maintainer finalized this design on 2026-12-30. Changes 1–4 have
landed. Closeout will verify on a pinned revision of `main` that callers
can trust the same admission, execution identity and winning result through
restart, settlement and removal of the queue row.

Restore Python status parity, correct the queued admission documentation
and repair the stalled-settlement test without changing engine behavior.
Audit the live paths for superseded code and run the [full affected
journeys](#journey-coverage) once on the integrated candidate.
Reuse the [merged evidence](../../../completed/2026/verification-retirement.md#acceptance-evidence)
where it still applies. The [roadmap](../../../initiatives/verification-engine/roadmap.md)
keeps benchmarking and optimization separate.

## What callers should see

For a new runnable submission, the [engine](../../../../crates/vala/vala-verify/src/engine.rs#L638-L690)
stages the input. Scribe acknowledges every frame, then the
[queue writer](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs#L1-L38)
commits admission with revision zero selected. The
[HTTP service](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L878-L890)
awaits that decision before returning the execution ID. A same-key retry
within the window recovers the original ID after a lost reply. Direct
`verify` returns a verdict without waiting for durable recording.

After a restart, only selected work counts. Once the winner is published
and the job is removed, authorized status and SQL reads must still agree
on its identity and verdict. An unselected result must never become visible.

## Confirmed corrections

- **Python status.** The [wire type](../../../../crates/wyrd-spec/src/verification/execution.rs#L393-L405)
  and [TypeScript](../../../../sdks/wyrd-sdk-ts/wyrd/src/card-types.ts#L14747-L14763)
  include optional `result_id` and `verifier_card_uid`. The
  [Python binding](../../../../sdks/wyrd-sdk-python/src/verify/mod.rs#L223-L226)
  serializes that same state, but its [authored stub](../../../../sdks/wyrd-sdk-python/python/wyrd/verify/__init__.pyi#L815)
  omits both keys. Describe both as optional strings. Keep the
  [group journey](../../../../sdks/wyrd-sdk-python/tests/integration/test_verify_in_real_time.py#L619-L639)
  comparing real result IDs with published rows. Confirm type checking and
  authorized values, including valid omission before visibility or when
  access is restricted. No new wire fields or generated edits.
- **Admission documentation.** Correct the [overview](../../../../docs/src/content/docs/understand/how-verification-works.mdx#L122)
  and [production guide](../../../../docs/src/content/docs/build-and-verify/verify/act-on-verdicts-in-production.mdx#L45)
  that promise a return at staging. The [diagram](../../../../docs/src/lib/diagrams/verification.ts#L50-L55)
  shows the response before staging. Put the events in the order required by
  the [admission contract](../../../../architecture/wyrd-design.md#L2585-L2591).
  Clarify the [runtime overview](../../../../crates/wyrd/wyrd-server-verification/src/runtime.rs#L7-L10)
  so readers can distinguish live queue ownership from retained history.

## Stalled settlement decision

**Repair the journey only.** Independent review with Claude Code Opus 5.6
at high effort confirmed that [revision 2 in CI](https://github.com/bohmian-ai/wyrd/actions/runs/52698321667/job/163091604492)
is legal on attempt 1. The [later pass](https://github.com/bohmian-ai/wyrd/actions/runs/52702585656/job/163105596418)
does not resolve the defect. The failure message identifies neither the
execution nor the contents of the held write.

The [real Assert](../../../../crates/vala/vala-verify-eval/src/graph/judgment.rs#L351-L385)
records its start and settlement. The claim then [records the verdict](../../../../crates/vala/vala-verify/src/claim.rs#L653-L685).
The [background writer](../../../../crates/vala/vala-verify/src/state.rs#L279-L342)
can freeze the start alone in revision 1. The settlement and verdict then
reach revision 2 on the same attempt. All three facts can also land together.
The [journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/settlement.rs#L122-L173)
requires revision 1 even for the third job, whose write it never holds.
Changing production batching or accepting a range of revision counts would
miss the [actual guarantee](../../../../architecture/wyrd-design.md#L2667-L2695).

- Keep the real worker and two [history write holds](../../../../crates/wyrd/wyrd-server-verification/src/fault.rs#L109-L113).
  Arrival only identifies a write. Check each held job stays running at
  its original revision-zero pointer, including the digest, while its
  PostgreSQL lease extends under the same token past the initial expiry.
  The third due job must remain pending with zero attempts.
- After those checks, immediately before releasing either hold, record a
  cutoff in the [worker's own process](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress.rs#L403-L416).
  Both held results must have [decision times](../../../../crates/vala/vala-verify/src/state.rs#L593-L608)
  before that cutoff. This catches a graph blocked on storage. Compare
  lease times only within PostgreSQL. Keep the existing wait bound.
- After release, require all three jobs to complete on their first attempt.
  [Reconstruct each selected history](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress.rs#L664-L688)
  by revision and digest. Require one settled `answer-is-one` invocation,
  a passing terminal verdict and a result ID matching the queue row.
  Identify the execution and pointer on failure.
- Name the journey for decisions, leases and claim slots. Two claim slots
  cannot prove that one compute permit was returned. Retain the existing
  [one-permit engine check](../../../../crates/vala/vala-verify/src/engine/tests/worker/recovery.rs#L841-L865),
  [hosted resource check](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_deferred_evidence.rs#L910-L1014)
  and [lost-reply settlement check](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/settlement.rs#L318-L363)
  as complementary proof. Investigate the runtime if a behavioral check fails.

## Integrated acceptance

1. Check the live paths against the [approved ownership and recovery rules](../../../initiatives/verification-engine/design.md#who-makes-each-decision).
   Confirm one Vala engine, one selected history and no active cumulative
   snapshot reader, dual write, independent result retry or dependency on
   a deleted job. Preserve applied migrations, pre-migration refusal tests
   and live in-memory progress callbacks. Record any actual divergence.
2. On one revision, combine existing evidence for a fresh install and
   [unchanged migration rerun](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verification_progress.rs#L81-L119)
   with [direct execution](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_direct_execution.rs#L612),
   [keyed admission](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/admission.rs#L413),
   [restart after selection](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress.rs#L978),
   settlement, [proof before deletion](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/retirement.rs#L476)
   and [authorized and denied reads](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/visibility.rs#L399).
   Recheck changed paths and gaps. Include refusal, cancellation and no
   repeated selected effects. Reuse existing journeys where they cover this.
3. Run the [affected journeys](#journey-coverage) once on the integrated
   candidate. Record the revision, selections, results and any exceptions.
   The [previous Python failure](https://github.com/bohmian-ai/wyrd/actions/runs/52711127720/job/163133656892)
   needs a passing type check. The retirement exception covered that change
   only. Resolve verification failures and report unrelated failures separately.

### Journey coverage

The maintainer selected complete verification journeys for closeout.
The [repository aggregate](../../../../mise.toml#L2388-L2445) spans eight
shards and is outside this packet. Keep existing CI and release requirements.

Start with the entire [server verification target](../../../../crates/wyrd/wyrd-testing/tests/server_verification/main.rs)
using the [focused journey task](../../../../mise.toml#L103-L133).

```sh
mise run dev:journey -- server_verification
```

This covers the real HTTP, worker and storage journeys, including failures,
restarts and retirement. The two credentialed live Operator smokes stay
in their release lane. Cover the affected journeys outside that target too.

| Surface | Complete journeys to cover |
|---|---|
| Rust, Python and TypeScript SDKs | Real-time verification, durable work, deferred evidence, capacity, Verifier building blocks and orchestration, hosted Agent tools, scheduled drift and Operator alerts. Run each affected story with its negative cases. |
| Producers and agent interfaces | Pull-request admission, recovery and delivery in `server_registry`, CLI evidence and approval flows, and [MCP verification](../../../../crates/wyrd/wyrd-mcp/tests/bifrost/mcp/verification.rs). |
| Browser and retained reads | Select the [Board cases](../../../../crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs#L120-L169) for execution details, Verify, scoped reviews and Query export. Include denied reads. |

Preserve each suite's normal server, PostgreSQL and client setup. Select
complete affected stories within the SDK and browser suites. Keep the
focused migration, compute-release, Python typing and changed-doc checks
that journeys alone cannot prove. Follow the [evidence reuse rules](../../../../TESTING.md#which-lane-do-i-run)
to count equivalent integrated runs once. Verify that every intended
selection ran. Empty, skipped or ambiguous results give no credit.

## Completion

The first useful result is a correctly typed Python status that agrees
with retained history. Close the packet when the corrections are verified,
the audit accounts for the retired paths and one integrated evidence record
shows the required journeys passed. No new API, migration or coordinated
runtime switch is planned. Record missing
[build and performance evidence](../../../initiatives/verification-engine/design.md#required-benchmarks)
as unverified. Benchmark execution, optimization, release and deployment
remain separate.
