# Faster verification for Wyrd

Status: exploring

## Outcome

Developers should wait less for a trustworthy result on an ordinary edit. The warm local full gate and full CI must each finish in under an hour. Keep the [approved runtime and coverage requirements](../../active/test-gate-runtime/spec.md#scope-and-elapsed-time) and the 10–20% reduction goal. A narrower PR run can help iteration without changing full CI time.

## What can ship independently

The [original proposal](../../active/test-gate-runtime/tasks/) puts a lockfile repair, browser setup and binary reuse in one task. It also makes a server journey wait for retirements across unrelated packages. Collapsing the 20 tasks into six large reviews would keep those dependencies. Instead, release a change when its affected callers work and its specific failure can be detected. Keep three things together where they apply.

- **A test and its proof.** Retire a redundant test with evidence from its survivor. Consolidate a journey with its labeled assertions and every affected selector. A disputed SQL deletion need not delay sharing a served OpenAPI document.
- **A shared fixture and its first real consumer.** Include the original isolation boundary, failure handling and teardown. Review that path before expanding reuse. An unsuccessful Rust sharing experiment leaves the original independent deployments available and has no bearing on Python or TypeScript reuse.
- **A selection rule and the jobs it controls.** Change the selector, actual consumer commands and required-result handling together. An omitted required environment invalidates the result even if every scheduled job passes.

## How a change reaches a result

1. **Prepare the checkout.** Both [PR](../../../.github/workflows/lints-test.yml) and [nightly](../../../.github/workflows/nightly.yml) workflows require locked tool installation. The [shared action](../../../.github/actions/setup-rust-ci/action.yml#L72) and the PR's separate UI installation consume the repository lock. A clean install must verify its inputs before cache reuse can count as an optimization. Prepare compatible artifacts once per checkout. Serialize Cargo and incompatible rewrites. Keep embedded and unembedded consumers distinct.
2. **Identify required work.** Use [Cargo ownership and actual test consumers](../../active/test-gate-runtime/design/monorepo.md#routing-after-the-crate-split). A test-only edit can still require a browser, image or emulator. Production changes follow shipped dependencies. Validate the Bifrost shortcut against those consumers. Preserve conservative full selection when ownership is unresolved. Compare expected coverage independently with what actually ran, including feature-gated Oracle tests.
3. **Remove repeated work at its owner.** Start with an existing stronger assertion or an immutable response. Share setup only when each trigger and failure stays visible. Keep the [candidate ledger](../../active/test-gate-runtime/design/reduction-candidates.csv) as research. Its 52 proposed deletions and 990 potential reductions through consolidation overlap the journey audit. Do not add avoided starts or duplicate executions to the source count.
4. **Keep state isolated.** Compose already spans a command and Postgres already clones a migrated template. A clone still pays for pools and server composition. Installed CLI journeys must create empty databases and exercise real migration and restart. Python and TypeScript retain named outcomes and framework-owned fixtures. Only [eligible client-only Rust journeys](../../../TESTING.md#tenant-isolation-for-rust-sdk-journeys) can share a bound deployment across processes. Their invocation owner provisions a fresh tenant and Service key for every attempt and releases resources on failure or cancellation. Server controls, global probes and recovery stay isolated.
5. **Schedule and account for every case.** Use the existing [matrix and family runner](../../active/test-gate-runtime/design/workflow.md#distributing-rust-family-tests). Balance compatible package groups across existing workers using observed finish times. Preserve standalone entry points, nightly checks, image and platform coverage. Report missing cases, retries, boot counts, wall time and runner-minutes in existing summaries. Only the [approved installed CLI exception](../../active/test-gate-runtime/spec.md#monorepo-and-ci-workflow) permits extra capacity.

## Release and verification

Apply [affected verification and evidence reuse](../../../TESTING.md#which-lane-do-i-run) to each change. Resolve failures in its required checks. Keep unrelated findings separate. A passing selection test cannot prove that the right binary, features and environment ran. Preserve the real SDK, HTTP, MCP, CLI and browser paths, [principal boundaries](../../../architecture/wyrd-security-posture.md#principal-and-credential-lifecycle) and [migration contract](../../../architecture/operations/deployment-and-release.md#migration-contract).

For the overall result, compare net declarations with the original [10,387-declaration census](../../active/test-gate-runtime/design/workflow.md#what-was-scanned) including additions. Report retained coverage and any shortfall. Require three consecutive complete warm local gates and three consecutive complete full CI workflows, each below 3,600 seconds. Count CI from creation through the final required check, including queues and cleanup. Report full PR and nightly observations separately. Keep cold local results separate. No pre-change timing run is required.

## Transition

[Revision 2](../../active/test-gate-runtime/spec.md) remains approved. The [finalized design and audits](../../active/test-gate-runtime/design/notes.md) preserve prior decisions and evidence. The maintainer selected [locked CI setup](../../active/ci-locked-setup/design/notes.md) first. It carries forward the fresh-install portion of REQ-13. The remaining build and execution obligations stay on the [roadmap](roadmap.md). Selection does not supersede the spec, approve the proposed tasks or waive any check.
