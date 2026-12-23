# TASK-005-R3 independent validation

Recommended verdict: **PASS**. FIND-TASK-005-2 closes. All eight original
findings are closed; no new blocking finding or remediation task is proposed.

## Immutable subject and correspondence

- Base/prior committed candidate: `2461eb4c8bd63fa960c3633ee1ce826a5a5cd581`.
- Candidate: `e4267375016073e74462c74babf1c6be0b6b669a`.
- Original cumulative base: `512b8cbbab58d2043be9fb2c37a1506756d6d189`.
- Actual inspected diff: `git diff 2461eb4c8 e42673750`, containing the combined
  R2 and R3 work in eighteen files.

R2 was previously reviewed as an uncommitted 2,922-file snapshot, fingerprint
`60c579e6df0c5b59c2c95ee054a083b6facead217980ded9f3f7b6f401816edd`.
That snapshot has no commit or source archive. This report does not pretend
there is a standalone R3 Git range or claim byte-for-byte reconstruction of
that snapshot. I established correspondence through the combined committed
diff, current owners and assertions, prior validated rows, and the R2/R3
execution records. The carried R2 source/citation/recording paths were checked
against the integrated candidate rather than trusted from commit descriptions.

The original TASK-005 was read at the candidate. The prior verdict, validation
and R3 remediation remain at
`../task-005-r2-working-2461eb4c8-20261126/`. Relevant implementation, fixtures,
docs, Cargo inputs, architecture and TASK-005 match candidate HEAD; unrelated
dirty workflow/spec/TESTING/mise.lock changes are preserved and are not silently
substituted for the reviewed behavior. No reviewed source was modified.

## Authority and independent coverage

Read the assigned R3 task and prior source-backed closure records, current
task-review workflow, root and relevant nested contributor rules, testing and
maintainer/Rust/error/agent-surface guidance, committed approved REQ-013–016,
Artifact inspection and hosted-capacity architecture. CodeGraph preceded source
tracing. The approved spec in the candidate is revision 9; task labels preserve
revision 10's historical assignment. The maintainer decisions remain explicit:
Agent-only Artifact tools; accepted authority through the deadline with grants
revoked for the next run; exact saved mappings for consumed and engine-created
attachment slots. No repeat approval or new scope is inferred.

This is one fresh independent remediation reviewer checking closure, the
changed owners/callers, proof and the preserved seams. No extra specialist is
required: R3 completes the already-reviewed selection/citation/retained-charge
handoff, without a new lifecycle owner, deployment topology, security boundary,
persisted representation or decoder dependency. Prior independent R2 resource
and domain coverage remains applicable after the integrated source checks
below. No new finding needs separate source validation.

## Reconciled closure matrix

This is the R3 verdict's coverage matrix. Unaffected original discovery,
verified download/no-overwrite, deferred-CI publication, source authority and
format support retain their prior source-backed proof.

| Finding / assigned requirement and scenario | Candidate implementation and actual proof inspected | Result |
| --- | --- | --- |
| FIND-1, -3, -4, -5, -8; original assignment | Schema/GIF disposal/cursor ceilings/PDF-TIFF visual support and retention limitation behavior carry forward. The combined diff adds necessary reference projection and resource ownership, without replacing those readers or narrowing their earlier journey assertions. | PASS — prior closures remain valid. |
| FIND-2; REQ-016; scenarios 1/4/6 and R3 | `Invocation::open` passes Selected's mutable charge through common `cite` before `Delivered::keep`. `cite` grows that charge by each actual ID length before copying the ID for image, table and text. New owner test drives all three twice, checks exact charge growth and separate stored citations, retry after refusal, and release. Root reran this test and both retained-lifetime tests, 3/3 passed. | PASS — CLOSED. |
| FIND-2 capacity/refusal; R3 | `Workspace::issue` charges stored Citation independently. On emit=false it shrinks that charge; `EvidenceReferences::issue_with` never inserts or advances the ID. `cite` returns typed Busy before ToolOutput construction; existing dispatch observes that typed cause and halts the session. The exact reference-stage pressure test plus existing real hosted Busy/no-image test establish the producer/consumer seam. | PASS — no uncharged returned ID or content delivery on refusal. |
| FIND-6; REQ-015; scenario 6 | The committed foreign-tenant journey still creates tenant B's real principal/gateway/Mcp/Verifier and has B's hosted model attempt A's handle. It asserts external_source, that B's model was asked, and absence of cells/text markers/images. Same-attempt positive and later-run refusal remain. | PASS — prior R2 closure reconfirmed. |
| FIND-7; REQ-015–016; scenarios 1/2/5 | Common image/table/text references retain the same selected locators and exact-original admission. The saved-citation journey accepts plot crop, CSV row and attachment line under distinct slots, reloads recorded details, resolves exact Card/version/UID/path and preserves declared judge input. R3 adds charging to that shared issuance path without changing reference identity or location semantics. | PASS — prior R2 closure preserved; affected journey rerun is recorded passing. |
| FIND-7 saved evidence and approved attachment supplement | Direct execution partitions declared and added evidence; queued execution leaves added evidence for the same StoredOutput builder. Optional evidence is merged by InputResolver without replacing declared names; historical output without the key keeps the old path. Current combined diff matches the prior reviewed producer/consumer correction. | PASS — recorded identity remains resolvable using existing asynchronous owners. |

