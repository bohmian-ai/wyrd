# Domain review · acceptance mode

Revision 3 milestone only. Citation-engine f48f35987 WORKING_TREE, untracked packet SHA-256 841d367dea936630bd2461ebc16b8a523fcf434003e8c04d8541acaba6e22f39 excluding review. Source platform-console-spike 2e3712c5b. All checks below are planned. No runtime or TDD result claimed.

TASK-001 §1 covers the audit’s same-document Metrics transition, equal bounds, identical selections with different labels, pending names, Back and transition renders (REQ-026, AC-020). The real board supports both authenticated tenants and response gates. §5’s 23 fields match packages/ui/src/lib/schemas.ts:314–332, including nullable selected summary and computed status. The existing left joins, typed binds, outer condition and direct-entry controls cover selection and paging through observe.ts:327–346,442–462,1735–1793. Grouping consumes returned rows in app/components/RecordTable.tsx:186–199. The board supplies 70/3 direct records and B’s pull generations (identity_ui_e2e.rs:1186–1241). The completed queued control depends on dev:full as specified. TASK-002 §2 can use BrowserSession.principalId (browser-sessions.ts:137–145) through the layout loader. Its scoped storage, render observations and record identity controls cover tenant/viewer changes.

## D1 · EVIDENCE_GAP · TASK-001 §5, lines 299–351

REQ-033, INV-003 and verification-workflow-ui REQ-003 require current parent visibility before expression evaluation and counts. A and B use separate tenants and different Verifier filters. Neither case gives one reader both a readable and a withheld matching parent in one tenant. Rejecting a forbidden field tests grammar. The existing board authority change (board.integration.test.ts:634–648) exercises People. These checks could pass if Verify support reused a broader viewer's counts for the same tenant and applied URL. Oracle enforces parent visibility per caller (vala-bifrost-redux/src/oracle/mod.rs:4662–4668,4744–4765).

Use B's Prompt and Repository in one fixed window with a predicate matching both, first with the full reader then with a fresh principal granted only the Prompt. Reuse the public access fixture. Assert both populations exist first, then only authorized IDs, groups, facet names/counts and both chart totals on the same URL including support refresh. Keep a positive Prompt match. No server changes needed.

## D2 · EVIDENCE_GAP · TASK-002 §2, lines 113–136

REQ-005, AC-003 and AC-028 require sign-out to empty Recent. The named layout DOM test uses a stub loader and null child (tenant-layout.dom.test.tsx:43). A handler attached only to the shell form (tenant-layout.tsx:365–374) would pass a shell sign-out while leaving entries after Account’s independent form (tenant-settings-account.tsx:252–257). Both reach the Account logout action at lines 84–86. Signing back in as the same principal would restore those entries.

Specify both form submissions through the shared logout path. Seed A and B in the same tab, sign out from each entry point in separate trials, then sign back in as the same viewer and check both scopes are empty before opening another record. Keep workspace switching as the retention control. Use the authenticated board for the Account route or wire that child into the planned test.
