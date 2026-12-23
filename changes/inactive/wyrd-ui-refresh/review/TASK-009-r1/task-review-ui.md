# TASK-009 UI and query boundary review

Subject: base `0fcf7c6daae6c28d482b2894379af68d754213e8`, candidate `e3fb240b8c18d4b3b57ec0656d9abf701f8060d0`. Scope: REQ-031 Settings panel, S01b browser proof, mock fidelity, and the mandatory route/query audit. No proposed blocking findings in this boundary.

Authority: approved spec revision 4; TASK-009; implementation-plan.md, Orchestrator decisions and Maintainer hard rules; repository AGENTS.md; revised task-review skill and workflow/testing documents in the maintainer worktree; local wyrd-ui skill, SvelteKit architecture reference, and brand/DESIGN.md. No nested AGENTS.md exists under the server UI. The security posture's Tenant and data isolation section assigns expiration writes to the tenant permission and keeps declaration/deployment ownership on the server.

## Navigation and ownership

`settings/(admin)/+layout.svelte` adds the Data expiration link to the existing Settings navigation. `expiration/+page.server.ts:21` reads the tenant list through the existing admin `read` and BrowserSession API owner; actions at lines 42–58 use the same owner's `act` and `call`. `expiration/+page.svelte` displays server-owned policy, effective horizon and declaration bounds, formats timestamps, and submits native forms. Browser credentials are not serialized into page data. The HTTP owner is `wyrd-server/src/bifrost/expiration.rs`; the only policy SQL owner is `vala-sql/src/queries/table_expiration.rs`.

## Mock and visible behavior

The approved mock has no expiration page. The explicit maintainer ruling in implementation-plan.md:399–404 replaces it with the existing Secrets list pattern: one row per expirable table, policy, effective horizon and inline set/clear. The production page follows that ruling. It reuses the Settings shell, pagehead, tablewrap, Pill, app-input, app-control, stable problem and success notice conventions. The policy/minimum/default/effective values are supplied by the server rather than recomputed by the browser. Deployment-owned rows expose no mutation forms. Empty, denied and other upstream problem paths are distinct from populated success.

The Secrets mock source and production Secrets source were inspected as the pattern reference. The task's recorded differences are absence of the Secrets Active/Revoked strip and inline controls. Active/Revoked counts do not describe expiration policy state, while inline set/clear is expressly required by the ruling. The new page does not omit any expiration-specific mock element. No additional unruled difference was found.

All four supplied screenshots were visually inspected: expiration-expiration-light-1280.png, expiration-expiration-dark-1280.png, expiration-expiration-light-390.png, expiration-expiration-dark-390.png in `/home/thorrester/.cache/wyrd-task009/shots/`. Both modes preserve structure and controls. At 390 pixels the labeled, keyboard-reachable table scrolls horizontally rather than compressing the controls. These are supplied execution artifacts, not screenshots regenerated during review.

## Independent query audit

There is one new policy-reading route, `/t/[tenantKey]/settings/expiration`. The touched admin shell adds navigation only; its existing layout reads principal counts and roles, not Bifrost data. There is no Bifrost OLAP query on this route. Counts below distinguish policy data statements from transaction setup/control and from shared authentication work.

| Trigger | BFF calls into Bifrost | Policy SQL data statements | Transaction boundaries |
|---|---|---|---|
| Navigate from an existing Settings page | One GET `/v1/bifrost/expiration` | One SELECT joining active registrations and optional policies | One TenantConn, then rollback on drop |
| Direct full page load | Same one GET | Same one SELECT | Same |
| Set an accepted horizon | One PUT to the table policy endpoint, followed by the native form response's one list GET | One registration/policy SELECT with `FOR UPDATE OF t`, one UPSERT, one list SELECT: three total | Write transaction commits, list transaction rolls back |
| Clear an accepted policy | One DELETE to the table policy endpoint, followed by one list GET | One registration/policy SELECT with `FOR UPDATE OF t`, one DELETE, one list SELECT: three total | Same |
| Server refusal after a registered table is resolved, such as amount zero or retained declaration | One mutation call and the rendered page's list GET | One registration SELECT and one list SELECT; no mutation | Refused write rolls back; list rolls back |
| BFF validation refusal before calling the server | No mutation call; one list GET when HTML is rendered | One list SELECT | Read transaction only |
| Principal lacking read/write permission | Attempted endpoint calls are refused before policy SQL | Zero policy data statements | No policy TenantConn |

`list_registered:29–47` is one left join, with explicit `t.data_tenant_id = $1`, active status, tenant equality on the joined policy, and SQL ordering. It does not loop over tables. The handler at `expiration.rs:99–140` projects declaration metadata in memory without another read. Mutations use `get_registered:57–77` and `put:87–121` or `clear:130–140`, then commit; the preliminary lock is a correctness boundary, not an independent read that can safely run concurrently with the write. The later list reflects the completed mutation and cannot run concurrently with it.

TenantConn adds a transaction-local tenant-binding SELECT and BEGIN as one protocol message per transaction, followed by COMMIT or ROLLBACK. Thus a list has two SELECT statements if tenant setup is counted, plus BEGIN/ROLLBACK; a successful mutation and its list have five SELECT/DML statements including two tenant bindings, plus two BEGIN and two terminal statements. These fixed setup costs are separate from the one/three policy data statements above. Session resolution, tenant membership/identity and the three parallel Settings sidebar reads are existing shared non-Bifrost operations, outside the policy query counts.

No fan-out/N+1, duplicate same-table/range read, missing tenant predicate, application-side aggregate, inexact aggregate, or independently parallelizable policy read was found. Time-range/partition pruning and aggregate exactness do not apply to this Postgres policy inventory: it reads no event/time-series table and computes no aggregate. No added policy read reaches the Oracle query endpoint.

The regression test at `ui-pages.integration.test.ts:4557–4573` records the production BFF's upstream calls and asserts exactly one list GET for both navigation and direct load, excluding any `/v1/query` call. This is an existing query-count regression test, not a missing one. It pins the BFF request count; the SQL count above is independently traced from the handler/query implementation. Set and clear are exercised in the same browser test, while their request counts are source-audited rather than independently asserted by that test.

## Behavioral evidence and limits

The browser test at `ui-pages.integration.test.ts:4537–4627` uses the real server fixture and repository Postgres, registers a dataset over HTTP, starts the production BFF with a transparent recording hop, signs in in Chromium, navigates from Settings, sets a horizon through the rendered form and checks durable state through HTTP, verifies stable refusals and unchanged policy, checks an unauthorized page and direct action, and clears through the rendered button. The hop forwards the server response rather than fabricating it. The task records this focused journey as passed. The assertions and fixture connection were inspected; a test name or mocked loader is not being substituted for the delivered journey.

The task also records `mise run ui:check` and `mise run codegen:check` passing in its final verification. No historical per-scenario RED is required under the revised workflow.

Fresh runtime verification was unavailable: both `mise exec -- pnpm --version` and `mise exec -- docker info --format '{{.ServerVersion}}'` fail during mise configuration handling because this sandbox cannot create its trusted-config symlink under `/home/thorrester/.local/state/mise`. This is an environment limit, not a product finding. No production source or test was edited. HEAD remained the stated candidate after inspection.
