---
review_id: task-003-01
task: TASK-003
spec: SPEC-platform-console
spec_revision: 4
base: 843fad2544f2a46d2985239cdc0ee0a676304418
candidate: c2afaab98c2096e02f17ac2dc46a1d09dc6ef847
tested_revision: cd68f55c93707503ebabcc3409458bf8ea755df2
verdict: FIX_REQUIRED
---

# TASK-003 candidate verdict

**FIX_REQUIRED.** The candidate establishes a Rust-served Account SPA and working password entry. Clean packaging, session transitions, entry failure handling and narrow keyboard behavior remain incomplete. Required browser, server-work and migrated journey observations also remain outstanding.

The contract is sufficiently settled to remediate these findings without a specification revision.

## Immutable subject

The reviewed repository is `/Users/stevenforrester/Documents/GitHub/wyrd`.

| Source object | Candidate and tested revision |
|---|---|
| `crates` | `b6432c6d96f99f50f4ab317aedf9f73f75564025` |
| `scripts` | `83979ac4dc32f0981394f0d2a7670fe00a5a553f` |
| `mise.toml` | `744504a2b7a73ab94b80643deacad5b051fab98e` |

The reviewed cumulative range contains 98 changed files. The tested revision differs from the candidate only in the task evidence record. No tracked candidate changes were observed during validation.

## Authority and scope

- `AGENTS.md`, `.agents/skills/wyrd-task-review/SKILL.md`, `changes/spec-driven-development.md`, `agent_docs/maintainer-style.md`, `TESTING.md`.
- `changes/active/platform-console/spec.md`, approved revision 4.
- Original `tasks/TASK-003-spa-shell.md`, `acceptance.md`, prescribed runtime sections of `design/ui-architecture.md` and assigned visual studies, including `design/new_style/account/review.md`.
- `architecture/wyrd-security-posture.md` and `architecture/operations/deployment-and-release.md` at the affected boundaries.

The proposed TASK-003B and duplication audit provide context. Neither extends approved behavior.

## Independent assignments

| Reviewer | Assignment or omission rationale |
|---|---|
| `behavior-rev` | Selected primary. Reviewed SPA delivery, build, routing, entry, browser assertions, work budgets, shell, repository rules, ownership and failure handling. Report available in `task-review-behavior.md`. |
| `domain-rev` | Selected specialist. Reviewed sensitive session selection, authorization, Origin, cross-tab identity, private responses, credential disclosure and authentication transitions. Report available in `task-review-domain.md`. |
| `ponytail-rev` | Independent validator. Reconciled all 30 proposals against the pinned implementation, actual assertions, approved scope and reported executions. |
| `invariant-rev` | Separate assignment omitted. The material lifecycle boundary is session-owned QueryClient replacement, cross-tab notifications and restoration. Both selected reviewers traced it, including reset ordering and restoration failure. No additional persistent coordination mechanism was introduced. |
| `repo-rev` | Separate assignment omitted. The primary covered repository rules, build wiring and shared owners. The domain reviewer covered the affected Rust authentication consumers. No migration, new durable tier or independent SDK behavior requires another boundary review. |
| `maintainer-rev` | Separate assignment omitted. The primary explicitly assessed the consolidation and duplicate workflows. The validator checked existing owners and correction burden, including the remaining duplicate logout operation. |
| `system-rev` | Separate assignment omitted. Build failure, missing chunks, unavailable authority and restoration recovery were covered by the primary and domain reviews. No new distributed recovery, failover or persistence lifecycle was introduced. |

The selected reports provide the necessary independent coverage. No specialist report is missing.

## Requirement coverage

Paths use the conventions in `findings-validation.md`.

