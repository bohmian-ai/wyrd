# UIPERF-UNOWNED remediation findings validation

Verdict: FIX_REQUIRED

Subject: base `ea8f60ea19f586a800f8f8a9b4e098ac030947d3`, candidate
`a749d7b571dd830fde0ff65a31e956c5dd9c0e4d`. Review used the direct remediation
diff, `git diff ea8f60ea1 a749d7b57`, and affected unchanged consumers.
The candidate remained unchanged throughout review.

Authority: SPEC-wyrd-ui-refresh revision 4; implementation-plan.md maintainer
hard rule 2; applicable AGENTS.md; architecture/wyrd-design.md Card lookup and
Repository listing; architecture/wyrd-security-posture.md resource visibility;
the maintainer's explicit review instructions. Prior findings are in
`changes/active/wyrd-ui-refresh/review/ui-performance-audit/UNOWNED.md`.
The repeated directory in the supplied finding path resolves to that existing
audit file. Only -1, -2, -7, -11 and -15 and the expressly added read contracts
were reviewed. Reassigned audit findings are excluded.

Discovery and validation used separate fresh review contexts. Each retained
finding below received a separate focused source check; none relies on its
discoverer's agreement alone. Role/boundary assignments and the consolidated
coverage matrix are recorded once in verdict.md.

## FIND-UIPERF-UNOWNED-1 — Related panels still have a cutoff and unbounded relations

Classification: INCORRECT. Validation: CONFIRMED. Prior closure: UIPERF-UNOWNED-2
is incomplete.

Requirement: UNOWNED.md:57–65 requires a paged related projection, bounded
relationship and payload reads, and continuation replacing cutoff errors.
The maintainer requires bounded statements and conventional fixes, not merely
fewer HTTP admissions.

Locations, relative to `crates/wyrd/wyrd-server/wyrd-ui`:

- `packages/ui/src/lib/cards.ts:173–200`: lookup truncates refs to 1000;
  `unlooked` produces an error for every omitted ref.
- `packages/ui/src/lib/cards.ts:337–351` and
  `packages/ui/src/lib/verifier.ts:272–284`: UsedBy and RunsOn enumerate the
  root inbound edges without a related-page continuation.
- `packages/ui/src/lib/cards.ts:278–284` and
  `src/routes/t/[tenantKey]/cards/detail/+page.server.ts:80–86`: Agent Prompts
  uses the same truncated batch lookup.
- `crates/wyrd/wyrd-sql/src/queries/cards/lookup.rs:132–139`: inbound
  `jsonb_agg` has no page bound. UsedBy requests this nested projection.

Starting condition and trigger: open a supported Card with more than 1000
related Cards, or a UsedBy source with a large inbound degree. No authority
limits persisted relationship degree to 1000. Expected: one bounded related
page with an explicit continuation, exact version pins and correct visibility.
Actual: the old 50-row cutoff becomes a 1000-row cutoff; subsequent rows become
errors, with no next page. The input count limit does not bound nested inbound
aggregation or the root relationship payload.

Evidence: focused tests cover 0/1/50/51 and duplicate edges, but do not exercise
the replacement cutoff or continuation. A one-statement assertion cannot prove
a bounded relation result. This prevents closure even though batching reduces
the common-case N+1.

Smallest correction: implement the audit's bounded related-row projection and
continuation at the registry owner and consume it in UsedBy, RunsOn and Agent
Prompts. Preserve the ordinary lookup's 1000-entry rejection. Do not replace
truncation with multiple lookup batches in one page load. Test >1000 edges,
high inbound degree, exact pins, scoped visibility and constant per-page HTTP
and statement counts.

## FIND-UIPERF-UNOWNED-2 — Verify does not look up every displayed Verifier

Classification: INCORRECT. Validation: CONFIRMED. Prior closure: UIPERF-UNOWNED-11
is incomplete on Verify; PR members and Repository activity use their returned
row UIDs correctly.

