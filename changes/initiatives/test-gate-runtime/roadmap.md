# Wyrd CI delivery roadmap

Status: exploring

**Current change — [restore locked CI installation](../../active/ci-locked-setup/design/notes.md).** This is the only selected change. Its design is exploring. After clean runners reach their assigned commands, the recommended next change is [selecting the tested merge](design.md#one-candidate-and-one-plan).

## How to use this roadmap

Start here to select work. The [shared design](design.md) explains the five stages. [SPEC-test-gate-runtime revision 2](requirements.md) remains the single source of approved runtime and coverage requirements. The [original research](research/notes.md) includes the inventory, audits and supporting evidence. The [20 proposed tasks](../../inactive/test-gate-runtime/README.md) are superseded.

Each selected change gets its own packet. Cite the relevant requirement IDs and the portion the change delivers. Keep remaining work here. A child approval or merge covers only its assigned scope. Record the landed evidence on the corresponding row. The ten-minute feedback objective and merge queue are later initiative decisions outside revision 2.

## 1. Reliability

The selected repair owns the **fresh-install portion of [REQ-13](requirements.md#monorepo-and-ci-workflow)**. Repair lock metadata and referenced assets together. Verify both shared and UI setup with empty caches and checksum verification enabled. Resolve remaining required failures at their owners to get CI green. Build reuse and resource limits stay in stage 3.

## 2. Selection

| Outcome | Work and dependency | Approved scope |
|---|---|---|
| Correct PR input | Compare the verified merge with its base. Keep both sides of renames and distinguish unrelated trunk edits. Preserve push and nightly behavior. | REQ-12 |
| Stable product selection | [Resolve real consumers](compiled-builds.md#keep-review-evidence-neutral) before shortcuts. Adding delivery records must preserve the same obligations. Keep image, emulator and platform coverage where required. | REQ-12, REQ-16, REQ-17 |
| Less dispatch overhead | Produce SDK matrices during detection and change the consumers together. Preserve all required combinations. | REQ-12 |
| Trustworthy [`ci complete`](design.md#what-a-passing-check-means) | Reconcile planned and executed jobs, including partitions and partial reruns. Reject missing required work before enforcement. | REQ-03, REQ-12, REQ-18 |

## 3. Compilation

| Outcome | Work and dependency | Approved scope |
|---|---|---|
| Smaller scoped builds | [Route a registry test to its owner](compiled-builds.md#one-test-file-in-a-pr). Carry the same selection through Clippy and execution. Keep shared fixture and environment consumers. | REQ-16 |
| Compatible build reuse | Prepare each checkout once. Serialize writes and Cargo on shared targets. Keep embedded and unembedded binaries distinct. Execute required journeys on cache hits. | REQ-13 |
| Smaller library builds | [Isolate one semver target](compiled-builds.md#one-library-on-a-developers-machine) while preserving server feature reuse and generated workspace consistency. | REQ-13 |
| Less repeated work | Evaluate [compiler caching](compiled-builds.md#compiler-cache-across-runs) and [archive reuse](compiled-builds.md#one-linked-binary-in-a-workflow) separately if measurements justify them. Prove relocation before adopting archives. | REQ-13, REQ-14 |

## 4. Execution

| Outcome | Work and dependency | Approved scope |
|---|---|---|
| Complete coverage | Restore ordinary Oracle discovery alongside ignored cases. Resolve missing database and example prerequisites independently. | REQ-03 |
| Fewer redundant tests | Review [retirements](research/retirements.md) against surviving proof. Consolidate related inputs with distinct triggers and diagnostics. Start setup reuse with one served OpenAPI document for 22 checks. | REQ-04, REQ-05, REQ-06 |
| Rust SDK isolation | Pilot [four client-only cases](research/harness.md#first-rust-group). Preserve fresh tenants, retry isolation, cancellation and cleanup. | REQ-07, REQ-08, REQ-09 |
| Python and TypeScript SDK reuse | Prove one compatible fixture group at a time with framework-owned state and independent outcomes. | REQ-10 |
| Installed CLI journeys | Reuse Postgres across compatible Python invocations, then address TypeScript installation and shared recording windows. Preserve empty databases, migration and restart. | REQ-11 |
| Shorter full runs | Remove repeated SDK and MCP executions. Balance Rust families across compatible workers after establishing coverage. Preserve the runner budget and conditional CLI exception. | REQ-12, REQ-14, REQ-18 |
| Coverage and cost reporting | Use existing summaries to report case changes, retries, server starts, slow lanes and cost. Review the distinct failure protected by each expensive addition. | REQ-15 |
| Demonstrated results | [Qualify warm local and full CI separately](design.md#release-and-verification) with complete coverage and three consecutive runs each. Report net reductions against the original inventory and any shortfall. | REQ-01, REQ-02, REQ-03, REQ-04 |

## 5. Integration

**Agreed target — [GitHub Merge Queue](design.md#github-merge-queue).** Keep branch settings unchanged while fixing CI. Skip the interim strict-check migration.

| Outcome | Change and dependency | Status |
|---|---|---|
| Consistent contributor handoff | Combine planning checks, bound assertion review and use a shared PR template. Request human review after local PASS and verified CI. | Proposed |
| Verify the queued change | Handle `merge_group` in every required workflow. Test the combined diff with the existing selector and report `ci complete` on the group head. | After CI is fast and reliable |
| Automatic integration | Require the queue, green checks, one human approval and resolved conversations. Confirm the landed change before starting dependent work. | Activate together after queue verification and maintainer authorization |

Measure queue wait and integration runs separately from the ten-minute PR feedback objective. A failed optimization holds only its dependents.
