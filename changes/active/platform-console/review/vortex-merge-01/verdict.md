# VORTEX-MERGE-01 — Formal candidate review verdict

**SPEC_REVISION_REQUIRED**

The integrated candidate retains console A's required Arrow conversion API at a revision different from the expressly approved Vortex pin. The unchanged client cannot compile against the earlier Arrow object. The maintainer must reconcile that dependency decision before the integration can pass.

Seventeen additional findings require correction or verification under the existing contract. No merge commit, push, deployment or source modification was performed.

## 1. Immutable candidate

| Field | Value |
|---|---|
| Repository | `/home/thorrester/orca/workspaces/wyrd/platform-con` |
| Branch | `spike/platform-console` |
| Subject | `WORKING_TREE`, merge in progress |
| Console A | `f9eac4dfec681a92c44c141a2ddaf6ea19a9e577` |
| Incoming Vortex | `4eb345e781d51cf0c6b5f3f1aa1940d62846309e` |
| Unmerged paths | None |
| Diff against A | 32,333,840 bytes, SHA-256 `a6a6018c8c7031d1b69926c5493fde3ae1f5f8d35283a50ee9b4d48400a9054c` |
| Diff against Vortex | 36,885,251 bytes, SHA-256 `6ae121ce4cfb4e1fac5bfd47b8fbc7d2e4557a2adfd0b47aa376c485d083e671` |

### Untracked source included in the review

| Path | SHA-256 |
|---|---|
| `crates/vala/bifrost-oracle/src/oracle/live/tests.rs` | `1a8f443212a071c100bdd89801e009408420463411f240a4cd80774e04f216aa` |
| `crates/vala/bifrost-oracle/src/oracle/profile/document.rs` | `77411d3ec8a7d3e47049e4bea8c56c507a8b8cc21794b67d86fdd4b379fcf101` |
| `crates/vala/bifrost-storage/src/tables/expiration_tests.rs` | `06fe2904d99b41107688ca4694a195b34d9ea40b6c5dde145d31f3acbcb940c4` |

### Committed sibling dependency objects

All roots below are under `/home/thorrester/Documents/GitHub/`. Validation inspected the committed objects referenced by the integration. No sibling working-tree edits form part of this candidate.

| Repository | Candidate revision | §2.4 agreement |
|---|---|---|
| `arrow-rs` | `f45d930c50c2513d5a2245cea46b826230536240` | FAIL. Required `9924758fdc4d94e7bf12d4de99f01d623a28fcba` |
| `datafusion` | `95ef4d64504438dd8544b81df2b266b5d9ed9825` | PASS |
| `datafusion-distributed` | `7f0aa22cb7904c08c263ec1e7a146f112609db73` | PASS |
| `iceberg-compaction` | `be6db90f44f0f9488c7f987815cf40ee560a4686` | PASS |
| `iceberg-rust` | `9850dfd7161fb7f654ad6ef02625142775ad5189` | PASS |
| `vortex` | `1f7280e2c1b0e5fd02dfb0f78c94720917d66bfa` | PASS |

Both Arrow commit objects are locally available. The 98 local Git package entries remain present. The local file URLs are explicitly approved for this integration.

## 2. Scope and authority

The original assignment is Step 1 of [HANDOFF.md](../../HANDOFF.md), governed by the [Rust build-cycle plan](../../design/rust-build-cycle-plan.md) §§2.1–2.5 and 11 and [SPEC-platform-console revision 5](../../spec.md).

Applicable authority includes the following.

- `AGENTS.md`, applicable nested instructions, `TESTING.md` and `agent_docs/maintainer-style.md`.
- `changes/spec-driven-development.md` and `.agents/skills/wyrd-task-review/SKILL.md`.
- `architecture/bifrost-design.md` for memory, durability, publication, usage accounting, query behavior and stream authorization.
- `architecture/wyrd-security-posture.md` for current authority, delegation, cache freshness and tenant isolation.
- `architecture/wyrd-design.md` for recording, execution and durable ownership.
- `changes/active/bifrost-vortex-nextgen-olap/specs/phase1-2-bulk-orphan-cleanup.md`, OC-3, for the 2026-12-20 publication-only approval.

The maintainer removed repeated compilation measurements and the S00/B/C timing harness. No repeated measurements or benchmark execution are required for this review. The isolated locked production build, functional regression selections and source-based wait audit remain applicable.

The later build-plan tasks, TASK-003B implementation, TASK-004 readiness and subsequent product implementation remain outside the assignment.

## 3. Independent review coverage

| Reviewer | Assigned responsibility | Report |
|---|---|---|
| `behavior-rev` | Primary requirement coverage, dependency graph, repository gates, integration behavior, assertion transfers and console continuity | [task-review-behavior.md](task-review-behavior.md) |
| `invariant-rev` | Scribe, WAL, direct and staged claims, recovery, pressure, execution metrics, Oracle and runtime waits | [task-review-invariant.md](task-review-invariant.md) |
| `domain-rev` | SQL migration, deployment histories, tenant capability, publication locking and metadata fencing | [task-review-domain.md](task-review-domain.md) |
| Authorization domain reviewer | Authority cache, delegation, query streams, execution-read consumers, MCP, native gRPC and tenant routing | [task-review-domain-auth.md](task-review-domain-auth.md) |
| `ponytail-rev` | Independent validation of all 26 proposals, parent provenance, correction scope, specialist applicability and final reconciliation | [findings-validation.md](findings-validation.md) |

