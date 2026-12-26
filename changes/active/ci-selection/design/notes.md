# CI selection

Status: finalized

One change covers [Stage 2](../../../initiatives/test-gate-runtime/roadmap.md#2-selection)
from main at `3cc1b11a9`. A reviewer can identify the proposed merge, see why
each job was required and trust a green `ci complete` to mean every planned job
succeeded for that candidate. Adding delivery evidence leaves product coverage
unchanged. The [initiative design](../../../initiatives/test-gate-runtime/design.md#one-candidate-and-one-plan),
[approved requirements](../../../initiatives/test-gate-runtime/requirements.md) (03, 12, 16, 17 and the
partition check in 18) and [build decisions](../../../initiatives/test-gate-runtime/compiled-builds.md#one-reviewed-slice-on-main)
govern this change.

## Select the tree that runs

Today [detection](../../../../.github/workflows/lints-test.yml) compares two tips
while jobs check out the proposed merge. Require checkout HEAD to match the
event merge SHA and its two parents, in order, to match the event base and
reviewed head. Stop with a diagnostic if this cannot be verified. Compare base
to merge, keeping both paths of a rename through
[detect-changes.sh](../../../../.github/scripts/detect-changes.sh). Use that
checkout for locked metadata, configuration and every job. Summarize all three
SHAs, all paths, reasons and the resulting plan.

Replay the #291 failure mode with a forked branch and a later trunk change.
Trunk-only paths disappear, merge-specific edits remain and a subsequent
evidence-only commit still checks the cumulative PR. A move into records keeps
the old owner. Push retains `before` to landed SHA and the zero-base inventory.
Nightly retains the full shard plan and isolated Postgres jobs. Preserve
same-PR cancellation and independent PRs.

## Make the required result trustworthy first

The first useful result is an enforced comparison on the existing broad routes.
[select-ci.py](../../../../.github/scripts/select-ci.py) owns one plan for
dispatch and verification. Include the candidate, event, effective lane and
package selections, targets, features, environments and unique job identities
(role, matrix values and partition when present). Cover Linux groups, SDKs,
standalone docs when applicable, UI, both Debian architectures, Rocky bundle
and its dependent image. A valid plan can explicitly contain zero product jobs
only after all inputs are accounted for. Missing outputs never mean zero.

[ci complete](../../../../.github/scripts/verify-required-jobs.sh) currently
accepts every skip. Keep the stable name and run after dependency failures.
Require successful detection, a valid plan and successful selected dependencies.
Only unselected jobs may skip. A cancelled run cannot supply a pass. Check
each matrix child by unique expanded name against all pages and attempts of
the [Actions jobs listing](https://docs.github.com/en/rest/actions/workflow-jobs#list-jobs-for-a-workflow-run).
Reuse [ci_report.py](../../../../.github/scripts/ci_report.py)'s existing
read-only lookup in the final job. Keep timing best effort. Missing or
incomplete listing data is an infrastructure failure for reconciliation.

On a partial rerun use the newest result per identity. Bind results to the
same workflow run, verified candidate and effective plan, including filters
that can change without changing a display name. Retain untouched successes
only with that evidence. Distinguish carried results from duplicate children.
A newer failure overrides an earlier pass. Reject ambiguous, absent, unfinished,
skipped, cancelled or failed required work and name it. If continuity cannot
be established, require a complete rerun. Neither a local result nor a cache
hit substitutes for execution.

Prove the lookup on real fork PRs, skipped groups and partial reruns before
depending on it. Exercise pagination, a missing partition behind a green matrix,
a failed bundle with skipped image, changed plan, stale pass and unavailable
listing in [aggregation checks](../../../../.github/scripts/tests/test-verify-required-jobs.sh).
Show a valid empty plan passes with detection and a missing plan fails.
No new privileges or per-PR repository-wide test discovery.

## Resolve consumers before reducing work

Keep the full path report. Apply positive ownership before removing neutral
inputs from product classification. Delivery records, root prose, ordinary
architecture notes, skill instructions, reference prose and skill agent
metadata without a consumer add no work. Keep docs-site checks, generated and
shipped inputs, `architecture/bifrost-design.md` and the selector's five
Bifrost advice references. The actual #290 merge (`78cce543a`) included that
architecture file, so it should retain Bifrost verification. A skills-only
instruction edit can have an empty product plan. Unknown files inside a
familiar directory do not inherit an exemption.

Combine both sides and every path. Follow normal and build edges transitively,
then direct dev consumers for tests only. Distinguish test modules from shared
libraries using target membership, fixtures, build inputs and special consumers.
Keep common checks and generated surfaces. Package shipped dependencies and
explicit image inputs, preserving platform-specific scope. A CLI dev edge
alone cannot select images. Keep full coverage on global inputs, mixed Bifrost
and other Rust, unresolved deletions, ambiguous ownership, unknown paths or
unusable metadata on a verified tree.

Establish test-only and fixture ownership from reviewed Cargo targets, module
membership, fixture readers and existing lane commands. Encode proven
exceptions explicitly in the existing selector using exact paths or reviewed,
bounded path groups; route unresolved ownership to full coverage. Independent
case discovery and comparison belong to routing review and qualification, not
runtime source scanning inside the selector.

The current Bifrost shortcut returns before dependency expansion. Compare
`verify:bifrost` with the resolved obligations first. Keep it for Bifrost-only
inputs and add uncovered work. Reuse equivalent proof only in the same
environment. Retain ordinary checks for contract and SDK changes.

| Input under [existing owners](../../../initiatives/test-gate-runtime/research/monorepo.md#routing-after-the-crate-split) | Required observation |
|---|---|
| Registry `pg_analytics.rs` | Owner checks and real `wyrd-testing` ordinary `server_registry` cases with repository Postgres. No SDK platform or image jobs. Existing broader family compilation can remain until Stage 3. |
| Platform `identity_ui_e2e.rs` | Real `server_platform` identity cases, core and provider board runs separately, and container identity on both Debian runners and Rocky via the existing image jobs. |
| Outbox library | Bifrost verification plus uncovered downstream server and other consumer checks, Debian and Rocky including the bundle. |
| Self-contained Scribe test | Focused verification alone when it covers every obligation. Mixing in a registry edit takes the full gate. |
| Transport smoke, storage and startup image tests | Preserve the moved transport filters, storage emulator matrix and both startup image families respectively. Shared fixtures reach every consumer. |

Compare each route alone and with review, task and completion records,
including deletions and renames. Compare obligations independently of SHA and
report text. Extend [check:ci-selection](../../../../mise.toml#L1575) against
locked workspace packages, target roots, features, lane definitions and
workflow consumers. Demonstrate a retired package such as `wyrd-auth-check`,
missing target or unresolved lane breaks the check. Replace assertions that
freeze early returns with assertions for surviving proof.

## Dispatch SDK jobs directly

Move matrix production to detection and switch Rust client, TypeScript,
Python and final aggregation together. Retire `matrix-plan` and its dependency
edges. Compare actual expanded jobs against this independent inventory for
each selected SDK. Full shards supply ordinary Linux coverage.

| Event and route | Rust client and TypeScript each | Python |
|---|---|---|
| Scoped push | Ubuntu 24.04 and macOS 15 | 3.13 on both |
| Scoped PR | Ubuntu 24.04 and macOS 15 | 3.13 on both plus Ubuntu 3.14 |
| Full push | macOS 15 | 3.13 on macOS |
| Full PR | macOS 15 | 3.13 on macOS plus Ubuntu 3.14 |

## Activation and evidence

Keep broad selection until reconciliation works and each narrower route has
independent evidence. Use [lane ownership](../../../../TESTING.md#what-ci-selects),
Cargo targets, fixture readers and prior case identities to compare expected
coverage with actual commands and collected and executed cases by package,
target, feature, test and environment. Lane owners must reject empty required
filters, wrong targets, missing services or fixtures. A green job list alone
cannot establish coverage. Inspect real scoped and full workflow evidence,
including skips, retries, failures, elapsed time and runner-minutes. Reconcile
the retired dispatch by identity rather than freezing the old job count.

[Recovery](../../../completed/2026/ci-recovery.md) run 51780746690 passed
19/19 jobs in 102m03s and 720.9 runner-minutes, with 12,758 passes reconciled
to 12,777 baseline cases. The handoff reports 1m28s and 0.9 runner-minutes for
planning only. These are comparisons, not new limits. Preserve the 57 ordinary
Oracle cases with test support, ignored journeys in their own environments,
and all [six open family cases](../../../completed/2026/ci-recovery.md#open-at-completion)
where required. No inherited waiver.

Use medium reviews, worktrees under
`/home/thorrester/Documents/GitHub/wyrd-worktrees/` and green CI for every
merge. Verify landed evidence before dependent rollout. Restore the last
complete selection if narrowing loses proof. Keep branch rules, release,
cloud, docs publication and performance workflows unchanged. Stage 3 owns
focused compilation. Stage 4 owns actual partitioning, RunsOn migration,
aggregate deduplication and timing qualification. No queue activation,
production changes, test retirements or new benchmarks here.
