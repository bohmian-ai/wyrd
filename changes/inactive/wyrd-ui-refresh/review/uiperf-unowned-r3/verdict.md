# UIPERF-UNOWNED remediation review r3

FIX_REQUIRED

## Immutable subject and authority

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-unowned-r3.
Base: 8d670d3c17e74aa1a9c9492cbaae10f3d5079b48.
Candidate: bc8c0d1a99cc544b947b904b0ab1e3d7c706d629, detached.
Review range: git diff 8d670d3c1 bc8c0d1a9.
The two remediation commits are 259525da113f01e55e1aaf0562b8477d2868a4f9
and bc8c0d1a99cc544b947b904b0ab1e3d7c706d629. The integrated base is context;
unrelated integrated work is not attributed to this task.

Approved contract: SPEC-wyrd-ui-refresh revision 6, status approved, at
changes/active/wyrd-ui-refresh/spec.md; candidate blob
ed0578a551feacaa589fa0e16c027f5473281699.
Original task: changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md.
Closure requirements: review/uiperf-unowned-r2/verdict.md,
findings-validation.md and UIPERF-UNOWNED-R2-finish-bounded-detail-proof.md
under the same change. The original audit is review/ui-performance-audit/UNOWNED.md.

Procedure: the revised skill at
/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md.
Authority includes current maintainer instructions, implementation-plan.md hard
rule 2, root and applicable directory AGENTS.md, changes/spec-driven-development.md,
agent_docs/maintainer-style.md, TESTING.md, and the Card/client/related-read and
security owners in architecture/wyrd-design.md and wyrd-security-posture.md.
The current request expressly applies the read-budget rule in the maintainer
worktree AGENTS.md:203-211, including two-size StatementCapture and large-table
EXPLAIN proof. That paragraph is absent from this candidate's AGENTS.md;
its applicability here comes from the current instruction.

Only FIND-UIPERF-UNOWNED-1, -4, -6 and -7 are closure subjects. FIND-3 and
FIND-5 remain closed. FIND-2, UNOWNED-11 and the Verify label remain assigned
to UIPERF-VERIFY. No benchmark is requested or required.

## Independent coverage and navigation

The orchestrator established the subject and assembled the verdict. A fresh
remediation validator independently checked prior closure, affected callers,
test assertions, measurements, SQL provenance, contracts and execution evidence;
its report is findings-validation.md. A separate contract specialist traced the
material exact-read contract change across HTTP, MCP, shared client, SDKs and
Model/Data consumers, and independently confirmed the retained FIND-1 and its
read-budget proof gap. Its source-backed report was delivered to the validator.
No reviewer validated its own newly discovered blocker; no new finding ID is added.

Separate persistence, recovery, broad repository and abstraction reviewers were
omitted because this delta changes read selection and scheduling, with no new SQL,
write protocol, migration, shared state, cache, materialized view or framework.
The validator retained tenancy, permission, audit, durability and query/index
coverage using prior validated evidence and the affected source paths.

Navigation: server components/cards/routes.rs and service.rs own exact reads;
mcp/cards.rs projects them; wyrd-spec registry contracts and wyrd-client Cards
are the public owners. UI cards.ts/node.ts, RelationshipList, loaders and
detail/+page.server.ts consume those reads; subject-host.ts consumes Model/Data
inbound Verifiers. SQL queries/cards/relationships.rs and lookup.rs own reverse
edges and related pages. Route, MCP github, UI library/page tests and existing
SQL/SDK journeys provide the relevant assertions.

## Reconciled acceptance matrix