The primary reviewer covered the repository and maintainer-rule responsibilities. The invariant specialist covered the material system recovery and failure-propagation boundaries. Separate additional reviewers for those overlapping assignments were unnecessary. SQL publication and authorization warranted distinct specialist coverage because their mechanisms and failure conditions differ.

All selected reports were available. No missing selected specialist prevents this verdict. Runtime proof remains incomplete as recorded in the matrix.

## 4. Reconciled acceptance matrix

`PASS` establishes only the stated property. `UNRESOLVED` identifies missing or insufficient proof. `FAIL` identifies a validated contradiction or inadequate required assertion.

| Requirement and scenario | Implementation and observation | Result | Finding |
|---|---|---|---|
| HANDOFF Step 1, exact parent history | Both expected objects resolve, merge is open, no unresolved index entries, checksums stable | PASS | — |
| §§2.1–2.4 extracted owners | Storage, ingest, Forge, execution and Oracle are present. Extracted dependency direction and live owner imports are retained | PASS | — |
| §2.4 retired package removal | Live crate, SDK, script, manifest and CI scan found no active retired-package reference | PASS | — |
| §2.3 build conventions | Grouped journeys, extracted package selections, testing addon and Hakari mechanisms remain | PASS | — |
| §2.4 local Git sources | All six local roots and required committed objects exist. Nested Iceberg declarations retain the prescribed source | PASS | — |
| §2.4 exact revisions and console conversion | Root manifest, lock and A's experiment client require conflicting Arrow choices | FAIL | 01 |
| §2.4 unrelated dependency preservation | Eight registry versions differ from both parent inventories | FAIL | 02 |
| Complete source inventory | New production and test modules exist only as untracked files | FAIL | 03 |
| §2.4 isolated reproducibility | No matching fresh-target fetch, production build and resolved metadata record | UNRESOLVED | 04 |
| §2.4 deterministic build checks | Reported checks require confirmation on the corrected dependency and source identity | UNRESOLVED | 04 |
| §2.4 incoming file-size gate | Eleven incoming frozen digests were replaced | FAIL | 05 |
| §2.5 migration identity | Correct migration blob, existing A migrations retained, OC-3 approval recorded | PASS | — |
| §2.5 automatic cleanup disabled | Production default false and scheduling guard verified | PASS | — |
| §2.5 default and explicit opt-in proof | Default branch explicitly overrides the flag | FAIL | 06 |
| §2.5 empty install and actual A upgrade | Existing no-fixture return and reconstructed migration state do not prove both histories | UNRESOLVED | 07 |
| §2.5 publication SQL mechanism | Tenant transaction, maintenance-first lock, second-statement deadline, version and pointer comparison observed | PASS | — |
| §2.5 production writer, obsolete definition and tenant pointers | Direct SQL test does not establish all production-writer observations or genuine obsolete-version rejection | UNRESOLVED | 07 |
| §2.5 expiry during contention | Wait and clock observations lack a positive pre-expiry contention control | UNRESOLVED | 07 |
| §11 ordinary explanation behavior | Parent expectations conflict. W removed A's success assertion without establishing baseline behavior | FAIL | 08 |
| §11 profile metric transfer | Exact conversion and retry assertions lost | FAIL | 09 |
| §11 Bifrost Rust and fast costs | Aggregate execution, selected cases and causes of three failures remain unverified | UNRESOLVED | 10 |
| §11 ingress, identity and browser continuity | Prior evidence and reported totals do not establish the integrated selectors, fixtures, causes and exits | UNRESOLVED | 10 |
| §11 warm direct and Oracle controls | Applicable capture assertions exist but are outside the supplied server selector | UNRESOLVED | 10 |
| §11 SDK, MCP, gRPC and authorization journeys | Changed denial codes, retry behavior, transport and delegated cases need matching execution | UNRESOLVED | 10 |
| AGENTS changed-item documentation | Documented A helpers lose rustdoc and one constructor description is malformed | FAIL | 11 |
| §11 direct publication recovery | Reconciled direct facts can retire before deterministic accounting acknowledgement | FAIL | 12 |
| §11 pressure and bounded ownership | W introduces an internal usage exception at the configured ceiling | FAIL | 13 |
| §11 Oracle scan evidence | Specialized TopK completion bypasses the newly consumed output counter | FAIL | 14 |
| §2.4 ingestion and budget ownership | Ported canonical metering traverses prepared values before append acknowledgement | FAIL | 15 |
| §11 stream authorization | Ready gRPC frames can be returned after authority loss | FAIL | 16 |
| §11 invalidation and freshness | Post-acquisition fallback can substitute an unusable snapshot | FAIL | 17 |
| §11 delegation and credentials | Admission can establish a new baseline without comparing every original participant | FAIL | 18 |
| §11 audit and execution recording | Inspected staging paths retain asynchronous outbox ownership | PASS | — |
| §11 shutdown, cancellation, recovery and distributed execution | Relevant structural mechanisms remain. Combined runtime evidence is incomplete | UNRESOLVED | 10 |

