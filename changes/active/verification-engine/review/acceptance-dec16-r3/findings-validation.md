# Independent validation, acceptance round 3

I rechecked the five [round 2 findings](../acceptance-dec16-r2/findings-validation.md) against the revised steps, proof designs and callers. The [verdict](verdict.md) identifies the candidate. The 18 [earlier closures](../acceptance-dec16-r2/findings-validation.md#prior-closure-checks) still hold.

## FIND-007-3 · REVISED · INCORRECT · VE-10/15/16

TASK-007:46–65 correctly separates the unkeyed server journey from keyed SDK submissions. The server helper at pg_verification_routes.rs:231–246 accepts an absent key. wyrd-client/src/verify/mod.rs:501–525 always supplies one. Waiting for the matching visible terminal version and pair, then deleting conditionally after pending clears, addresses premature removal. Python and TypeScript can use the listed language hooks.

One instruction remains incompatible with TESTING.md:342–385. After keyed submit and wait, TASK-007:52–59 requires each SDK journey in acceptance.md:105–125 to force row removal. The Rust journey would invoke a seventh control. TESTING.md enumerates six shared controls and lists removal under Python and TypeScript. wyrd-testing/src/server.rs:7224–7245 corroborates that split. The Rust method exists at wyrd-testing/src/verification.rs:601–618 and deferred_evidence.rs:504 calls it. That precedent establishes availability only. The Rust guard checks the names of six methods without excluding additional public fixture methods. A passing guard cannot authorize this use.

Keep keyed submit, typed wait, same-ID detail and explicit revoked-client denial in the Rust SDK journey. In the real server selector use the public Rust client to read that server fixture's unkeyed ID after guarded removal and verify selected detail and revoked denial. Keep the held-publication control there, preserve both language-hook journeys and assign actual keyed retention and unkeyed retirement to TASK-009. Update the Rust selector and its acceptance reference together if the name changes. This is a test-boundary correction under settled behavior.

## Confirmed closures

| ID | Independent source and proof check |
|---|---|
| FIND-006-1 | 006.1 drops the sender after commit in completions.rs:220–255. runner.rs:1310–1357,2092–2100 preserves completed status only on Applied. verifier_executions.rs:3102–3116,3201 returns before another group comparison. The stable row, changed-result stale control, zero unbound dispatches and one GroupEnd comparison and dispatch with the preceding result distinguish duplicate work from replay. |
| FIND-007-4 | 007.2 applies observe.ts:109–112,1735–1746 outside the exported EXECUTIONS fragment. Exact lower inclusion and upper exclusion exercise admission time. schemas.ts:304–358 retains pruning and separate ID, binding and finish arguments. experiment.ts:111–115 can still use later parameters for model identities. |
| FIND-009-3 | 009.2 reoffers proof across terms and preserves demand arriving during dispatch. leader.rs:176–181,491–512 can force idle tracks. The claimed worker resolves the proven partition before worker.rs:5867 can return empty, overriding managed/policy.rs:292–328 thresholds only for eligible files. No further commits, leader turnover, a released pin after a no-op, bounded reread and convergence discriminate scheduling from successful reclamation. |
| FIND-009-4 | 009.2 keeps managed/handoff.rs:49–73 strict for ordinary work. For complete proven removal, pinned inputs supply the partition otherwise missing at worker.rs:6535–6542 and publication.rs:1162–1191. The transaction at publication.rs:577–595 accepts a removal set through the pinned Iceberg replace_files.rs action. Empty live partition, protected prior cut, lost reply, unique reconciled snapshot and withheld proof cover successful and refused removal. |
