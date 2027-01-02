---
id: TASK-006
kind: implementation
status: proposed
spec: SPEC-ci-compilation
spec_revision: 2
requirements: [REQ-005, REQ-006]
depends_on: []
---

# Remove unnecessary focused build work across the Cargo workspace

Developers should compile only what their target needs, retaining
unification where it avoids duplicate heavy builds. Start with semver,
then apply the same decision to every workspace member. This task is
independent of routing. Keep its comparison separate from selector edits.

## Ownership and limits

Use [Cargo membership](../../../../Cargo.toml), the existing
[Hakari configuration](../../../../.config/hakari.toml) and pinned
generator. Keep final exclusions, managed dependency edges, generated
state and any necessary lock refresh together. Preserve dependency
analysis, existing Vala exclusions, SDK traversal and SQL policy.

Use the existing execution record for the inventory. No permanent scanner,
new CI matrix, production dependency rewrite, crate split or benchmark.
Preserve downstream selection. No new product assertions or fixtures.

## Acceptance

1. **Local inventory · REQ-005.** Reconcile every member ID from
   `mise exec -- cargo metadata --locked --no-deps --format-version 1`
   against the candidate. Include binary, support, binding, generated
   and previously excluded members. Trace normal, build and dev edges
   and enabled features for relevant focused targets. Record each
   decision with its evidence. Group members sharing a proven reason.
   Explain retained heavy edges by actual target use or aggregate reuse.
   A missing member or unexplained candidate leaves acceptance open.
2. **First checkpoint · REQ-005.** Follow the [semver example](../../../initiatives/test-gate-runtime/compiled-builds.md#one-library-on-a-developers-machine).
   Compare locked dependency evidence and compiler outputs from
   `mise run dev:test -- wyrd-semver 'all()'` against equivalent pinned
   evidence. Repeat after an ordinary edit. Require identical passing
   cases and no Arrow or DataFusion in the focused build. A warm cache
   can hide the cost, so a lack of compiler log lines alone proves nothing.
3. **Apply across members · REQ-005.** For each plausible exclusion,
   compare focused work with and without the managed edge. Apply every
   exclusion that removes unnecessary compilation and passes item 5.
   Verify actual outputs, required features and unchanged applicable cases
   for each changed member. Credit item 2 once. Use dev:test for libraries
   with ordinary tests only. For other targets use the owning integration
   or binary lane from [TESTING.md](../../../../TESTING.md#focused-rust-checks).
   An empty test run cannot establish coverage. Unchanged members with
   decisive graph evidence need no additional test run.
4. **Consistency · REQ-005/006.** Run `mise run check:workspace-hack`
   and `mise run check:deps`. Verify locked resolution, generated diff
   and retained exclusions. Credit equivalent selected codegen:check
   evidence for required generated checks. A stale managed edge or
   dependency boundary violation fails this item.
5. **Combined result · REQ-005/006.** Reuse selected CI for affected
   test:shared, test:wyrd, test:skald and test:vala families where
   applicable, plus build:server. Compare compiler identities and features
   with equivalent baseline configurations. Distinguish separate runners
   from redundant heavy variants in a compatible build. If reuse regresses,
   isolate the responsible exclusions and recheck the corrected set.
   Preserve global fallback and affected production consumers. Integrated
   review owns the remaining cost analysis.

Apply the [shared charter](README.md#shared-charter) and [design](../design/notes.md).
Rust file and Clippy caps apply only to Rust edits. No product changes.
