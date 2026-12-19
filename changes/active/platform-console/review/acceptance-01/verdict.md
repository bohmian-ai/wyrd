# Platform console acceptance review 01

**ACCEPTANCE_FIX_REQUIRED** for each of TASK-001 through TASK-006. No section is released for production edits. This is the first independent review of the proposed tests for [approved revision 3](../../spec.md). The failures below concern proof fitness. A baseline failure at an intended assertion can be useful evidence.

## Reviewed subject

One repository, Wyrd. WORKING_TREE at HEAD `72a548213f7b9a7476c654f0959038dda77a04fe`. The original tree `3c749f7b067f3d2a576795e57ee9b1ee26706a7b` plus the separately requested brand and skill changes forms the dirty baseline `95fb880c4708288bbd06eef5e348078160d38adb`. Direct binary diff to `543bef88502f1c7afe0d044cb2a5d12280f5aabd` has SHA-256 `77563659b7874bbf7fd7c98724140c7fbff9bc0ae26f903840994b5adf5f3377`. All 14 paths are test code or test support. The [handoff](../../acceptance.md) and [six tasks](../../tasks/) bring the packet to `d8ff3b693b018fa8f8986291c68158b8f6aba75b`. Its binary diff from HEAD has SHA-256 `20b9b9f8518aac2ab1a254d203a066a768308a794354bf2b89db0893b34aaba6`. Checked both digests and compared working files, including untracked files, with Git normalization and this report directory excluded.

## Independent assignments

- [Behavior](task-review-behavior.md) covered every task section, inherited journeys, cross-task consumers, controls and superseded expectations.
- [Domain](task-review-domain.md) covered tenancy, credentials, permissions, evidence access and operator isolation.
- [Repository](task-review-repo.md) checked test-only scope, shipped surfaces, browser and read measurements, gates and controls.
- [Systems](task-review-system.md) traced scheduling, delivery, capture, storage and recovery, including state invariants across restart. That assignment covered lifecycle invariants. No additional invariant reviewer was needed. No production abstraction or owner changed in this test diff to warrant separate maintainer review.
- [Independent validation](findings-validation.md) rechecked coverage and all proposals against the frozen source. The retained findings there provide the correction and bypass details for this matrix.

Applied the spec and its incorporated read and billing tables, the architecture kind catalog, security posture, Bifrost accounting and relevant operations guidance, AGENTS.md, TESTING.md, maintainer style and the SDD rules on connected evidence. The SDD file lacks the skill's linked acceptance-integrity and TDD-execution headings. The explicit acceptance-mode instructions govern proof and deferrals here.

## Coverage matrix

The references use section numbers within each original task and the command key in the handoff. Each row rates the whole referenced scope. Positive subcases can be reused at equivalent boundaries. All rows also carry the shared measurement finding FIND-001-3 where applicable.

