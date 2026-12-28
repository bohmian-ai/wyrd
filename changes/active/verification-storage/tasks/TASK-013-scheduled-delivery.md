---
id: TASK-013
kind: implementation
status: complete
spec: SPEC-verification-storage
spec_revision: 2
requirements: [REQ-001, REQ-005, REQ-009, REQ-010, REQ-012, REQ-015]
depends_on: [TASK-002, TASK-003, TASK-004]
---

# Deliver one scheduled verdict while publication catches up

[The selected schedule case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/admission.rs#L286)
already proves the frozen window, cursor and terminal publication.
Complete [the handoff to Operator](../design/notes.md#5-deliver-the-scheduled-verdict-independently-of-publication)
through the existing scheduler, settlement, publisher and delivery owner.
Keep reaction attempts separate from verification history. Apply
[shared proof](TASK-001-hosted-restart.md#shared-proof).

## Execution record

Tested tree: the commit that adds this record, from `9d8a850b1`. The
scheduler, settlement, publisher and dispatch queue already served the
selected queue, so no production code changed. The binding, receivers and
provider assertions of the ordinary Operator case now live in
`pg_operator_delivery/selected.rs`, where the selected journey reuses them.
`VerificationFixture::executions` reads whichever queue its server serves.
After the journeys passed, Clippy found the live smoke futures too large, so
`Delivery::boot_on` now boxes its boot. That changes no behavior, and the
journeys were not repeated for it.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification 'test(=pg_operator_delivery::failed_verdict_fans_out_to_every_provider_independently) or test(=pg_operator_delivery::selected::failed_verdict_reaches_every_provider_before_it_is_published)'` | 2 passed: selected store 13.1 s, ordinary store 33.8 s |
| `mise exec -- cargo clippy --locked -p wyrd-testing --lib --test server_verification -- -D warnings` | passed |
| `mise run fmt:check`, `mise run check:deps`, `mise run check:tenant-isolation`, `mise exec -- git diff --check` | passed |
| `mise run lint:workspace:governance` | failed on the base's own `examples/quickstarts/rust/Cargo.toml`, which lacks `[lints] workspace = true`; it reports nothing in this change |

The ordinary case ran because its setup and assertions moved. The selected
case first failed in the test itself, which looked for the result ID inside
`result`. Inspection serves it at the top level as `result_id`.

Limits:

- Engine outcomes are scripted, as in the ordinary case. The real scheduler,
  claim, selected history, settlement, publisher and Operator worker run.
  The [schedule case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/admission.rs#L286)
  owns real Drift judgment of a frozen window. It was not rerun.
- The fixture ages each due occurrence by the scheduler's 30-second claim
  delay instead of waiting it out. The ordinary case waits.
- As in 004, a held lifecycle version is acknowledged to the publisher and
  kept from Scribe. The lost-acknowledgement path stays with 003.
- The final comparison needs the rate-limited dispatch still waiting out its
  90-second `Retry-After`. The whole case takes 13 seconds.
- Workspace `lints` was not run, by maintainer instruction.

## Acceptance

1. **REQ-001, 005, 009, 010.** Use the due binding in
   [failed_verdict_fans_out_to_every_provider_independently](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_operator_delivery.rs#L773)
   with the selected store and real scheduler. Delay lifecycle visibility
   independently of history as in 004. Hold the terminal lifecycle through
   item 2. Require a completed live result while SQL lacks that result ID.
   An unrelated prior row cannot satisfy either observation.

   **Evidence.** `failed_verdict_reaches_every_provider_before_it_is_published`
   asserts `selects_progress()` and starts with an earlier failure of the same
   Verifier, published in full. The due execution's running version is
   published before its verdict exists, so only its end is withheld.
   Inspection then serves it completed and failed with its own result ID.
   Public SQL as the administrator shows exactly the earlier result and this
   execution still `running` with no result or verdict. `execution_history`
   shows only the earlier output. Publishing early, or matching the earlier
   row, fails these comparisons.
2. **REQ-009, 012, 015.** In the same journey keep a failing destination
   beside a successful one. Before release, require both receiver requests
   and their independent success and failure states for that execution.
   Release publication and require the same result ID and verdict in SQL.
   Another tick must leave one occurrence, unchanged report and dispatch
   identities, and no repeated judgment or duplicate delivery. Reuse the
   existing retry cases and 003's lost-acknowledgement proof.

   **Evidence.** Before release the same case checks all six receivers: three
   delivered, two failed and one awaiting its retry, with each request's
   credential, target and stable identity. Delivery that waited for
   publication would time out here. After release SQL shows the inspected
   result ID and verdict, and history shows the output. A later occurrence of
   another Service is then scheduled, judged and delivered by the same
   runtime, which proves another pass ran. Three executions and three
   judgments exist in total, with a fourth scripted outcome left to expose a
   repeat. The first execution's whole queue row, inspection, details and
   dispatch rows are unchanged, and the only new request is the later one.

Select the single affected `server_verification` Operator case with local
receivers. Keep ordinary coverage. Reuse the schedule case unless changed.
No live notification credentials.
