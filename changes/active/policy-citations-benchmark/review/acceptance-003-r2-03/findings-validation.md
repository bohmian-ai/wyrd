# TASK-003 · acceptance validation after the second remediation

**ACCEPTANCE_FIX_REQUIRED** for one residual proof gap. The CSV final-window case and repeated-output allocation case now have distinguishing assertions. The refusal and cancellation fixtures still do not select passage policy.

## Subject and evidence

Reviewed the single Wyrd WORKING_TREE at HEAD `f7aedde3cfc531952a18438f234c5457324bf602`. Verified these SHA-256 identities.

| Input | SHA-256 |
|---|---|
| git diff --binary HEAD | `da2706a93d9322cbfc5fba90ed2d825234142543f9e41f97750765c46485ea66` |
| 40 untracked inputs, prior sorted path, NUL and raw digest procedure excluding packet reviews | `bce4b8b0132e09f1dfcf09043a9f66424ae8bc05cda43ea5570c49ce4d3abae4` |
| TASK-001 shared snapshot | `e2c7c2d0ded4f1e9cc5b1f188a53cab6d82514f73c01e79590c083e1a3c05078` |
| [Approved r2](../../spec.md) | `7642e2ab2fe898d7aa506d6a95ad75e38d9a292e37f3bfd2276f43564d7aa721` |
| [TASK-003](../../tasks/TASK-003-citation-precision.md) | `67d122738882a2d5396c7dcb3a8c051fa0ee5da5061472e6c28326c4e402dd36` |

Compared the [prior verdict](../acceptance-003-r2-02/verdict.md) and [validation](../acceptance-003-r2-02/findings-validation.md), its specialist reports and dirty files in /tmp/pc-r2-before03 with this candidate, using HEAD for formerly clean paths. The server library allocator moved to src/test_support/counting_allocator.rs, which the integration test also includes. The allocator delegates unchanged operations to System. The remaining citation changes are test assertions, fixtures and task evidence. The policy registration change belongs to TASK-001. No intervening citation production change or late acceptance review identified.

Applied architecture/wyrd-design.md 2328–2442, design/notes.md 83–88, the connected-proof rules in changes/spec-driven-development.md, maintainer guidance and TESTING.md. The [system](task-review-system.md) and [invariant](task-review-invariant.md) reports cover the affected consumers and ownership transitions. No changed tenant, storage, SDK or production abstraction boundary needs additional specialists.

## Focused execution

Reran TASK-003 commands 5, 6 and 7 in order with WYRD_POSTGRES_COMPOSE_FILE=/tmp/review2-python.yml. The independent log /tmp/pc-r3-val567.log agrees with /tmp/wyrd-life-r3-final.log and /tmp/pc03-all.log.

- **5 · workspace** selected five, two passed. The default lifetime and callback controls passed. The UTF-8 delta was 0 instead of 3,999 bytes. The surviving reader held 0 instead of 88. The pressured read allocated 24,017 bytes beyond projection.
- **6 · workspace-free** selected two, neither passed. A partly delivered ID resolved. The separate 32,768-byte selection returned success with 32,767 bytes left.
- **7 · hosted integration** selected ten, six passed. Restart, grouped reads, explicit comparison, source CSV, compact source responses and allocator calibration passed. Automatic selection, CSV passage, repeated expansion and workspace-free passage stopped on unknown citation_precision. These are declaration failures only. Neither the passage repair nor the subsequent exhaustion branch executed.

Commands 1–4 and 8 retain the prior evidence at unchanged inputs, selectors and owners. Selected/passed counts were 4/2, 5/2, 8/2, 2/1 and 9/1 respectively. The drift control ran with the same System forwarding behavior and unchanged library counter. The Python run had four setup errors and four declaration failures. No production success, broad deferral or performance claim follows. This preserves the pre-implementation history.

## Reconciled coverage matrix

