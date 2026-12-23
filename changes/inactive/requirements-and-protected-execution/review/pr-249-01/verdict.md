# PR 249 review · Requirement Cards

**SPEC_REVISION_REQUIRED — keep this PR out of the merge queue.** The existing reference path is useful. A Verifier with an inline statement still creates no reusable Card. The supplied proposal explicitly preserves that behavior. Agree on the additional registration contract and target branch before implementation resumes.

## What a caller gets

A caller can register a separate Requirement, or include its file as a sibling, and have a Verifier bind an exact reference. The check remains on the Verifier. The server compiles a temporary copy for evaluation. With just a statement, the caller still has a local check. There is no child to fetch or reference from another Verifier. Compare the two paths in [the declaration writer](https://github.com/bohmian-ai/wyrd/blob/a7ee984b7487909cbfa940df99cb67c6a2775dba/crates/wyrd/wyrd-server/src/components/cards/service.rs#L1744-L1816) and the [occurrence decoder](https://github.com/bohmian-ai/wyrd/blob/a7ee984b7487909cbfa940df99cb67c6a2775dba/crates/wyrd-spec/src/card/verifier/mod.rs#L940-L989).

**Recommended scope for the next revision**

1. Keep one new Requirement Card kind, the external and sibling reference paths, existing validation, permissions, exact lineage and necessary reader compatibility. Keep anonymous inline statements working with their existing hashes.
2. Specify an explicit inline Requirement definition. Follow Agent and Prompt declaration ownership for atomic child creation and pinning. Settle naming across steps, version selection, conflicting definitions and replay. Prove the distinction with a Verifier-only submission, fetch by persisted child UID, reuse from a second Verifier, repeat submission and atomic refusal of a conflict.
3. Decide separately on RequirementSet and selection mappings, a resolver manifest and reverse execution history, and protected execution. The last adds a second isolated Wyrd deployment, operator-owned publication and revocation, credential handling, remote execution and a separate public result API. Each needs its own justification and acceptance boundary. Retain native result lineage and existing access controls when narrowing scope.
4. Choose the integration owner first. If platform-console is the destination, port the small declaration change to its registry and verification owners after those moves settle. A mechanical rebase would carry the broader execution and storage decisions forward.

## Subject and scope

Reviewed [bohmian-ai/wyrd#249](https://github.com/bohmian-ai/wyrd/pull/249), one repository and one commit. The comparison is `3cd77b26e4386263fc3727d50254f4dce8ec2a96...a7ee984b7487909cbfa940df99cb67c6a2775dba`. The former is the merge base, the candidate's only parent and GitHub main. The latter is the head of `aarmen/requirements-and-protected-execution`. It is zero commits behind main. No branch was merged or rebased.

| Separate integration preview | Commits since that base | Conflicting paths |
| --- | ---: | ---: |
| Published spike/platform-console at f9eac4dfec681a92c44c141a2ddaf6ea19a9e577 | 129 | 6 |
| Local committed spike/platform-console at 02760d6e41a1cd9081dc8d788f5603287e3b69bd | 478 | 15 |

The read-only `git merge-tree --write-tree --name-only` previews exclude uncommitted changes. The local conflicts span architecture, five Oracle paths, three spec paths, middleware, a citation test, two UI paths, mise and TypeScript generation. The local workspace also has uncommitted server crate moves. Its registry already lives outside the PR's server path. These previews measure textual conflicts only.

The diff is 148 files, +17,740/−274. Using disjoint path categories, 17 prior review files add 791 lines, 32 paths containing `test` add 8,598 (including harnesses), 11 architecture and example files add 308, four schema and TypeScript outputs add 1,237, and 84 remaining files add 6,806. The count alone overstates production work. The separate deployment and new data stores are the clearest evidence of expanded scope.

## Authority and review record

The [original proposal and discussion](https://bohmian.slack.com/archives/D0BA33QKWGK/p1797836852650399), attachment F0CU8PB2S2X, SHA-256 `7112736799f7f764553f03ab18f5fc92047220b62b0816ebcbe8d6d064ddf602`, match the PR's Spec 01 citations. Sections 1–9 include REQ-01–14 and W1–W7. The additional features were in that proposal. REQ-04 calls for a statement or reference. The review did not locate explicit human approval of the proposed locked contract changes. The packet in Git contains review records only. The earlier acceptance decision concerns the broader brief. It cannot settle today's different authoring requirement.

Applied the root and SQL, Python and TypeScript AGENTS rules, changes/spec-driven-development.md (authority, scope, review), agent_docs/maintainer-style.md, TESTING.md, architecture/wyrd-design.md (Cards, composition, Verifier, recording), wyrd-security-posture.md (tenant binding and audit), and bifrost-design.md (durability and visibility). Candidate edits to architecture and its new protected-execution.md describe intended behavior. They cannot independently authorize changes to those boundaries. The present workspace's ten-kind catalog differs from the main-era inventory. Resolve the target inventory before extending it.

[Behavior](task-review-behavior.md) covered authoring, declaration and W1–W3. [Maintainer](task-review-maintainer.md) covered scope, shared owners and branch fit. [Repository](task-review-repo.md) covered clients, CLI, MCP, schemas and UI. [Invariant](task-review-invariant.md) traced execution, recording and waits. [Domain](task-review-domain.md) checked SQL, tenancy, grants and audit. [System](task-review-system.md) checked recovery, rollout and Oracle. [Independent validation](findings-validation.md) reconciles those reports. All five specialist boundaries were material. This is the first independent review here of the squashed PR. No prior finding closure was presumed and no successive remediation round applies.

## Verification

- Recomputed the acceptance-r3 source fingerprint over all 131 non-review changes, using sorted paths, NUL separators and binary file digests. It matches `02cb150befa9460ff2f0cd19d918a72a017b448cb8081baf1a31484dab61bbc8`. The [R3 record](https://github.com/bohmian-ai/wyrd/blob/a7ee984b7487909cbfa940df99cb67c6a2775dba/changes/active/requirements-and-protected-execution/review/acceptance-r3/validation.md) reports 31 focused passes, two migration checks and a rollout exercise. Its external logs were unavailable. We did not rerun server/Postgres, migration, recovery, full SDK or benchmark suites.
- The [GitHub checks](https://github.com/bohmian-ai/wyrd/pull/249/checks) show 15 failures, two successes and one skip. All 14 failed worker jobs stopped installing CMake 3.26.4 and pnpm 11.4.0. The fifteenth is the aggregate. The [checks job](https://github.com/bohmian-ai/wyrd/actions/runs/51220932653/job/158210710507) reports a missing locked CMake checksum and pnpm dependency sidecar. These jobs provide no functional test result. Restore reproducible tool setup and rerun CI separately.
- In a detached checkout, `mise exec -- git diff --check HEAD^ HEAD` passed. `mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(requirement)' --no-tests=fail` passed 8/8. This covers normalization, pins, order, mapped traversal, compilation and wire choices. It does not traverse the declaration server.
- `mise run py:typecheck` passed. `mise run py:lints` passed Ruff then failed the public stub documentation check on 12 types and eight method or parameter entries.
- `mise run ui:check` failed in the UI package build before component tests. TypeScript reported TS2322 at `packages/ui/src/lib/schemas.ts:31` (incomplete Card kind catalog) and `packages/ui/src/lib/verifier.ts:141` (optional statement assigned to a required string). The detached checkout stayed clean.

## Reconciled coverage

References point to the candidate. Server paths are relative to `crates/wyrd/wyrd-server/src`. Each FIND number refers to the matching FIND-249 entry in [findings-validation.md](findings-validation.md). UNRESOLVED includes prior run claims that do not establish the complete scenario here.

| Promise and scenario | Ownership, transitions and observation | Result |
| --- | --- | --- |
| Author's Spec 01 §2 vs requested child registration | The writer creates a child only for Agent.prompt. A separate file reaches a pinned Card. The legacy assertion at pg_requirements.rs:109–144 checks statement acceptance without testing a child. | UNRESOLVED contract, requested child absent |
| W1, REQ-01–03 · exact identity, sets, isolation | The declaration transaction binds siblings to tenant-scoped UIDs, checks pins before reuse and normalizes ordered sets. pg_requirement_identity.rs:220–360 checks invalid roots remain absent. pg_requirements.rs:149–316 checks UIDs and edges. New tables force RLS. Client inventory and journey gaps remain. | FAIL · 2, 11 |
| W2, REQ-04–05 · authoring, conditions and pull | VerifierSpec stores refs, transient compilation adds selected occurrences. Eight unit tests pass. Pull and redeclare are checked in pg_requirements.rs:257–275. These miss the loader's rejection of a valid conditional step and the viewer's incomplete graph. | FAIL · 1, 2, 8 |
| W3, REQ-06–08 · immutable pins and version transitions | pg_requirement_identity.rs:50–209 checks same-version refusal, a new version and preservation of old results. Active pins gate new work. Historical reads allow authorized retired UIDs. Changing the text alone is not the identity test. | UNRESOLVED · prior integration assertions reviewed, no fresh server run |
| W3 · direct and queued recording, retrieval | Direct responses stage an outbox payload. Queued work owns a durable claim and stable terminal identity. Scribe commits before a separate SQL history write. pg_requirements.rs:416–433 re-inserts existing rows and cannot prove restart recovery. History reads check current grants before paging. | FAIL · 3, 4, 6, 7 |
| W4–W5, REQ-09–13 · publication, execution and access | An operator reserves an identity, checks a private binding, permits execution and can revoke without releasing the name. Rechecks surround remote work. The R3 controls distinguish revoked, deleted and missing sources. A public receipt depends on a second SQL outcome store. Protected read budgets and end-to-end client coverage remain open. | FAIL · 5, 11, 12 |
| W4 · distributed and hosted consumers | Oracle filters before user expressions. codec.rs:516–599 checks local round trip. pg_requirements.rs:1735–1850 inspects real projections and predicates. Neither establishes live distributed behavior or referenced hosted session continuity. | UNRESOLVED |
| W6, REQ-14 · mixed readers and restart | New writes default off. The rollout script checks legacy listings and a queued recovery path. Its incompatible-worker branch accepts terminal failure, then tests a different direct request. | FAIL · 13 |
| W7 · native decisions | Vala owns per-item results, cancellation, retries and thresholds. blocks/engine/tests/protected_execution.rs:185–365,390–450 exercise engine outcomes. These do not by themselves prove the entire protected two-branch journey. | UNRESOLVED |
| §§7–9 · contracts, delivery and gates | Public stubs, generated manifest, UI and shipped entry points have distinct obligations. The supplied result-reading fixtures exercise only part of the surface. | FAIL · 2, 9, 10, 11 |

### Wait audit

The [execution review](task-review-invariant.md) and [system review](task-review-system.md) give call sites and state transitions. Existing authority cache misses and permission checks are sanctioned. Direct verification adds a tenant transaction for rule compilation and a second for post-execution disclosure even on a warm hit. Set selection may add a member lookup. Permission checks must stay current, but repeated graph loads have no approved warm-path exception. The protected endpoint reads subject, selection and publication before and after the upstream call, then waits for a projection insert and commit. Current access checks are required. The added recording wait and independent execution boundary lack approval.

Submission adds source resolution before recoverable acceptance. Scheduled and queued work resolves sources in background. Existing queued acceptance and Scribe durability waits remain. Background history persistence adds a PostgreSQL wait after Bifrost acknowledgement and before queued waiter release. The direct batching change adds frames in background. No new foreground Scribe, object store or Vault wait was identified in the native engine, hosted blocks, Gateway or Oracle. No benchmark was requested or run. No throughput conclusion follows.

The scope and persistence decisions must be settled first. There is no implementation remediation task for this verdict. Keep the validated defects and evidence gaps attached to any retained workflows.
