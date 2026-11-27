---
id: UIPERF-UNOWNED-R3
spec: SPEC-wyrd-ui-refresh
spec_revision: 6
original_task: changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md
status: proposed
---

# Finish the shared bounded Card root read

Opening an exact Card must not first download its entire reverse graph.
Finish the shared root read for all callers, use the existing paged related
read for inbound enumeration, and prove its fixed read budget at the owner.

Reviewed base: 8d670d3c17e74aa1a9c9492cbaae10f3d5079b48.
Reviewed candidate: bc8c0d1a99cc544b947b904b0ab1e3d7c706d629.
Approved spec revision: 6; spec blob ed0578a551feacaa589fa0e16c027f5473281699.
Original task and r2 requirement remain context. The retained finding is
FIND-UIPERF-UNOWNED-1, defined in this directory's findings-validation.md.
FIND-4, FIND-6 and FIND-7 are closed by r3 evidence and need no independent rework.

## Gap and correction boundary

Current default exact reads still call inbound_relationships, whose fetch_all
has no limit. The new UI flag avoids that read for most kinds, but Model/Data
explicitly retain it for Verifier baselines. An SDK reader and a Model/Data
detail reader therefore still pay for the complete reverse graph. The option
is defined independently in HTTP/MCP server types, absent from wyrd-spec and
the SDKs, and the Node UI sends raw HTTP to use it. The new one-source HTTP
test and 1001-source UI test establish opt-in behavior, not a bounded shared
contract or captured root SQL budget.

Authority: the current maintainer ruling, implementation-plan.md hard rule 2,
root AGENTS.md ownership and SDK projection rules, and the expressly applied
maintainer AGENTS.md Testing read-budget rule. The current instruction resolves
the earlier r2 task's instruction to preserve default full-read mechanics.
Do not preserve the conflicting mechanics through another flag or alias.

Correct the existing server exact-read owner and its shared public contract so
the root is bounded for every caller. Remove the parallel omit_inbound path,
including its raw HTTP bypass and competing architecture/docs description.
Reuse cards.related for inbound enumeration and its existing cursor, bounds,
visibility and authorization. Keep contracts in wyrd-spec and project any changed
public shape through the shared client and Rust/Python/TypeScript SDKs and MCP.
Do not solve SDK parity by merely adding the opt-in flag to three more clients.

Trace actual consumers before removing full inbound hydration. In particular,
Model/Data subject sections derive Verifier identities and Data baselines from
inbound refs. Adapt those consumers at their existing owner without silently
dropping later-page baselines, fetching the entire graph on every initial page,
or creating per-row reads. Preserve the complete approved Model/Data evidence
journey through bounded reads. Keep exact identity/UID checks, spec/status/files,
outbound semantics, missing/denied behavior, current visibility, tenant isolation,
cards:read and nonblocking audit behavior. Reuse the completed overlap fix.

The remaining proof gap is part of FIND-1: capture the changed root read's
actual statement budget at two relationship sizes, and provide the required
large-seeded-table EXPLAIN proof for affected root/related reads. Existing
lookup EXPLAIN tests cover another statement; existing related statement-count
tests cover the leaf only. Missing plan proof is not a demonstrated scan bug;
change production SQL/indexes only when the required evidence identifies a defect.

## Observable closure and focused verification

| Existing requirement / finding | Observation | Cheapest sufficient proof |
|---|---|---|
| FIND-1 bounded shared root | Ordinary exact reads with small and more-than-1000 inbound populations have the same bounded root behavior without an opt-in. Exact spec/status/files and UID mismatch behavior remain correct. | Extend the existing real server journey and owner-level StatementCapture at two sizes. Use the existing repository Postgres runner. |
| FIND-1 paged complete relationships | The real UI detail journey reaches every permitted source once through continuation, with bounded payloads and a fixed explicit HTTP budget per page. No per-row reads, replay or artificial error rows. | Adapt the existing 1001-Agent UI journey; retain related SQL cardinality/cursor tests at their owner. Assert numeric budgets, not merely equality between equally expensive pages. |
| FIND-1 affected Model/Data consumers | Opening Model/Data with inbound Verifiers beyond one page stays bounded and preserves actual baseline/evidence access. Missing, denied and hidden inputs preserve existing behavior. | Focused existing subject/detail journey using real server and Postgres; test the consumer behavior, not every shared paging case again. |
| FIND-1 contract parity | Actual Rust, Python, TypeScript and MCP clients observe the same corrected root and related behavior, including an edge/negative path. | Extend focused existing client journeys; reuse SQL paging proof. Authored stubs, typed errors, rustdoc with Errors sections and codegen parity follow repository rules. |
| FIND-1 mandatory read-budget proof | Production root statements stay constant at two data sizes; affected reads use intended indexes on a large seeded table without a sort/full scan as required by the read-budget rule. | StatementCapture and EXPLAIN tests at the SQL/read owner, reusing existing fixtures and captures. Do not add a benchmark or runtime framework. |

Discover exact existing mise selectors and record exact commands/results for
every named test. Use the existing integration route test, SQL lookup pg tests,
UI page/library tests and focused SDK/MCP journeys. Run applicable format/lint,
UI, Python authored-stub/type and generated-output checks for the actual changed
surfaces; no broad gate or full journey suite is required here. Preserve valid
prior evidence where dependencies and source are unchanged.

Update the original task's table for the corrected candidate with HTTP requests,
SQL/Bifrost statements, sequential waves and comparable measured median latency.
Retain honest measured-versus-derived provenance, warm-up/sample details and
candidate correspondence. The existing Repository measurement is accepted;
repeat it only if its production path changes. Keep FIND-6's deferred-version
and root-refusal assertions intact.

No caches, materialized views, new frameworks, synthetic load, benchmark,
unrelated refactor or version-list redesign. FIND-3/-5 remain closed;
FIND-2, UNOWNED-11 and Verify labels remain with UIPERF-VERIFY. Return an
immutable candidate and focused evidence to the maintainer; this record does
not authorize source changes in the review checkout, commit, push or another review.
