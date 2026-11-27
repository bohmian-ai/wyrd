# UIPERF-UNOWNED remediation review r2

FIX_REQUIRED

## Subject and authority

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-unowned-r2.
Base: a749d7b571dd830fde0ff65a31e956c5dd9c0e4d.
Candidate: f6d660ef23f6b7adf23f892394db78e2e770d0d3, detached.
Review range: git diff a749d7b57 f6d660ef2. Own implementation commits are
f4df7d8856442cfb8f92e0d26f520cea6aa6fa19,
50d501c8968a2463ff6a1c197e8c421bbfc6eecd, and
f6d660ef23f6b7adf23f892394db78e2e770d0d3.
Merge 28f5adf2f873d9ad03fe040697fa297b63b27701 brings integrated work;
that unrelated implementation was not attributed to this remediation.

The candidate carries approved spec revision 5. Revision 6 is available on
change/wyrd-ui-refresh at d5c1a5f50ff6e893c25f5b6ba5c636ddf3801a22;
its spec delta adds the approved verifier_ref result-row ruling. That ruling
and the maintainer's explicit review instructions govern this review without
changing the candidate. FIND-UIPERF-UNOWNED-2, UNOWNED-11 and the Verify-label
part of UNOWNED-16 are excluded and assigned to UIPERF-VERIFY. The added
UNOWNED-6 scope is only Repository policy's selected binding count and removal
of its extra exact read, not the separately owned version-list redesign.

Procedure: maintainer's revised wyrd-task-review/SKILL.md in the
wyrd-ui-refresh worktree. Other authority: root and applicable SQL/SDK/docs
AGENTS.md; changes/spec-driven-development.md; agent_docs/index.md and relevant
topic guides; TESTING.md; Card lookup, related Cards and Repository owners in
architecture/wyrd-design.md; resource visibility, tenant binding and audit in
architecture/wyrd-security-posture.md; implementation-plan.md hard rule 2.
Original task: changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md.
Prior evidence: review/ui-performance-audit/UNOWNED.md and all three
review/uiperf-unowned-r1 records within this change packet.

## Independent assignments and navigation

The orchestrator established identities, collected execution limits and
assembled this verdict. A fresh remediation validator checked prior closure,
UI consumers, every shipped client surface, assertions, performance evidence,
repository rules and coverage; it owns findings-validation.md. A separate
domain reviewer checked new persistent SQL, tenant capabilities, resource
visibility, cursor/order bounds, indexes, authorization/audit and Repository
status. A separate focused validator checked the proposed sequential-wave
finding and missing Repository-policy measurement. The domain reviewer
independently confirmed the remaining root-payload defect. The remediation
validator independently confirmed the Python-gate evidence gap.

Separate broad repository, lifecycle/recovery and abstraction reviews were
omitted: this is a focused read remediation with no new write protocol,
recovery topology, cache, materialized view or framework. Applicable contract,
error, projection and maintainability rules remained with the validator;
tenant/audit/persistence rules remained with the domain reviewer.

Navigation: wyrd-spec registry/lookup.rs and envelope.rs own contracts;
wyrd-client Cards owns client calls; server components/cards/lookup.rs owns
new reads; wyrd-sql queries/cards/lookup.rs and repository.rs own SQL;
server mcp/cards.rs owns MCP projection. Python state wrappers/public stubs
and TS native/cards.rs/public wrappers project these contracts. UI cards.ts,
verifier.ts, repositories.ts and detail/+page.server.ts consume them. SQL pg
tests, principal_roles/repository_declaration SDK journeys, the MCP github
journey, and UI library/page unit and integration tests provide proof.

## Reconciled acceptance matrix