| Requirement / prior finding | Implementation and proof | Result |
|---|---|---|
| FIND-1: bounded root and complete paged inbound reads | The new 1001-Agent UI journey verifies bounded opt-in root payload and 21 related pages. Ordinary reads and Model/Data still hydrate all inbound edges. The opt-in contract is server-local and bypasses SDKs. Required changed-root statement capture and applicable EXPLAIN proof are missing. | FAIL; retained FIND-UIPERF-UNOWNED-1 |
| FIND-4: Repository-policy measurements | Task r2 evidence supplies the same GitHub mock fixture, warm-up plus five timed reads, raw samples, medians, HTTP counts, waves and explicitly derived Card statements for selected and non-selected versions. Repository uses its own default full-read loader, so its six-statement count is consistent with source. | PASS; closed |
| FIND-6: overlap independent version and related reads | Host starts header, awaits the shared successful root, then launches panels beside outstanding version history. Deferred-list unit assertion observes both related reads before releasing versions; missing/denied roots start no dependent reads. Recorded five-to-four-wave change supports the correction. | PASS; closed |
| FIND-7: Python lint/type evidence | Task records py:lints and py:typecheck exit 0 at 259525da1. The final commit changes evidence and two UI test files only; it changes no production/Python/dependency code. Candidate-bound carry-forward is adequate. | PASS; closed |
| FIND-3 / FIND-5 prior visibility and MCP negatives | Existing SQL/SDK/MCP visibility and exact-code negative assertions remain intact; the MCP extension preserves the prior assertions. | PASS; carried forward |
| SQL tenancy, bounds and indexes | No new SQL in this remediation. Existing related query and TenantConn/RLS evidence remains valid. The unchanged unbounded root read is excluded from this pass, and missing budget/plan proof remains in FIND-1. | PASS existing related mechanics; FAIL root/proof as above |
| Correctness, audit, durability and proportionality | No additional material regression established. Shared authorization and nonblocking audit remain on the same server owners; exact UID refusal is asserted. No new durable mechanism or framework. Complete baseline behavior must survive the remaining correction. | PASS except FIND-1 |
| Public ownership, parity and focused journeys | New HTTP/MCP flag is not a wyrd-spec contract and has no Rust/Python/TypeScript SDK projection; UI uses raw HTTP. Default and Model/Data reads remain unbounded. | FAIL within FIND-1 |

Supporting migrations under crates/wyrd/wyrd-sql/migrations:
20260601000018_card_relationships.sql:20-26,39-49 establishes tenant-qualified
foreign keys, FORCE RLS and the reverse target index;
20261024000000_flat_card_identity.sql:16-18,35-45 establishes live identity and
source-prefix relationship uniqueness;
20260601000014_card_declaration_operations.sql:85 establishes tenant/UID
uniqueness; 20261111000002_repository_cards.sql:31-33 supports selected-family
lookup. These source facts do not substitute for the newly required EXPLAIN.

## Evidence, limits and convergence

The supplied review-uiperf-unowned-r3-checks.log ends exit 0 and includes
workspace/server Clippy, TypeScript build, UI checking with 172 tests passing,
and codegen checking. It does not contain Python gate execution; the task's
recorded results and unchanged production tree support the separate carry-forward
assessment above. Focused real HTTP, MCP, SQL and UI journey passes are recorded
in the task; their assertions were independently inspected. No claim is made
that those journeys were rerun here. Docker client inspection through mise
reached a permission denial at the Colima socket, preventing real Postgres/server
repetition. The source diff passes git diff --check. No benchmark or synthetic
load was run.

Measured production commit 259525da1 corresponds to the candidate: the final
tail changes only task evidence and two UI test files. The scratch measurement
harness was removed; this does not invalidate the documented functional samples.
The table honestly labels Card statement counts as derived, excluding unchanged
session/version-list and transaction overhead. It is adequate for FIND-4 and
FIND-6, but cannot establish the missing root statement-budget proof.

This third review closes the prior policy-measurement, scheduling and Python
proof gaps. The remaining issue is an incomplete original bounded-read fix
plus its contract/proof consequences, not a new product requirement or a
fix-induced persistence defect. Prior r2 wording preserving full-read semantics
explains the opt-in choice; the current maintainer ruling settles the correction
in favor of a bounded shared root and paged inbound enumeration for every caller.
The added architecture paragraph cannot independently approve a competing
contract. No specification clarification or broader redesign is needed.

Retained finding: FIND-UIPERF-UNOWNED-1, defined in findings-validation.md.
Remediation: UIPERF-UNOWNED-R3-finish-shared-bounded-root.md.
Source and tests remained unchanged; review records are the only workspace edits.