Finding numbers refer to `FIND-VMERGE-01` through `FIND-VMERGE-18` in the validation report.

## 5. Hot-path wait assessment

The review distinguishes existing application waits from extraction-related changes. The inspected paths did not establish a new unauthorized external wait in ordinary append, verification or gateway execution. This source assessment cannot establish the required warm statement counts.

| Path | Wait or moved operation | Governing basis and assessment |
|---|---|---|
| Direct verification | Existing target resolution, permission acquisition and clock behavior. Evidence remains staged asynchronously | Plan §11 and `wyrd-design.md` recording boundary. No additional foreground recording wait established. Cold-control and warm-zero execution remain open |
| Gateway admission | Existing credential, tenant policy and snapshot acquisition. Tenant policy cache shares cold acquisition | Plan §11 and security posture. No new per-call SQL established |
| Gateway capture | Existing object lookup, conditional write and read-back in `components/gateway/capture.rs:919–945` | Carried from A. No merge-specific additional operation established |
| Bifrost ingress | Existing tenant budget callback and shared cold policy lookup | Plan §2.4 and existing tenant budget owner. Warm execution evidence remains open |
| Scribe append | Existing clock handling, WAL synchronization and PostgreSQL batch fence | `bifrost-design.md` durability and visibility. FIND-VMERGE-15 concerns CPU traversal before acknowledgement |
| Scribe explicit flush | Shard drain and committed retirement in `scribe/mod.rs:2829–2830` and `shards.rs:2848–2856` | Explicit flush operation. Inspected ordinary append paths do not call this added drain |
| Scribe usage publication | Background emitter reservation and acknowledgement in `claim_publication.rs:531–538` and `components/usage/projector.rs:62–84` | `bifrost-design.md:1373–1382` requires accounting acknowledgement before claim retirement |
| Oracle cut and definitions | Existing cache resolution and permitted cold read-through | Plan §11. The real warm-zero catalog capture remains unverified |
| Oracle planning and file access | Existing planning footer access in A and V, retained in `oracle/exec/provider.rs:582–631,741` | Query planning and execution ownership. The plain EXPLAIN expectation remains unresolved under FIND-VMERGE-08 |
| Query authority | Cache checks and permitted current-authority reload | Security posture permits shared reacquisition. FIND-VMERGE-16–18 concern the validity of the decisions |
| Bulk publication | Staged object metadata write and tenant-bound two-statement publication transaction | Explicitly approved in §2.5 and OC-3. Runtime proof remains open |
| Audit and verification evidence | Process outbox staging | `wyrd-design.md` recording and eventual consistency. No foreground durable acknowledgement introduced |
| Forge maintenance | Expiration, catalog, object and fenced maintenance work | Background ownership. Automatic bulk orphan cleanup remains disabled |
| Vault | No added or moved Vault wait identified in the inspected merge paths | Existing boundaries remain applicable |

The corrected candidate must retain this inventory and account for any waits changed by remediation. No benchmark requirement is added.

## 6. Parent provenance and scope reconciliation

The working tree introduces the unrelated registry updates, rewritten frozen exemptions, usage-pressure exception and incomplete standard TopK accounting. It also introduces the incomplete publication and default-disabled proof.

Incoming Vortex already contains the settled-stream bypass and stale-snapshot substitutions. Bringing those paths into the console integration regresses the corresponding A protections.

A already contains the direct usage recovery problem and preparation traversal. Both affect explicitly integrated durability and ingress owners. Subject-only stream admission exists in both parents and remains material to the changed authority lifecycle.

A's loss of intra-hour accounting precision is excluded from this remediation because TASK-009 owns that product correction and the merge did not remove a working representation.

The exact Arrow conflict is a material dependency decision. A blind return to the earlier revision does not produce a compilable unchanged client. I recommend a narrow §2.4 amendment for the later committed Arrow object, followed by verification of all affected owners.

## 7. Verification limits and release boundary

The source and dependency inspections were read-only. No independent build, migration, nextest, browser or benchmark execution occurred. Reported implementation results remain supporting claims wherever the candidate identity, selected cases or observations could not be established.

The current `WORKING_TREE` subject is valid for review. An integrated commit does not yet exist. After explicit commit authorization, verify that both recorded parents are ancestors of the resulting revision. This deferred operation is not a reason to commit before review.

This is the first integrated candidate review. No prior remediation closure or convergence assessment applies.

## 8. Required disposition

Resolve `FIND-VMERGE-01` through the maintainer's dependency decision. Complete the independent corrections and evidence work described in [VORTEX-MERGE-R1-remediation.md](VORTEX-MERGE-R1-remediation.md).

The integration remains before the Step 1 acceptance boundary. Do not advance to S01–S06 or TASK-003B on this verdict.