Requirement: UNOWNED.md:152–162 requires a UID-set lookup matching the distinct
Verifiers in returned rows/chart. Refusal may leave a UID unnamed; omission of
a readable displayed Card from the lookup is not refusal.

Locations, relative to the UI root:

- `src/lib/server/support.ts:35–47` derives lookup UIDs only from discovery
  facet values and chart leaders.
- `packages/ui/src/lib/observe.ts:83,1536,1577–1579` bounds facets to 11 values
  and named chart series to three.
- `src/routes/t/[tenantKey]/verify/+page.server.ts:45–47` loads the execution
  list separately, without adding its UIDs to that lookup.
- `src/routes/t/[tenantKey]/verify/+page.svelte:210` supplies that same labels
  map to RecordTable; `packages/ui/src/lib/components/RecordTable.svelte:376–377`
  renders a shortened UID for missing names.

Starting condition and trigger: at least 12 Verifiers have executions in range;
a recent visible execution belongs to a low-count Verifier outside the top
11 facet values and top three chart series. Expected: the readable Verifier is
included in the single bounded matching lookup and its name is displayed.
Actual: its Card is never requested, so the execution row displays a raw UID.
The task explicitly acknowledges this limit at UIPERF-UNOWNED.md:70–71.

Evidence: the >200 unrelated-Verifier integration case proves independence
from registry listing order. It does not prove coverage of a displayed
low-frequency Verifier outside discovery ranking caps.

Smallest correction: include distinct visible-list UIDs with facet/chart UIDs
in the matching lookup for initial load, list navigation and refresh. Preserve
support reuse and the bounded one-lookup target. Pin the exact UID set and the
displayed name in a regression crossing discovery rank limits. This does not
reopen the separately assigned list/discovery composition finding -16.

## FIND-UIPERF-UNOWNED-3 — Inbound lookup bypasses source Card visibility

Classification: VIOLATION. Validation: CONFIRMED. This is an applicable invariant
of the expressly added lookup surface, not a reassigned audit finding.

Requirement: architecture/wyrd-security-posture.md:1048–1053 requires visibility
before result construction and indistinguishable inaccessible objects;
architecture/wyrd-design.md:3356–3359 omits unreadable Cards from lookup.
The scoped Card authorization owner states that scopes apply before result
construction (`components/cards/routes.rs:1004–1010`).

Locations:

- `crates/wyrd/wyrd-sql/src/queries/cards/lookup.rs:111–113` applies the caller's
  visibility only to the matched target Card.
- The same file at 132–139 aggregates all live reverse sources' kind, name,
  version and UID without applying source visibility.
- `crates/wyrd/wyrd-server/src/components/cards/lookup.rs:126–133` returns those
  refs without another visibility check.

Starting condition and trigger: a principal has `cards:read` scoped only to
Prompt P, and an unreadable Agent A points at P. Call lookup for P with
`include_inbound=true`. Expected: no identity of unreadable A is disclosed.
Actual: A's exact identity is returned even though directly looking up A omits
it. Tenant RLS remains intact; this is a resource-scope disclosure within a
tenant, not a cross-tenant claim.

Evidence: existing principal_roles.rs lookup journey requests inbound results
around 1629–1658 but its readable targets have empty inbound-source fixtures.
It cannot detect this disclosure. Existing point-read hydration has similar
behavior; that does not authorize the newly shipped lookup to violate the
same visibility boundary, and this finding does not reopen every old caller.

Smallest correction: apply existing caller Card visibility to reverse-source
rows within the same lookup statement. Preserve tenant binding, deduplication,
exact pins and one-statement behavior. Add a real-server journey with visible
target, unreadable linked source, exact/family scoped readers and an authorized
reader who still receives the permitted sources.

## FIND-UIPERF-UNOWNED-4 — Mandatory latency evidence is incomplete

