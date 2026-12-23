# UIPERF-UNOWNED r4 findings validation

Verdict: FIX_REQUIRED. FIND-UIPERF-UNOWNED-1 remains open only for a required root statement-budget assertion. No production defect is retained.

## Subject and scope

- Base: b6cbc5f3cbd6f17716c85a9dae07aa028c4f7afd.
- Candidate: d10625b2efdbe8027558796d76889fe3414a72b5.
- Prior reviewed candidate: bc8c0d1a99cc544b947b904b0ab1e3d7c706d629.
- Approved SPEC-wyrd-ui-refresh revision 6, blob ed0578a551feacaa589fa0e16c027f5473281699.
- Original task: changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md; closure requirement: review/uiperf-unowned-r3/UIPERF-UNOWNED-R3-finish-shared-bounded-root.md, amended by the five applicable 2026-11-26 maintainer rulings.

The prior-to-candidate diff contains integrated change-branch work. The cumulative base-to-candidate diff isolates the task remainder; candidate parents are cec476b4c and b6cbc5f3c. Task changes a71d0e441 and da1b9fd9e correspond to outbound-only roots and the keyset/intake follow-up. No further change to the Card SQL, Card service, or Data consumer occurs between da1b9fd9e and this candidate. Broader merge changes are not reassigned to this task.

Only FIND-1 closure and affected paths are reviewed. FIND-3, -4, -5, -6 and -7 retain prior closure; no material regression was found. UNOWNED-5 and -11 belong to the separate PR review generations ruling. No benchmark was run.

## Closure evidence

The navigation path is wyrd-spec Relationships → shared Card client → HTTP/MCP Card read owners → tenant SQL and immutable-blob hydration → UI root and paged related consumers. The related SQL owner, its sole writer and migration, declaration's existing-Card check, and both storage completion producers were included. Assertions and recorded executions were checked separately from implementation summaries.

- **All Card roots: implementation closed.** wyrd-spec/src/envelope.rs:427-439 owns the outbound-only shape. components/cards/service.rs:117-217 removes inbound reads from UID, exact-reference and latest reads; hydrate_card:492-549 preserves immutable identity, files and status. The unbounded inbound_relationships function and omit_inbound option are absent from production and SDK code. Remaining inbound_refs fields belong to approved lookup previews. HTTP/MCP use the shared audited owners; node.ts uses the SDK again. Rust/Python/TypeScript principal-roles journeys assert empty Prompt relationships and the Agent's exact outbound Prompt, while MCP github and verification journeys assert absence of inbound keys and obtain reverse sources through related.
- **Data consumer: closed.** subject-host.ts:37-79 follows every Verifier-filtered related cursor and preserves refusal. overview.ts:459-502 chunks UIDs into 50 per drift read, merges raw rows, orders newest first and slices to 30 before decoding requirements. ui-pages.test.ts:2704-2770 checks 1,020 Verifiers over 21 cursor pages, 21 bounded drift reads, no other calls, late-page results among the newest 30 raw rows (60 decoded windows), and later-page denial without partial results. Model remains subject-UID based. Existing real Model/Data page journeys remain the connected consumer proof.
- **UI request budget: closed.** ui-pages.integration.test.ts:1666-1727 drives the real SDK/server/browser path with 1,001 Agents. It asserts exactly one unflagged root and one inbound related request on each cursor page, exactly four Card requests on every one of 21 pages, root payload below 4,096 bytes, and all 1,001 sources exactly once.
- **Related SQL/index: closed.** The separate persistent-data review confirms the tenant-bound keyset query, source identity writer/backfill, replacement index, live by-reference semantics and intake attribution. lookup.rs:818-1065 pins related pages to one captured statement across small and large populations. card_read_and_verifier_pages_probe_their_indexes:1159-1283 asserts actual production plans: 20,000 Cards; 1,121 and 10,000 edges; first and continuation Verifier pages each use one card_relationships_inbound_page scan returning 51 rows, with no Sort, Incremental Sort or Seq Scan. This is actual plan proof, not index-existence inference.
- **Migration/writer invariants: closed.** migrations/20261126070000_card_relationship_source_identity.sql backfills the three source identity columns from the tenant-qualified source Card, makes them NOT NULL, and creates the tenant/target/source-identity/UID page index. relationships.rs:69-113 sets the immutable source identity in the one INSERT owner. The replacement index preserves the former target index's tenant/target prefix, including lookup previews and delete-time inbound existence checks. TenantConn and forced RLS remain the boundary. Existing tenant-qualified relationship foreign keys and RLS are in 20260601000018_card_relationships.sql; flat identity and relationship uniqueness are in 20261024000000_flat_card_identity.sql.
- **By-reference/declaration: closed.** get.rs:26-33 uses the live partial-index predicate; get_card_by_ref and find_card_by_ref share it. The live-row test at lookup.rs:1294 onward checks live resolution despite a failed predecessor, expired-by-ref absence and UID readability. Declaration's existing resolve_existing path uses find_card_by_ref; recorded route and authoring journeys preserve declaration/replay behavior. cards_identity_unique in 20261024000000_flat_card_identity.sql accounts for removal of space.
- **Intake attribution: closed.** service.rs:3017-3054 records card.attribution. storage/routes.rs:264-310 gets the same creation attribution through one tenant-scoped UID lookup before recording the completion fact. The added read is a write-path primary-key read, allowed by the explicit ruling. pg_card_declaration_route.rs:card_reconciler_recovers_after_storage_retry checks successful late completion and exactly one intake inventory row with both declaring principal IDs. Audit caller accountability and Scribe conflict handling stay unchanged.