| Scenario and authority | Source, distinguishing assertions and closure | Acceptance |
|---|---|---|
| 1 · R1–3, R8, A1 | FIND-003-1 closure carried forward. verifier/mod.rs 1240–1384 checks declaration sites, defaults, invalid combinations and transforms. Python test_verifier_building_blocks.py 3636–3681 compares immediate and saved claims by ID. Engine tests 2012–2108 reverse supported siblings and fanout through recovery. blocks_agent.rs 1950 onward alternates schema precision. TASK-005 retains connected projection checks. | PASS |
| 2–3 · R5–6, R8, A2–3 | FIND-003-5 closure carried forward. Python 1529–1545 and conftest.py 515–579 use checked-in workspace Cards, independently generated originals and tool-issued IDs. | PASS |
| 2 · R2, R5–7, A3 | FIND-003-2 closure CONFIRMED. pg_citation_index.rs 2785–3037 keeps the original search ID and unique line-3 suffix outside its window. Source accepts and records it. Passage either narrows successfully or repeats the suffix through request eight, checking indexed repairs, saved outcome, inconclusive judgment, one canonical scrubbed rejection and absent accepted fields. Skald loop_runtime.rs 733–754 skips final review, so an original-only resolver at Vala agent.rs 609–618,827–855 would fail. Python 2190–2284 and 3684 onward, blocks_agent.rs 2030–2360 and engine tests 2253–2375 preserve nested, opening, projection, retry, PR and error coverage. | PASS |
| 3 · R4, R6, R8, A2 | FIND-003-3 closure carried forward. Python 2130–2240,2288–2316 covers strict and enabled direct and queued outcomes, errors, spoofing and independent reads. Engine tests 2141–2245 verify thresholds and recovered detail. Server engines.rs 177–201 isolates drift. | PASS |
| 4 · R7, A4 matched work | pg_citation_index.rs 1104–1144,2499–2778 retains calibrated cold, warm and oversized comparisons. Explicit and restart controls passed. Hosted tools.rs 542–565,1054–1067 offload blocking work. Workspace issue and registry emission have synchronous lock scopes. No added production waits. Inspect Scribe and Vault separately at candidate review. | PASS |
| 4 · R7, A4 repeated selection | pg_citation_index.rs 3040–3274 tests compact answers below 16 KiB with 64 KiB available. One long and 128 short selections fit. 128 × 997 bytes exceeds capacity. Three turns bypass review and five permit it. The observer reads the ledger before allocation, detects the deliberately early copy, and requires fitting signals under 2 MiB, no excess or unreserved copy on refusal, no further index work and return to baseline. Recheck thread and allocation shape against implemented consumers. | PASS |
| 4 · R7, A4 issuance and lifetime | pg_citation_index.rs 3146–3240,3277–end compares actual source and passage delivery and settlement in both hosted paths. The owner fixtures measure refusal, rollback and surviving readers without distinguishing the requested policy. | FAIL FIND-003-4 |

## FIND-003-4 · REVISED · EVIDENCE_GAP

Scenario 4, R7 and A4 require passage custody before copying through final owner release. The [invariant report](task-review-invariant.md) is confirmed on this narrower point. At hosted/workspace/tests.rs 2087–2104 and 3247–3271 the same unqualified EvidenceReferences::new() and ordinary short text reads require opposite lifetime behavior. Dropping the default workspace with a live registry must release its charge. Aborting the other workspace with a surviving registry must retain the charge. Neither setup supplies a policy distinction. The UTF-8 and pressure fixtures at 3199–3230 and 3342–3422 and hosted/tools/pg_tests.rs 50–81,1096–1227 likewise use unqualified registries. Hosted tools.rs 224–267 creates the session registry, workspace.rs 1518–1544,1740 onward issues workspace IDs and tools.rs 846–895 dispatches workspace-free emission.

The successful hosted comparisons sample after delivery. Output pressure begins after the read. A passage branch could copy text before a refused emission or release on cancellation while another reader still owns the ID, yet satisfy those comparisons. The generic allocation controls detect these errors only on the path they exercise.

**Smallest correction.** Preserve the source control and existing allocation, rollback and retry assertions. Supply passage policy to the measured workspace and workspace-free sessions through the actual declaration and session path, or exercise those same transitions through hosted passage calls with controlled headroom and a surviving reader. An unsupported declaration can supply the initial RED only if its output actually governs the measured owner. A separate decoded Card or a later inspection instruction cannot select it. Require refusal before copying or publication, prior-ID preservation, refund, retry, once-only UTF-8 charging and release after the last reader. Repeat selections 5–7 with the separately preserved default control. No new policy or production change is requested in this review.

## Convergence

This second remediation closes the final-window and repeated-expansion gaps. The sole remainder is incomplete remediation of the existing policy setup, with no new defect, fix-induced regression or expanded requirement identified. Limit the next pass to that setup and its affected controls. Preserve the other validated rows.
