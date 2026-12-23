# TASK-002 — FIX_REQUIRED

Fixed candidate: `5f1b600a656332403d2a8639998e25a6105d8c71`.
Base: `12c424aeb439ed209a5df845d7bf772ad8410486`.

## Subject, authority and independent review

Supplied approved contract: spec revision 8, REQ-010 and REQ-013. Original task:
`../../tasks/TASK-002-agent-tool-sources.md`. Reviewed the complete base-to-candidate
diff, with governing root/nested AGENTS, spec-driven workflow, maintainer style,
TESTING, Wyrd design, security and relevant Bifrost ownership.

The initial tentative BLOCKED assessment for HEAD movement was withdrawn after
verifying unchanged implementation and identical supplied contract/evidence
fingerprints. The later `97925bd36` only commits the supplied spec/task bytes.
See [subject](subject.md) for correspondence and immutable fingerprints; the
implementation candidate was not retargeted. The coordinator changed no source,
task, spec, architecture, commit or branch during review.

| Independent role | Assigned boundary and report |
|---|---|
| behavior-rev | Complete requirement/scenario/assertion coverage, selection, dispatch, media provider/journal/session flow, reuse and remaining invariants; [behavior](task-review-behavior.md) |
| domain-rev | Permissions, exact UID, accepted authority, tenancy, credentials, revocation, audit and provenance; [domain](task-review-domain.md) |
| repo-rev | Public contracts, SDK wiring, generated projections, docs, tier rules and Rust items; [repo](task-review-repo.md) |
| system-rev | Attempt/recovery, resource reuse, cancellation/failure, added/moved waits and performance; [system](task-review-system.md) |
| Fresh ponytail-rev | Independent source validation of every proposal and complete coverage/proof reconciliation; [validation](findings-validation.md) |

The validator's additional performance-evidence proposal received a separate
independent source check by system-rev; [performance validation](performance-validation.md)
confirms it. No reviewer validated its own new finding. Separate invariant and
maintainer reviewers were unnecessary: primary/system/repo explicitly cover
lifecycle/shared-state invariants and owner/reuse/maintainability; no new
coordination protocol or separate SQL/storage design was introduced. All selected
reports are present and boundary coverage was independently reconciled.

## Reconciled acceptance matrix

Full source locations, assertions, diagnoses and minimal correction boundaries
are retained once in [findings-validation](findings-validation.md). PASS below
applies only to the stated bounded claim.

| Existing obligation/scenario | Implementation and proof | Result |
|---|---|---|
| REQ-010 / 1 source wire/basic authoring | AgentSpec/ToolSource and authoring owners; source/scope contract selectors freshly pass | PASS basic form; FAIL FIND-5/6 public types/language journeys |
| REQ-010 / 2 union/narrowing/collision | AgentSpec::selected, McpSelection and hosted union/collision assertions | FAIL FIND-2 compatible exact-source union |
| REQ-010 / 2 latest Active/exact version/within-attempt hold | HostedTools::pinned and registered-discovery v1/v2/catalog journeys | PASS ordinary binding; FAIL FIND-4 replacement identity seam |
| REQ-010 / 2 later attempts/recovered execution | AgentExecutor and engine attempt lifecycle; no executable same-execution transition | FAIL FIND-8 evidence |
| REQ-010 / 4 permission, audit and revocation | Typed scope, accepted Caller, audit owner, deletion/refusal assertions | PASS ordinary exact/All/denial; FAIL FIND-4 substituted registration |
| REQ-010 / 4 tenancy/credentials/workspaces/limits | Tenant-bound integration owner and shared workspace/dispatch; inspected C6/C9 and predecessor assertions | PASS bounded controls except FIND-4 |
| REQ-013 / 1 local/public dispatch | Shared internal domain handlers, authenticated public MCP, C2 result equivalence/no-self-request assertions | PASS scoped read path; extra-login absence structural |
| REQ-013 / 1–2 reuse/failure propagation | Per-attempt discovery, tenant/UID cache, scoped timeout/cancellation and shared errors | PASS structural mapping and existing owner assertions |
| REQ-013 / 3 mixed typed content | Hosted remote Chat fixture and bound internal test; native provider selectors freshly pass | FAIL FIND-1 text loss; image serialization covered |
| REQ-013 / 3 journal/session/bridge | Typed media retention, JSON bridge descriptor, session conversion and request builder | PASS journal retention/explicit bridge limit; FAIL FIND-3 continued exchange |
| REQ-013 / 4 typed evidence across SDKs | Shared Dispatch records/digest/count; C6/C8 assertions | FAIL FIND-4/5/6 identity and public projection/proof |
| REQ-013 / 5 measurement and hot-path acceptance | Official readers confirm diagnostic smoke A/B; added/moved wait mapping in system report | FAIL FIND-9 mandatory full clean review evidence |
| Mandatory repository rules | Existing owners/layers retained; changed item and SDK proof rules | FAIL FIND-6/7; other reported gates retain execution limits |

## Findings and required follow-up

Nine retained findings: **FIND-TASK-002-1 through FIND-TASK-002-9**. These comprise
four behavior defects, missing public type exports, language/recovery/performance
evidence gaps, and mandatory Rust item documentation. The exact-UID replacement
defect can send arguments to a replacement endpoint while authorizing and recording
the previous UID. Existing green tests omit the relevant counterexample.

One cohesive remediation task:
[TASK-002-R1-content-identity-and-proof.md](TASK-002-R1-content-identity-and-proof.md).
It corrects existing owners and specifies focused closure proof without adding
new product behavior. No implementation is started by this review.

Revision 8 and current maintainer steering settle per-attempt binding. Stale
architecture Agent/recovery wording and original task metadata/scenario text need
bounded owner alignment to that approved behavior, preserving existing evidence.
This is not a new design choice or a reason to restore cross-attempt pinning.

## Verification and process limits

Behavioral verification: **FAIL** for the retained defects and required proof
gaps. TDD compliance: **VIOLATED (partial)** as disclosed and independently
reconciled. Contract/executor/SDK and later identity/pinning/collision work lacked
consistent valid pre-production RED. Later mutation checks and review reruns do
not repair test-first history. No retroactive RED or production churn is required.

Fresh coordinator execution: four existing tests passed (two media/provider-session,
two source/exact-scope contracts); exact commands and run IDs are in
[verification](verification.md). Broader C1–C9 and fmt/lints/deps/codegen results
are inherited implementation evidence with the disclosed candidate/staleness
limits, not fresh review executions. No full journey suite or benchmark was run.
System independently read the existing smoke records with the official reader.
No measured performance regression is alleged by FIND-9.

No previous review closure or unsuccessful remediation round exists for this
task candidate. Findings need focused closure and affected-path verification;
another full discovery audit is not required merely because remediation occurs.

The remediation handoff received a bounded independent comprehension pass from
domain-rev after authoring. It found the problem, owner boundaries, preserved
invariants, closure observations and maintainer action understandable, with no
unsupported obligation. This pass did not grant implementation acceptance.
Final source and supplied-document fingerprint checks matched the initial
subject; `git diff --check` passed.
