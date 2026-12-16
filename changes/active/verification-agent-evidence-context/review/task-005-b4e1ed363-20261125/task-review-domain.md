# TASK-005 domain review

Subject: base `512b8cbbab58d2043be9fb2c37a1506756d6d189`, candidate `b4e1ed3632c8190681773f67fa1d6f3e615e316b`. Reviewed direct Git diff and candidate source, with TASK-005 read only at candidate HEAD. HEAD remained the candidate at completion. Scope: custody, authority, tenant isolation, transfer failure/cleanup and retained sources.

## Authority and method

Read root AGENTS, task-review skill, spec-driven-development workflow, maintainer style, Rust/errors/agent-surfaces guides, Python AGENTS, testing map, REQ-013–016 and relevant Artifact/tool and security sections. CodeGraph located owners before targeted source tracing. The committed approved spec has revision 9 while the task says 10 and the unrelated working-tree spec has revision 15. The current user settles both relevant decisions: grants are fixed for the accepted run until its deadline, with revocation effective next run; artifact tools are hosted Agent-only. Those decisions control this review. No standalone-surface or mid-run grant-revalidation finding is proposed.

## Boundary coverage

| Boundary | Trace and proof inspected | Assessment |
|---|---|---|
| Exact Artifact authorization and tenancy | `Invocation::original` → `TenantEvidence::artifact_inventory`/`inventory` → authorized registry read; cached inventories still authorize each use. `file_in` validates storage paths from caller tenant, resolved UID and inventory entry. `downloads_place_only_verified_bytes_the_caller_may_read` drives hosted Agent/code tools against real storage and checks missing Card-read grant, another tenant, traversal and no returned bytes. | Credible implementation/assertions; reported execution passed. |
| Verified original transfer | `Invocation::download` acquires workspace writer, admits bytes, stages outside mounts via `TenantEvidence::stage`, verifies stream size/digest, then uses `persist_noclobber`. Stage refuses excess size and charges in-flight chunks; `TempPath` cleanup covers unplaced failure. Real-storage test changes, appends and truncates bytes and asserts `artifact_read`, no placed file and no leaked content. | Credible implementation/assertions; reported execution passed. |
| Path and budget custody | `Workspace::new_target`, `confine_parent`, `begin_download`, `place_download`; workspace test rejects input paths, traversal, unsafe segments, outside destinations and symlink escape; budget refusal creates no parent; dropped partial staging disappears; raced placement cannot overwrite. | Credible structural and focused proof. |
| Local original mapping | `Workspace::downloaded` retains exact Card/path only for matching digest; `Invocation::open` hashes workspace bytes and resolves source permission before reporting original. Workspace test verifies mismatching digest invalidates mapping; mounted/downloaded Python journeys assert original identity/digest. | Credible proof for ordinary and modified copies. |
| Accepted authority and next-run revocation | Dispatch checks exact tool permission before capability operation. Artifact access uses accepted caller and independent Card-read permission. Revoked-reviewer Python journey downloads/opens, revokes the role, starts fresh work and asserts RBAC denial with no new model request. | Meets current user decision; mid-run revocation is not required. |
| Registered external tools | `Invocation::remote` checks exact external UID/tool permission before tenant-bound `ExternalMcp::call`. Connection resolves exact active Card each use; integration credentials and screened shared destination client remain existing owners. Python external-run journey verifies pinned Mcp reference in records, upstream pagination, no native Run import, and a search-only grant refusing get_artifact before upstream request/media. Existing TASK-001/002 owns protected-server/destination tests. | No new credential/storage owner or unauthorized delivery path found. |
| Capture retention and unavailable retention | Inspected open output construction, scratch lifetime and existing tool-call recording; scenario 5 explicitly excludes retention proof. See DOMAIN-1. | Required proof unresolved. |

## Proposed finding

### DOMAIN-1 — EVIDENCE_GAP: retained-source rereading and unavailable-retention result are not established

- Requirement: REQ-016 requires retaining consumed originals/references under existing capture policy for rereading and honestly reporting retention limitations. Owning architecture `wyrd-design.md` Artifact inspection paragraph requires retained selected identities and explicit retention limits. TASK-005 scenario 5 assigns this proof.
- Locations: TASK-005 lines 283–284 explicitly state both are not covered; `hosted/tools.rs:713–726` emits `OpenArtifactResult` with selection-produced limitations; `hosted/workspace.rs:501–535` removes/empties attempt scratch; `vala-verify/src/blocks/tools.rs:995–1005` records delivered output digest/byte count and hands value/media onward, which alone does not prove retaining a rereadable original.
- Starting state/trigger: an Agent consumes an admitted workspace or external source under capture policy, then needs to reopen its selected original/reference after active content is unavailable; alternatively policy cannot retain it.
- Expected: existing capture owner retains exact consumed original or usable exact reference according to policy, or caller receives an explicit retention limitation.
- Actual proof: custody tests prove downloaded scratch identity/cleanup; external tests prove output digests. They do not establish what stays rereadable under capture policy or assert missing-retention output. The task records that omission. Source inspection of open output alone cannot establish complete capture lifecycle; this is not a claim that all retention is absent.
- Consequence: acceptance cannot establish custody beyond active scratch/result lifetime, including the reference needed by TASK-007.
- Smallest correction: provide a focused hosted journey through existing capture/custody owner proving exact selected-source retention/reference reuse and explicit result when policy cannot retain it. Reuse existing Artifact identities/capture owner. If production lacks this behavior, correct only that owner/path. New retention policy, external Run import and parallel capture systems are non-goals. Actual compaction trigger proof remains TASK-007.

## Execution limits

Tests were not rerun: unrelated Cargo manifest/lock and spec edits make local builds unsuitable as evidence bound to the candidate. Inspected assertions and candidate task command/result records; reported results are 50 hosted library tests, 21 pg_hosted_artifacts tests, 56 Python journeys and listed gates. Those records support passing rows but do not close DOMAIN-1. No benchmarks or production changes. No optional findings retained.
