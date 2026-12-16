# ACCEPTANCE_READY

Revision 4 planning acceptance, citation-engine WORKING_TREE at f48f359877830303c9468ed8de91a173066cd519, verified packet SHA-256 299d7dd817c90b0061c1eeb837b94ddff85a092ae54f428745c8649368d6c985 excluding review. Spike source at 2e3712c5bb076bae572a68610d93b67b437ddbdf. Paths below start in crates/wyrd/wyrd-server.

**FIND-TASK-002-1 closes at planning level.** TASK-002 step 1, lines 117–165 covers revision 4 REQ-034 and AC-028 under the approved Account-only decision. Use the A login portion of humanInA before adding B, since the full helper signs into both (wyrd-ui/app/lib/board.integration.test.ts:575–589). The existing document control at lines 602–615 pins enumeration to Account.

Revoking B in an isolated copy leaves the original choice and cookie available. The required selected B GET with upstream 401 before redirect excludes the absent-cookie shortcut. Cookie deletion, B login without B records, continued A access and removal of the stale choice check the outcome (wyrd-ui/app/lib/server/auth/browser-sessions.ts:330–371 and app/routes/tenant-settings-account.tsx:61–88). The separate expiry control ages the database row and requires 401 (tests/integration/pg_browser_sessions.rs:373–390).

The proxy already closes over each request entry when forwarding the response (board.integration.test.ts:28–54). spike-checks.md:36–43,99–108 permits isolated status capture and retains one TASK-001 callback and field at integration. No additional recorder or Rust owner is required.

Carry forward the eight passing rows in the [prior matrix](../rev4-spike-acceptance/findings-validation.md#closure-matrix) and [prior scope](../rev4-spike-acceptance/verdict.md). The [switch gap](../rev4-spike-acceptance/switch-validation.md) is resolved. No tests ran and no implementation or TDD history was assessed.