Classification: EVIDENCE_GAP. Validation: CONFIRMED, narrowly.

Requirement: the maintainer explicitly requires a credible before/after table
including measured median latency for this performance remediation. A target
may be disputed only with measured evidence that it worsens latency.

Location: `changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md:84–104`.

The table and raw samples consistently give medians for Repository index,
GitHub integration, Declare and inventory page 2. However, related panels
(-2), Verify/PR/activity labels (-11) and Account Settings (-15) say “not
measured”; Agent Prompts has no corresponding measured row. Verify adds a
sequential wave without a measurement of its effect. Measurements of the
four other flows do not establish those paths' latency outcomes.

Expected proof: representative before/after medians for these distinct affected
flows, with comparable fixtures and methodology, counts and sequential waves.
Actual proof: request/statement estimates and unit pins, but no latency
measurements for these assigned flows. This is missing proof, not a claim that
all such paths are slower or that profile sharing is incorrect.

Smallest correction: measure the missing representative flows against the base
and corrected candidate, recording warm-up/sample method, medians, HTTP and
statement counts, and waves. Use focused functional measurements, not a new
benchmark framework or lane. No production change is demanded solely for
this gap. Removing the scratch measurement file is not itself a defect;
the review infers no obligation to retain that file.

## FIND-UIPERF-UNOWNED-5 — MCP lookup negative contracts are not pinned

Classification: EVIDENCE_GAP. Validation: CONFIRMED.

Requirement: the maintainer explicitly requires lookup `cards:read`, the
1000-entry stable error and journeys on every shipped surface. AGENTS.md
testing rule 1 requires real journeys covering edge and negative flows.

Location: `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/github.rs:319–339`.

The positive MCP lookup uses an administrator, an exact ref and a missing ref.
The >1000 check passes for any transport failure or any `is_error` result;
it does not assert `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE`. There is no
MCP lookup invocation proving denial without Card read or scoped UID omission.
Shared discovery tests at discovery.rs:748–759 check Bifrost tools; the
connectivity negative case at connectivity.rs:600–608 invokes a test probe.
Neither supplies the missing lookup-specific assertions.

Starting condition and trigger: an MCP client sends 1001 entries, has no Card
read grant, or requests a mixture of readable and hidden UIDs. Expected proof:
the exact limit/RBAC errors and omission semantics through the real MCP
transport. Actual proof: a wrong generic failure can pass, and the other
negative paths are not exercised on this surface. Rust/Python/TypeScript
coverage cannot substitute for the MCP journey. No production authorization
defect is asserted by this finding.

Smallest correction: extend the existing real MCP journey to pin the exact
limit code, `WYRD_PERMISSION_403_DENIED_RBAC` without Card read, and scoped UID
omission. Keep the existing positive assertions and server/Postgres boundary.

## Rejected proposal and execution limits

The proposed connection-permission defect on declared Repository rows was
REJECTED. architecture/wyrd-design.md:3245–3247 expressly exposes derived
`status.repository.full_name`; the existing Repository status projection does
so without connection administration. The new listing contract at 3367–3378
restricts undeclared installation inventory while allowing this metadata for
readable declared families. Changing that behavior would contradict its owner.

The supplied checks log ends `exit 0` and records workspace/server Clippy,
TypeScript build, UI checks with 170 passing tests and generated-output parity.
The task separately records focused SQL and real SDK/MCP/UI journey passes.
Those runtime passes were not independently repeated: `mise exec -- pnpm
--version` and `mise exec -- docker version` fail before tool execution because
mise cannot write its trust symlink under the read-only
`/home/thorrester/.local/state/mise/trusted-configs` directory. The maintainer
explicitly permits source inspection and supplied evidence in this case.
Missing Python lint/typecheck and dedicated N-API-check entries are disclosed
verification limits, not additional retained findings. No benchmark was run
or required. No source, test, contract or Git configuration was changed.