| Requirement and original scenario | Implementation and evidence | Result |
|---|---|---|
| RT-1 §1, separate SPA, route inventory, anonymous deep entry | `S/src/http/router.rs:223–227`, `S/src/http/spa.rs:55–200`, `P/router.tsx`, recorded deep-link, ETag and route-inventory cases | PASS |
| RT-1 §1, clean building and freshness | `S/build.rs`, `U/vite.spa.config.ts`, `scripts/build.sh`, `mise.toml` | FAIL — FIND-003-1, FIND-003-2 |
| RT-1 §1, changed embedded artifact | `S/src/http/spa.rs:686–769` exercises Vite and generated source | UNRESOLVED — FIND-003-3 |
| RT-1 §1, private responses, callbacks and streams | `T/pg_router_smoke.rs:2666–2708,3244–3375` | UNRESOLVED — FIND-003-4 |
| RT-1 §1, missing deployment chunk | `P/router.tsx:24–45,148–194`, placeholder browser case | FAIL — FIND-003-6 |
| RT-4 §1, actual password entry and seeded profile | `T/identity_ui_e2e.rs:1372–1410`, `U/app/lib/account.integration.test.ts:15–43` | PASS |
| RT-4 §2, tenant selection, ambiguity and bearer precedence | `S/src/http/middleware/authenticate.rs`, executed two-workspace catalog journey | PASS |
| RT-4, DATA-1 §2, Origin and platform isolation | Existing `T/pg_browser_sessions.rs:676–917` and shared origin predicate | UNRESOLVED — FIND-003-4 |
| RT-4 §2, client disposal, private loader exclusion and storage | `P/main.tsx:19–40`, `P/lib/session.ts:225–264`, `P/router.tsx:134–145`, controller and keyed-provider assertions | PASS for structural mechanism |
| RT-4, RT-6 §§2–3, session and credential transitions | Account, TenantLayout, login, provider and reset owners | FAIL — FIND-003-8, FIND-003-9, FIND-003-10 |
| RT-4, READ-2 §§1–2, delayed transitions and populated denial | `U/app/lib/account.integration.test.ts:341–395` | UNRESOLVED — FIND-003-15 |
| RT-4, PERF-1, AC-I §2, cache tiers and actual retry lifecycle | `P/lib/query.ts`, `P/lib/queries.ts`, `P/spa.test.ts` | UNRESOLVED — FIND-003-14 |
| READ-1, READ-3, PERF-1 §1, one initial session and concurrent Account requests | Four-request browser barrier and actual profile response | PASS for observed initial browser starts |
| READ-1, READ-3, DATA-1, AC-P §1, underlying work and cursor results | Account fixture, recorder and substituted continuation | UNRESOLVED — FIND-003-5, FIND-003-16 |
| AC-P §2, browser measurement and zero-read local interactions | `U/app/lib/spa-recorder.ts`, `P/recorder.test.ts` | UNRESOLVED — FIND-003-13 |
| RT-5 §3, geometry, eight entries, resize, search and empty Recent | Chrome geometry, theme and navigation assertions in Account journey | PASS for exercised controls |
| RT-5, VIS-1, AC-1 §3, modal keyboard and assigned studies | WorkspaceShell and Account viewport checks | FAIL — FIND-003-11. UNRESOLVED — FIND-003-19 |
| RT-6 §3, pasted workspace URL | `P/routes/entry/HomeEntry.tsx:21–34`, real same-origin browser navigation | PASS |
| RT-6, READ-2 §3, advertised access and unavailable recovery | Entry methods and raw onboarding reads | FAIL — FIND-003-7 |
| RT-6, AC-1 §3, signup, discovery, invitation, SSO and recovery | Migrated route availability and earlier host journeys | UNRESOLVED — FIND-003-17 |
| RT-6 §§2–3, personal key lifecycle | Real default-term creation and reload assertions | UNRESOLVED — FIND-003-18 |
| AGENTS.md shared ownership | Duplicate session logout in authenticated parent and Account | FAIL — FIND-003-12 |
| DATA-1, PERF-2, persistence and synchronous waits | `AuthorityCache::require_route`, HTTP and gRPC consumers, unchanged server persistence boundaries | PASS for reviewed structural changes |
| Staged host containment and exclusions | Separate Account and mixed-board fixture branches, existing production-host execution | PASS |

## Verification attribution

The implementation record reports successful standalone SPA output, four Rust SPA cases, eleven selected Rust integrations including five Chromium Account cases, legacy production-host coverage, formatting, dependency checks, linting and UI checks.

The candidate evidence has the following limits.

- The module-wide SPA selector covers the current invalid-slug test despite the evidence record using a different test name.
- `mise run ui:check` prepares the workspace package, typechecks and runs unit/component tests. Its definition does not itself establish clean standalone production builds.
- Prior catalog measurements demonstrate available probes. They do not measure Account.
- Existing Node-hosted human journeys preserve useful assertions but do not demonstrate the migrated SPA.
- The validator inspected source and recorded results in a read-only environment. No independent runtime reruns were performed.

## Wait and persistence assessment

| Dependency | Candidate change | Assessment |
|---|---|---|
| PostgreSQL | HTTP and gRPC route comparison now call `AuthorityCache::require_route`, which delegates to the existing cached `route` lookup | Existing permission and tenant resolution preserved. No additional statement or new cold lookup identified. |
| Scribe | No added or moved wait identified | Existing audit staging remains unchanged. |
| Object storage | No added or moved wait identified | No new Account object read. |
| Vault | No added or moved wait identified | No new secret-service dependency. |

The candidate introduces no verification execution, direct verification, gateway, Oracle or Scribe ingest implementation change requiring a benchmark. The task explicitly excludes unrequested benchmarks. FIND-003-5 preserves the separate obligation to establish Account's measured work.

No migration or new durable client behavior was identified.

## Retained finding index

| ID | Classification | Subject |
|---|---|---|
| FIND-003-1 | INCORRECT | Clean SPA dependency |
| FIND-003-2 | INCORRECT | Stale input detection |
| FIND-003-3 | EVIDENCE_GAP | Served rebuild |
| FIND-003-4 | EVIDENCE_GAP | Authentication and non-page execution |
| FIND-003-5 | EVIDENCE_GAP | Account server work |
| FIND-003-6 | INCORRECT | Lazy navigation draft preservation |
| FIND-003-7 | INCORRECT | Entry availability and read recovery |
| FIND-003-8 | INCORRECT | Password refusal classification |
| FIND-003-9 | INCORRECT | Tenant-scoped session notifications |
| FIND-003-10 | INCORRECT | Restoration retry |
| FIND-003-11 | INCORRECT | Narrow keyboard navigation |
| FIND-003-12 | DRIFT | Duplicate logout orchestration |
| FIND-003-13 | EVIDENCE_GAP | Whole-interaction measurement |
| FIND-003-14 | EVIDENCE_GAP | Query runtime lifecycle |
| FIND-003-15 | EVIDENCE_GAP | Delayed identity isolation |
| FIND-003-16 | EVIDENCE_GAP | Credential continuation |
| FIND-003-17 | EVIDENCE_GAP | Migrated human journeys |
| FIND-003-18 | EVIDENCE_GAP | Personal key lifecycle |
| FIND-003-19 | EVIDENCE_GAP | Visual and responsive acceptance |

Canonical definitions and proposal dispositions are in `findings-validation.md`.

## Next step

Implement `TASK-003-R1-spa-shell` from `remediation.md` against the reviewed candidate. Retain all 19 stable IDs and submit one corrected immutable candidate with focused execution evidence for independent closure review.

TASK-003 remains incomplete. TASK-004 remains gated on PASS.
