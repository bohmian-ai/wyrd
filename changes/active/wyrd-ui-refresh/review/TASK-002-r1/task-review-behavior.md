# TASK-002 behavior review

Subject: candidate 59e35a34bc2f88e560a353f49bd48d4a43dc16e4; cumulative comparison `git diff 7a875f1fb 59e35a34b`. Approved SPEC-wyrd-ui-refresh revision 4. Original task: changes/active/wyrd-ui-refresh/tasks/TASK-002-observe.md. Candidate source was not edited.

## Scope and authority

Reviewed REQ-001, REQ-005 and REQ-030 independently of the task's scenarios: navigation, URL selection and investigation handoff, section isolation, real saved-dashboard consumption, CardSummary projection, role-name correction, maintainability and connected proof. Mock fidelity and SQL/query/tenancy inspection have separately assigned boundaries; their conclusions are not presumed here.

Read the revised review skill, TESTING.md, changes/implementation-execution.md, changes/spec-driven-development.md and current implementation-plan.md from the maintainer-designated wyrd-ui-refresh worktree. Applied the standing mock rule, proportionality ruling and current behavioral-proof workflow. The named 2026-11-26 TASK-002 no-mock decision was absent from the current plan inspected; this report does not invent its meaning. Also consulted root and SQL/Python/TypeScript AGENTS.md, the UI skill, maintainer style, Rust and agent-surface guidance, the architecture authority map, Card reads, browser-session and saved-analytics access sections. Historical per-scenario RED instructions were not used as acceptance requirements.

Navigation: tenant shell -> Observe Overview page/server load -> loadObserveOverview -> existing nodeExecutor -> tenant SDK/Bifrost/Card owners; readOverview/writeOverview/fromOverview/toOverview own URL translation. Save action -> overviewDashboard -> existing act/call -> POST /analytics/assets -> real dashboard editor and analytics execution. summary_from_row owns description projection; insert_role now requires validated RoleRef. No added durable state or coordination protocol was found in this scope.

## Behavioral coverage supplied for the final matrix

- REQ-001 / S04a: tenant shell changes the Observe destination and retains section selection. Signal and dashboard layouts replace disabled Overview with navigation and remove GenAI. Browser assertions cover tab names, current rail item, real existing signal routes, light/dark and 320/390/768/1000/1440 viewport overflow. Strict visual fidelity remains the separate mock boundary.
- REQ-005 / S01a-S01b: real OTLP seeding, SDK executor and WyrdTestServer seam assert ten unique roots despite nested spans/retried export, two errors, 20 percent, pooled p50 100 ms, environment filtering, child-Service root selection and foreign-tenant absence. Each portable chart query is rerun against the real owner and compared with its displayed rows. Percentile exactness and query completeness remain the SQL boundary.
- REQ-005 / S02a: unit URL round trips cover defaults, invalid preset fallback, absolute bounds, Service/environment clauses and signal-to-Overview return. The browser journey changes filters, reloads, goes Back, brushes, opens real Traces/Logs/Metrics, opens the exact failed trace and checks exact Service href. Open in Query executes the chart SQL and returns. Query readQuery recovers the absolute picker range from ISO $1/$2 handed-off binds, so omission of separate from/to URL fields is not a lost-range defect.
- REQ-005 / S02b: unit assertions cover independent denied/error states, readable trace sections, missing signals, all-denied and empty states. The real scoped-key browser journey proves traces remain available while logs and metrics are refused with stable codes. nodeExecutor settles expected Wyrd failures per read. Unchanged existing signal owners remain in use.
- REQ-005 / S03a: production browser -> actual shared analytics API/Postgres -> TS SDK reads the persisted three-panel dashboard; viewer execution returns three populated panels and Requests totals nine under the selected population. Browser editing stores revision 2; built-in Overview still reads ten; exactly one dashboard exists. Unit assertions additionally cover exact portable SQL/binding correspondence, default variables/range, single create POST, redirect and malformed-range refusal without telemetry reads. No copy endpoint or provenance requirement is invented for this built-in view.
- REQ-030 / S04a: CardSummary.description is added to the pure contract, same-row server projection, generated TS interface, Python getter and authored stub, with Rust re-export unchanged. Rust/Python/TypeScript real-server tests assert Service description and Model absence. Architecture records the projection. Role insertion requires validated RoleRef, and affected writers construct it; the TypeScript journey asserts stable refusal for a hyphenated public role, fixture-side refusal and successful valid-key exchange. No changed handler introduces a new durable workflow.