## FIND-TASK-005-2 closure and root-cause correction

**Disposition: CLOSED.** The R2 finding was that selection accounting sealed
the returned payload before later citation emission added strings. R3 changes
that shared handoff, rather than adding another image/table reserve:

1. `hosted/tools.rs:777–784` keeps the selection's content charge mutable,
   passes it to `cite`, and transfers it to `Delivered` only after successful
   finalization.
2. `cite` at `:817–865` selects image, row or text reference fields through one
   path. Its emit callback calls `charge.try_grow(id.len())` before
   `id.to_owned()`. Insufficient capacity returns false and then Busy.
3. `hosted/workspace.rs:1331–1347` keeps accounting for the distinct stored
   Citation. It rolls that accounting back when emit declines.
   `EvidenceReferences::issue_with` at `vala-verify/src/blocks/tools.rs:485–497`
   only pushes the Citation when emit succeeds. Failed emission therefore
   neither stores the failed reference nor consumes its suffix.
4. Text's `REFERENCE_BYTES` still bounds serialized result size, but
   `hosted/inspection.rs:497–498` removes that allowance from the retained
   content charge. Text IDs now grow the same charge as image/table IDs, so
   the new rule does not double count them.
5. The successful complete charge moves into the existing attempt-owned
   Delivered guard. Failure returns before ToolOutput is built; the existing
   typed Busy/halt path prevents model delivery. Existing final capped
   serialization continues to enforce the separate per-call result byte cap.

The new `citable_results_charge_their_returned_references` test at
`hosted/tools/pg_tests.rs:797–970` drives the real cite/workspace/ledger owners
for a cropped image, a table and text. Each is read twice. It observes actual
returned ID lengths, exact content-charge growth, total ledger usage including
one stored Citation per ID, fresh references and zero usage after the session
drops. Its pressure branch permits one stored Citation but not the emitted ID;
it asserts Busy, no ID in the content, rollback of stored-Citation bytes,
successful retry beginning at suffix 1 and complete release.

These assertions cross the formerly untested postprocessing boundary. They
would detect both omitted IDs and the former text double-counting behavior.
They are not merely tests that a counter or result exists.

## Proof boundary and executed checks

Root independently executed the following on the candidate through the
repository Postgres wrapper:

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'cargo nextest run --locked -p wyrd-server --lib -E "test(=verification::hosted::tools::pg_tests::citable_results_charge_their_returned_references) | test(=verification::hosted::tools::pg_tests::opened_content_stays_charged_until_the_session_drops) | test(=verification::hosted::inspection::tests::selections_charge_working_memory_and_returned_content)"'
```

Result: **3 passed**, 722 skipped, exit 0; nextest run
`43c8ebc2-e5fb-4fc4-9e4a-78166322c803`. Postgres and mailpit became healthy.
This is fresh root execution evidence, not an execution I performed.

The candidate TASK-005 records the same three library tests, two focused
integration tests (`artifacts_open_refused_capacity_sends_no_image` and
`citations_must_locate_pinned_evidence`), and the affected saved-citation Python
journey passing. I inspected their assertions and the R2 carried evidence:
nine Artifact journeys, five details-reader journeys and 103 focused Rust
tests. No fresh integration/Python/docs execution is claimed by this review.

A whole Agent run was not forced to exhaust capacity at precisely the ID
allocation. This is not a blocking gap: the exact owner test proves that
failure, current open/dispatch source proves the typed Busy exits before
delivery, and the real hosted capacity-negative test proves the same Busy
consumer sends no image. Requiring artificial memory pressure between these
stages would add scaffolding without covering a different mechanism.

No historical RED is required. The Python journey's first attempt did not
start because test Postgres was unavailable; its successful retry supplies
behavioral proof. That setup attempt is not a behavioral RED or evidence of an
unresolved production failure. Source/assertion review does not claim a deeper
container-startup diagnosis.

Candidate evidence records fmt, lints and diff whitespace checks passing.
The full `docs:check`, including its commit-relative generated-output check,
is now recorded passing on the commit. The former uncommitted drift limit is
therefore closed. No new benchmark, broad suite or dependency gate is added
to this bounded remediation.

## Convergence and limits

Earlier rounds corrected source and returned-content lifetimes, PDF admission,
visual/tabular citation consumers and exact persisted provenance. R3 completes
the remaining shared accounting handoff with a common rule and focused proof.
This is closure of the original cause, not a round-limit PASS or a waiver.
All stable findings are closed and no remediation remains.

The disclosed PDF whole-page/XLSX sheet locator precision and historical output
behavior remain as previously assessed; no new coordinate or locator contract
is introduced. The fresh reviewer did not write implementation, run Cargo or
start another reviewer. Only this report was written. Root must recheck HEAD
and source immutability before delivering the final verdict.