| Task and original sections | Source, observations and remaining proof | Result and validated references |
| --- | --- | --- |
| 001 §1, §§4–5 · RT-1–3,7 | C1 config.rs:387 catches the wrong HTTPS port. The other HTTPS expectation at :411, effective precedence, authenticated discovery, SDK round trips, quickstarts and shipped images remain open. | FAIL · FIND-001-1 |
| 001 §§2–3,5 · RT-1,4–6, VIS-1 | X router smoke :2529,2562 stops at 401. Y browser sessions :2526 catches key recovery. B :3503 catches the rail width. Human login through the Rust host, request isolation, stale navigation and asset boot still lack complete proof. | FAIL · FIND-001-2 |
| All six · DATA-1, READ-1–3, PERF-1/2, VIS-1, AC-P/I | B :3435 holds requests but encounters raw SQL first. Neither the eight Overview counts nor the Scribe metadata control observes Oracle submissions and release. Missing or extra work, seeded plans, cache states and per-route results need controls at their owners. | FAIL · FIND-001-3 |
| 002 §§1–5 · Q-1–6, STORE-1, AC-2 | B :3480 clicks the seeded ID. B :3435 cannot reject duplicate rows and ignored support. E/X supply retained evidence, approval and dashboard controls. Typed populations, links, polling, pinned actions, correlated traces and Home remain open. | FAIL · FIND-002-1 |
| 003 §§1–2 · REG-1/2, STORE-1/2, AC-3 | C3 lib.rs:101 detects 15 kinds. E declaration :8908 admits Trigger. X semver and file controls do not prove all decoders, projections, promotion rollback, historical access and linked version navigation. | FAIL · FIND-003-1 |
| 003 §3 · REG-3, AC-3 | E/Y tracking :493–587 reaches ordered outputs then demands a recording field on a file page. Assert visibility independently and exercise populated comparison, batching and replacement. | FAIL · FIND-003-2 |
| 004 §1 · WF-1, STORE-1/2, AC-4 | C4 verifier/mod.rs:1212 and E test wire shape. X scheduler setup does not consume the declared binding. | FAIL · FIND-004-1 |
| 004 §§2–3 · WF-1/2, STORE-1 | X fan-out, rotation and revocation cover parts of delivery. Edited targets, retry eligibility, permissions and test-send side effects need connected proof. | FAIL · FIND-004-2 |
| 004 §§4–5 · WF-3 | E pull requests :3578 accepts a table-only reader. X GitHub delivery does not connect a repeated head to pinned judgment and feedback. | FAIL · FIND-004-3 |
| 005 §1 · ADM-1, STORE-1/2, AC-5 | C5 access.rs:443 detects inherited access. E catalog :1832 returns 404 and publication :2920 allows definition-only access. The complete scope and consumer matrix is untested. | FAIL · FIND-005-1 |
| 005 §§2,5–6 · ADM-2/3 | X/Y exercise replica, policy and enrollment cases. Atomic creation, competing claims, credential restrictions and platform response isolation remain open. | FAIL · FIND-005-2 |
| 005 §3 · ADM-4 | Y invocation :4769 refuses before spend. Reservable slots alone cannot establish attributable loss under actual saturation. | FAIL · FIND-005-3 |
| 005 §4 · ADM-2, READ-3 | X principal roles :1856–1914 counts eight routes while only people grow. Missing populated sibling collections, composed budgets and independent refusals. | FAIL · FIND-005-4 |
| 006 §1 · BILL-1, STORE-1, AC-6 | C6 estimate passes. S usage.rs:2045 catches backdating through inventory. Missing writer-to-report lifetimes, positive charges and gap controls. | FAIL · FIND-006-1 |
| 006 §§1–2 · BILL-1/2 | S metadata control passes. Serial X/Y recovery stops at usage.rs:1794 and recovery.rs:127. Original-time delivery, isolation and replay need end-to-end assertions. | FAIL · FIND-006-2 |
| 006 §§3–7 · BILL-2–5, STORE-1, AC-6 | X/Y capacity and scheduled price controls do not establish quota changes, hosted transitions, restart and replay, deletion or local simulator discovery. | FAIL · FIND-006-3 |

## Execution and controls

Reran the focused selectors in [acceptance.md](../../acceptance.md) on the pinned packet. Local logs are `/tmp/pc-review-unit.log` and `/tmp/pc-review-pg.log`. Both migration tests passed in the isolated PostgreSQL lifecycle. The following counts exclude migrations and the browser wrapper.

| Selection | Passed / selected | Observation |
| --- | ---: | --- |
| C1, C3–5, C6 exactly as listed | 3 / 7 | Mixed explicit grants and both estimates passed. The four other assertions failed at the indicated contract differences. |
| E/X/Y server integration subset | 1 / 9 | Overview owner counts passed. Both router checks, Service key, schedule, catalog, report download, Run file page and retained membership failed at the sites above. |
| Y Gateway pressure and every-policy control | 1 / 2 | The ordinary policy control passed. Pressure returned GatewayCaptureStagingFull. |
| S and the two Y recovery repeats, serial | 1 / 4 | Four-statement control passed. Closed-hour measurement was 360,000,000,000 byte-microseconds instead of zero. Outage and WAL retirement assertions failed independently. |
| B three-case filter via the built host and identity_ui_e2e::board_ui_journey | 1 / 3 | Exact WHERE navigation passed. Raw SQL was observed before the POST control. Both desktop rail checks measured 52px against 56px. |

The [primary report](task-review-behavior.md) records the wider E/X/Y and retained browser selections inspected from author logs. Additional same-input evidence in `/tmp/coverage-{sso,uicheck,a11y}.log` shows six provider-auth cases, 302 UI tests and 51 docs pages passing applicable checks. These preserve baseline evidence only. No full integrated run, deployment matrix, live billing or benchmark was attempted.

## Sequence and disposition

**TDD history.** The frozen test delta precedes console runtime edits against the supplied baseline. The separate palette and skill changes already exist there. Earlier browser checks apply only to their tested host and build. This review establishes no prior RED for those separate edits. No late acceptance review of the six production assignments was identified.

**Deferrals.** None accepted. Existing owners can exercise the indicated subcases now. Sections requiring genuinely new entry points still lack pinned executable source, destination, selector, assertions and bypass controls as a set. A future integration join remains open until it consumes the real predecessor output. The missing checks do not establish production defects or require a new product decision.

Return the validated proof corrections to the acceptance author. Keep useful existing controls, resolve conflicting assertions, pin the revised test-only tree and rerun affected selectors with demonstrated controls before renewed independent review. No implementation remediation packet is issued in acceptance mode.