No cache, materialized view, framework or alternate durable workflow is introduced. Changed public shape ownership, generated TypeScript projection, authored Python types, WyrdError returns and changed fallible-item Errors documentation were inspected; no new contract blocker is retained.

## FIND-UIPERF-UNOWNED-1 — Root statement budget is not pinned numerically

Classification: EVIDENCE_GAP. Validation: CONFIRMED by a separate focused source check. This is the residual proof part of the existing finding, not a new finding or a claim that the implementation issues too many statements.

Authority: AGENTS.md Testing read-budget rule requires a StatementCapture test pinning each changed read's statement count at two sizes; the r3 remediation requires the changed root's captured budget, and the current request explicitly requires tests that actually assert the target.

Location: crates/wyrd/wyrd-server/tests/integration/pg_card_declaration_route.rs:6044-6163, card_read_statements_do_not_grow_with_referencing_cards. Its read closure executes by-reference and by-UID together, discards capture labels at line 6111, and asserts only that the resulting SQL vectors are equal between one and 1,001 referring Agents at line 6149. The no-inbound-query assertion at 6150-6155 and response-shape assertions are useful and correct. There is no numeric, nonempty or per-route count assertion elsewhere covering these roots.

Starting condition and trigger: either root read gains an unnecessary fixed query, or the handler capture stops collecting statements. The existing test still passes when both cardinalities execute the same extra work, and even when both captures are empty. It therefore proves degree independence but cannot pin the claimed five Card-data SELECT budget or detect a fixed latency regression. The task's derived five-statement claim is plausible from source, but the mandatory executable assertion is missing.

Smallest correction: extend this existing test to assert the explicit documented numeric budget separately for each root route at one and 1,001 sources, using the existing capture and excluding transaction/auth overhead consistently. Preserve the equality, semantic and no-inbound assertions. No production change, new harness, index, benchmark or repeated full journey suite is needed. Record the exact focused execution result and align the existing task's budget provenance with what the assertion measures.

Existing focused runner:

    mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E 'test(=pg_card_declaration_route::card_read_statements_do_not_grow_with_referencing_cards)'

## Measurement and execution limits

The original task retains the requested HTTP/SQL/Bifrost/wave/median table and warm-up/five-sample provenance. The r3 table and follow-up report measured page medians on a71d0e441 and da1b9fd9e, with unchanged 7-request/4-wave Card pages and 5-request/2-wave Account Settings. Root costs are described as five derived Card-data SELECTs; related pages are one captured SELECT and Data drift reads are batched by 50. The follow-up honestly labels its before 10,000-edge plan as derived and its after plans as measured. The small median increases are disclosed, not used to dispute the mandated bounded plan. The tables are credible as measured-versus-derived records, but do not substitute for the missing root count assertion.

The supplied review-uiperf-unowned-r4-checks.log ends exit 0. It records workspace/server Clippy, TypeScript build/checks, UI checks with 194 passing tests, and codegen parity. Recorded task evidence supplies focused SQL, server, SDK, MCP and browser executions; these are not claimed as rerun here. Python lint/type results remain task-recorded evidence, absent from the supplied final log. Docker access in this review environment is denied at the Colima socket, preventing repository-Postgres reruns. Cumulative git diff --check passes. Source and tests remain unchanged.

Convergence: the shared-root implementation, consumer adaptation, index-range correction and completion attribution now satisfy the settled behavioral scope. The only remaining correction is the existing root test's required numeric budget assertion and its execution evidence. Previously closed findings stay closed.