## Proposed findings for independent validation

### BEH-1 — Available Service descriptions disappear after the first registry page

Classification: INCORRECT. Authority: REQ-001/REQ-005 mock fidelity and the 2026-11-25 maintainer ruling explicitly requiring the Service description line, projected by CardSummary from the same list read.

Locations: crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts:1359-1366; crates/wyrd/wyrd-sql/src/queries/cards/list.rs:117; crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/observe/overview/+page@[tenantKey].svelte:269.

Starting conditions and trigger: a tenant has more than 200 readable historical Service Card versions, including a described current version registered after the first 200; only that current version needs to report telemetry. Open Overview, including with its Service selected.

Expected: the visible row retains its server-available Service description. Actual: the loader requests an unrelated first page of every Service version, ordered oldest-first, and ignores its continuation cursor. The current version is omitted from descriptions, so the page renders only its version. This occurs even when Overview shows a single row and its selected Service is known. The loader comment explicitly acknowledges the loss. Existing projection journeys list named Services and therefore do not cover this consumer failure.

Consequence: a normal versioned registry loses the approved human-readable Service identification for newly deployed versions. This is available authorized server data, not an allowed mock-only datum.

Smallest correction boundary: keep description projection at the existing Card read owner and make the bounded registry read resolve the visible/selected Service identities rather than the oldest unrelated versions. Preserve current authorization and bounded concurrent reads; do not introduce per-row reads or fetch every historical page. Add focused consumer proof with more than one registry page and a described observed version outside the first page, asserting its rendered description and bounded query/read count.

### BEH-2 — Permanent test names contain task identifiers

Classification: VIOLATION. Authority: agent_docs/rust.md, Permanent code only: never reference plans, tasks, task IDs, reviews or agents in code, comments or test names; root AGENTS.md also forbids citing tasks in code.

Locations: crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts:1714,1741,1789,1865; crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-library.integration.test.ts:680; crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts:742.

Trigger and actual behavior: all six new Overview tests have a TASK-002 prefix. Their permanent test identity depends on a transient packet identifier, explicitly forbidden by repository authority. This is a bounded mandatory documentation/naming correction, not a request to restructure the tests.

Smallest correction: remove the task identifier from the six names and update exact command selectors in evidence. Preserve every assertion and runner boundary. Source inspection proves closure; rerun the narrow renamed selectors to keep their evidence usable. No production changes or historical RED proof are needed.

## Verification evidence and limits

Inspected actual assertions in ui-pages.test.ts, ui-library.integration.test.ts and ui-pages.integration.test.ts, seedOverview, SDK description journeys and principal-roles.test.ts, together with task execution records. The task records focused TASK-002 browser/seam passes, UI check with 163 tests and real Observe journeys; later two-file run records 69/70 with every TASK-002 assertion passing. The known development lifecycle timeout and isolated pass remain orchestrator closeout context, not a TASK-002 product finding.

An independent focused Vitest attempt through mise failed before test execution because mise could not write its trusted-config symlink under the read-only home state directory. No behavioral failure or pass was claimed. The caller separately reported a redirected mise attempt blocked before Vitest by pnpm store setup. Per the supplied environment instruction, these are setup limits. The supplied lint log ends exit 0. No build cache, production source, test or configuration was edited, and no benchmark, broad suite, commit or push was run. HEAD recheck remained the candidate identity above.

Proposed conclusion for this scope: FIX_REQUIRED pending independent validation of BEH-1 and BEH-2 and reconciliation with the separate boundary reports.

## Focused validation of the BEH-2 same-cause extension

Independently inspected the cumulative diff after validation requested a bounded extension. All seven cited comments are candidate-added: ui-library.integration.test.ts:689,692 prefix their behavioral prose with S01a and S01b; ui-pages.integration.test.ts:754,763,856,893,907 prefix it with S02a, S01a/S01b, S03a, S02b and S04a. These identifiers refer directly to the task packet's scenarios rather than explaining executable behavior. The Permanent code only rule forbids references to plans and tasks in comments, and root AGENTS.md likewise forbids citing plans or tasks in code. Confirmed the same-cause extension: remove only these added packet/scenario prefixes while retaining the useful behavioral prose. No new finding or product requirement, source/test edits, or broader rereview results from this check.