| Assigned requirement / scenario | Implementation and proof | Result |
|---|---|---|
| FIND-1: bounded related page, exact pins, continuation, no per-row reads | lookup.rs related_cards and pg every-page helper pin one statement on every page across 1001 relations; boundary cases 0/1/50/51, duplicates, kinds and exact versions; UI real journey carries cursor through HTTP. The preceding exact-root response still hydrates all inbound relationships through service.rs and relationships.rs. | FAIL: FIND-UIPERF-UNOWNED-1 |
| FIND-3: inbound source visibility | lookup and related apply visibility to root, result and nested sources; scoped SQL tests and real Rust/Python/TS journeys omit hidden sources and roots. TenantConn/RLS remains authoritative. | PASS |
| FIND-4: mandatory before/after performance evidence | Task's r2 table supplies credible medians/raw samples for UsedBy, RunsOn, Agent Prompts and Account Settings. The newly assigned non-selected Repository-policy path expressly remains unmeasured. | FAIL: FIND-UIPERF-UNOWNED-4, now only the human-added policy scope |
| FIND-5: MCP negative contracts | Existing real MCP github journey now asserts exact 1001-entry limit code, exact no-read RBAC denial, scoped lookup omission and related omission, plus positive related result. | PASS |
| UNOWNED-6 Repository policy selected binding count | status.repository.selected_bindings is computed with selected version in repository_status; UI uses it without a second exact read. SDK journeys pin counts 1, 2, 0 and older-version selected count 2; UI pins one exact request and Node/MCP agreement. | PASS implementation; measurement gap above |
| Minimum sequential dependencies | Related request is independent of version history after successful root authorization; host awaits all CardHeader work before starting it. Five measured waves do not establish a minimum. | FAIL: FIND-UIPERF-UNOWNED-6 |
| HTTP/Rust/Python/TS/MCP contract ownership and journeys | wyrd-spec-owned types, thin SDK/MCP projections, typed errors, rustdoc including Errors sections; actual shipped surfaces exercise related positive and denial/visibility paths. Shared paging is tested at SQL owner, with real UI cursor transport. No demand to repeat every shared case in each SDK. | PASS, subject to Python gate below |
| New SQL bounded, tenant/visibility scoped, index-backed | One execute per related page, outer/nested 50+1 limits, exact keyset cursor. Existing migrations cited below support identity, UID, source and reverse edges. | PASS new SQL; root response excluded from this pass |
| No correctness, audit, durability or user-journey regression; proportionality | No new state protocol or caches; authorization uses existing read grant and nonblocking audit owner. No further material regression validated. Root refusal must remain before dependent reads when scheduling is corrected. | PASS except retained findings |
| Required Python authored-stub lint/type checks | Neither supplied log nor task evidence records py:lints or py:typecheck passing. Local attempts fail before checks because of environment setup restrictions. | FAIL evidence: FIND-UIPERF-UNOWNED-7 |
| Reassigned Verify label work | Own commit diff adds no leftover Verifier-label lookup; existing unchanged lookup code remains for other callers. | PASS exclusion |

New related SQL uses TenantConn and existing RLS. Supporting migrations under
crates/wyrd/wyrd-sql/migrations are
20260601000018_card_relationships.sql:20-26,39-49 (tenant FKs, FORCE RLS and
reverse target index), 20261024000000_flat_card_identity.sql:16-18,35-45
(live exact identity and source-prefix relationship uniqueness), and
20260601000014_card_declaration_operations.sql:85 (tenant/UID uniqueness).
20261111000002_repository_cards.sql:31-33 supports the selected-family join.
The cursor compares and orders the same kind/name/version/UID tuple, and every
page reapplies current visibility. No new migration is needed for these reads.

Derived Card SQL counts are accepted as explicitly labelled structural
estimates, not whole-request captures: the production related query performs
one execute and the pg test captures exactly one statement on every page.
This is sufficient provenance for the related per-page target. Authentication,
session and transaction overhead are not represented as measured zero. It does
not prove the whole root payload is bounded or that the wave schedule is minimal.

## Execution evidence and limits

The supplied review-uiperf-unowned-r2-checks.log ends exit 0 and records Rust
workspace/server Clippy, TypeScript build, UI checks with 171 passing tests,
and codegen parity. Focused SQL, SDK, MCP and UI journey passes are recorded
in the candidate task; their assertions were independently inspected. Those
Postgres journeys were not repeated here: mise exec -- docker version reaches
the client but access to the Colima Docker socket is denied.

mise run py:lints and mise run py:typecheck both failed before checker
execution on the read-only default uv cache. Retrying with a writable /tmp
cache passed that step but dependency downloads failed with denied DNS/network
access. Thus neither required gate is confirmed passing. This records an
evidence gap, not a demonstrated Python source failure. No benchmark or
synthetic load was run or requested.

## Closure and convergence

FIND-3 and FIND-5 are closed. The new related endpoint fixes the earlier cutoff
and bounds its own projection, but FIND-1 remains incomplete because the same
journey still reads the full reverse graph first. Original FIND-4's requested
related/Account medians are supplied; only the newly assigned Repository-policy
measurement remains. FIND-2 is reassigned, not waived or counted here.

This is the second unsuccessful remediation round. The root payload is an
incomplete original fix; the host scheduling issue is a missed affected-path
performance defect; the policy measurement follows explicit scope expansion;
Python checks are missing mandatory execution proof. No fix-induced correctness
or tenancy regression was confirmed. The next bounded scope is to finish the
existing read path and scheduling, then supply the policy median and Python
gate results. It does not require another architecture or broader audit.

Validated findings: FIND-UIPERF-UNOWNED-1, -4, -6 and -7, defined once in
findings-validation.md. Remediation:
UIPERF-UNOWNED-R2-finish-bounded-detail-proof.md.
