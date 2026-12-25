---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-ci-selection
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005]
depends_on: [TASK-001]
---

# Select the merge diff without losing downstream consumers

[Design](../design/notes.md#resolve-consumers-before-reducing-work) · [Spec](../spec.md)

Consume TASK-001's verified base and merge and its enforced plan. Today's
two-tip diff and path-count shortcut interact. Removing unrelated paths can
leave only an outbox path and hide the shipped server. Correct those decisions
together in [detection](../../../../.github/scripts/detect-changes.sh) and
[selection](../../../../.github/scripts/select-ci.py). Reuse the existing
workspace closure and family runner. Resolve shared fixtures and special
environments before narrowing test-only inputs. Keep common checks.
Target-only builds, runner moves, partitioning and test cuts stay out of scope.
Use the [integrated evidence](../design/notes.md#activation-and-evidence) and
[shared verification and merge rules](TASK-001-required-jobs.md#delivery-order-and-shared-proof).

## Acceptance

1. **REQ-003, REQ-005.** Extend `mise run check:ci-selection` using locked
   workspace packages, Cargo target roots and required features, mise lanes
   and workflow consumers. Correct retired references including both identity
   sets naming `wyrd-auth-check`. Show stale package, missing target, unavailable
   feature and unresolved lane each break the check with the cause identified.
   Retain [family checks](../../../../scripts/test-family-runner.sh) including
   empty intersections and Oracle feature selection.
2. **REQ-003, REQ-005.** In [selector tests](../../../../.github/scripts/tests/test-detect-changes.sh)
   compare `wyrd-server-outbox/src/lib.rs` with independently traced normal,
   build and direct dev consumers. Observe `verify:bifrost`, uncovered server
   and other consumer checks, both Debian jobs and Rocky bundle and image.
   Retain ordinary checks for Bifrost contracts and SDK inputs. Replace
   assertions assuming all Bifrost production paths stop at one job with
   proof of the focused work and each required downstream environment.
   Check shipped server and platform-specific packaging inputs independently.
   A CLI dev edge adds tests without propagating or selecting images on its own.
3. **REQ-003, REQ-005.** Derive test-only routes from target roots, module
   membership, fixture readers, features and service setup. Combine multiple
   test inputs, a shared helper with multiple consumers and a test plus
   shipped input. Verify the union across environments. A `tests/` prefix
   cannot exempt an unresolved input.
4. **REQ-003, REQ-005.** From [pg_analytics.rs](../../../../crates/wyrd/wyrd-testing/tests/server_registry/pg_analytics.rs)
   observe owner and common checks, `test:wyrd` with `wyrd-testing` and the
   ordinary `server_registry` cases against repository Postgres. Check actual
   nextest target and case results. Dispatch no SDK platform, Debian, Rocky
   bundle or Rocky image jobs. A family pass missing the analytics cases fails
   review. Preserve the existing server build and migrations.
5. **REQ-003, REQ-005.** From [identity_ui_e2e.rs](../../../../crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs)
   trace the test-only selection for `server_platform` through `test:board:ui` and `test:identity:ui`.
   Verify real browser identity, onboarding and usage journeys. Inspect lane
   commands, suite environment and results for both default account and
   `WYRD_UI_BOARD_SUITE=providers` board executions. A single
   `board_ui_journey` case name cannot prove both. Confirm
   `test:identity:ui:container` runs the container case on Debian amd64,
   Debian arm64 and Rocky amd64 with the actual built images.
6. **REQ-003, REQ-005.** Verify moved Bifrost transport modules reach the
   [server_transport filters](../../../../mise.toml#L664-L665), including the
   separate configured-origin case where required. Observe `storage_e2e.rs`
   in `test:storage:matrix` with `storage-emulator` and local, S3, GCS and
   Azure emulator coverage. Trace `startup_image_journey.rs` through
   `test:server:startup` on both image families.
7. **REQ-003, REQ-005.** Use the actual first-parent changes of #290
   (`78cce543a`) and #291 (`17a1551a5`) as independent path examples.
   Expect Bifrost verification without a full gate for #290 and an explicit
   empty product plan for #291. Check ordinary root and architecture prose,
   skill instructions, unowned reference prose and skill agent metadata
   alone. Preserve all five owned advice references, docs-site, generated
   and shipped inputs even when a general neutral rule also matches.
   Keep all paths visible in the summary.
8. **REQ-003, REQ-005.** Compare every REQ-003 route, including outbox
   and Scribe `bifrost/scribe/write_read.rs`, with and without review, task
   and completion additions, deletions and renames. Vary records independently
   from product inputs. Confirm the Scribe-only route stays focused when
   the real lane covers its cases.
   Scribe plus registry, global inputs, an unknown file even under skills,
   unresolved deletion, ambiguous ownership and unreadable metadata on a
   verified tree each require the full unfiltered gate, SDKs and images.
   Check real commands and case evidence under the shared rules before
   accepting any narrower result.
9. **REQ-001, REQ-002, REQ-003, REQ-005.** Switch [PR input](../../../../.github/workflows/lints-test.yml)
   to the verified base and merge only after checking newly exposed routes.
   For each REQ-003 route retain all consuming environments before dropping
   incidental full coverage. Keep full coverage on unresolved impact.
   Extend TASK-001’s Git history with an identity edit and delivery record
   on a branch predating a trunk-only global change. Compare reported paths,
   reasons and dispatched plan to the actual merge delta. Exclude that global
   change while retaining both board suites and all container jobs.
   Retain merge-only edits and both names on moves into or out of
   records. A later evidence-only push still selects the cumulative product
   diff. Check push `before` to landed SHA, zero-base inventory and unchanged
   independent PR concurrency. Preserve nightly and existing workflow
   boundaries through the shared gate.
10. **REQ-001, REQ-002, REQ-003, REQ-004, REQ-005.** On the combined workflow compare real scoped and
    full runs from detection through `ci complete` against the shared proof.
    Before merge, use the selected commands and full PR evidence as in
    TASK-001. For integrated acceptance use a qualifying scoped product PR
    on the landed workflow, such as the next registry test edit, or an
    equivalent existing run on that selection logic. If none is available,
    keep acceptance open. A planning-only run proves only the empty route.
    Check the tested tree, route reasons, direct SDK combinations, executed jobs
    and newest valid results together. Reuse unaffected prior evidence and verify the landed
    patch and applicable push results before closing the change.
11. **REQ-005.** Reconcile the integrated full run with [recovery](../../../completed/2026/ci-recovery.md#case-reconciliation)
    using `ci_cases.py compare` and lane records. Start from
    `changes/active/ci-recovery/results/expected-cases.json` at `17a1551a57`
    with reviewed changes accounted for. Explain differences from run
    51780746690 by job and case identity, including the retired dispatch,
    all 57 ordinary Oracle cases with test support, ignored journeys in
    their own environments and the [six unresolved family tests](../../../completed/2026/ci-recovery.md#open-at-completion).
    Record skips, failures, retries, elapsed time and runner-minutes via
    `ci_report.py run` and case evidence for scoped and full runs. Keep
    recovery counts and costs as comparisons. No timing qualification or
    new waiver. Missing required proof blocks acceptance.
