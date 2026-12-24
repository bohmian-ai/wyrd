---
id: TASK-007
kind: implementation
status: review
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-002]
depends_on: [TASK-001]
---

# Verify Wyrd release, docs, cloud and performance workflows

Use TASK-001's setup evidence and [workflow ownership](../../../initiatives/test-gate-runtime/design.md#workflow-ownership)
to correct the [affected-only release description](../../../../TESTING.md#what-ci-selects).
Document what a green PR covers and which checks belong to other events.
Verify the five workflows below against this checkout. Preserve correct
wiring. Limit corrections to demonstrated mismatches with their existing
responsibilities. Route independent runtime failures to the owning workflow.
Estimate 40–150 handwritten lines. Follow the [recovery design](../design/notes.md#reconcile-the-eight-workflows).

## Acceptance

1. **Distribution (REQ-002).** Trace [release](../../../../.github/workflows/release.yml)
   from a push to `main` through all deliverables. Distinguish selected
   PR images from release builds. Verify publication requires a published
   release, approval and matching [artifact evidence](../../../../architecture/operations/deployment-and-release.md#release-evidence).
   Reuse the artifact mismatch checks in `mise run check:ci-selection`.
   Include the npm publisher when tracing artifact checks.
   Inspect [Pages](../../../../.github/workflows/publish-docs.yml) inputs
   against docs ownership, path filters, manual dispatch and deployment
   permissions. Do not publish or deploy for proof.
2. **Trusted checks (REQ-002).** Trace [storage](../../../../.github/workflows/storage-integration-cloud.yml)
   and [KMS](../../../../.github/workflows/kms-integration-cloud.yml)
   through their protected environments to S3, GCS, Azure and AWS/GCP
   KMS tasks on `main` pushes. Preserve local pre-merge proof. Verify
   PRs cannot receive live cloud credentials.
3. **Scheduled checks (REQ-002).** Match [performance](../../../../.github/workflows/performance.yml)
   weekly and manual events to Forge, Scribe and benchmark-feature
   journeys. Inspect the actual targets and features. For each workflow
   cite the event, revision and available results. Identify unobserved
   paths and route failures to the owning workflow. Static inspection
   cannot establish a live pass. No benchmark or external dispatch.

## Execution record

Working tree on `4052bd52c`. Run results are read-only `gh` observations of
`dc99bf229` unless stated, taken on 2026-12-24. The five workflow files are
unchanged between those two commits. Nothing was published, deployed or
dispatched.

### Corrections

- `TESTING.md` said pushes to `main` build only affected release packages.
  They build every deliverable. It now also lists what a green PR covers,
  including the PR-only Ubuntu Python 3.14 job, and which event owns each
  other check.
- `publish-docs.yml` did not deploy when `fixtures/cards/**` changed, although
  pages embed 14 files from there. The path is now in the push filter.
- A `release.yml` comment said four npm platform addons. There are three.
- `check-workflow-contracts.py` replaces two text searches in
  `test-detect-changes.sh`. Those skipped KMS and `publish-npm`, and accepted
  commented-out steps.

### 1. Distribution: wiring verified, publication unobserved

A push to `main` runs `locate-build` and every build job. Each records SHA-256
digests with its artifact. PR image jobs instead follow the selector and
publish nothing.

Publication needs a `release: published` event and the `release-commit` job in
the `release-approval` environment. Live settings there are one required
reviewer and a `v*` tag policy. The `release` environment also admits only
`v*` tags. All five publishers, including `publish-npm`, run
`verify-release-artifacts.sh` and attest provenance. `publish-docker-manifests`
only tags images that `publish-docker` verified and pushed.

| Run | Event | Result |
|---|---|---|
| `release` `51529230745` | push | **failure**. `rust crate package` failed. The sdist, 3 wheels, 3 TypeScript packages, 4 server bundles and both wheel smoke jobs passed. All publish jobs were skipped. |
| `release` `51552487118` (`fdeb11ce4`) | push | **cancelled** at 09:54:50Z, after the next push started run `51560054870` at 09:54:31Z. |
| `publish-docs` `51529230671` | push | **success**. Built and deployed. |
| `publish-docs` `35888673091` (`5abe8a174`, 2026-09-23) | manual | **success**, on an older revision. |

The docs workflow keeps `workflow_dispatch`, `pages: write` and
`id-token: write`, and the `github-pages` environment admits only `main`.

Unverified: any `release` event, because GitHub lists no run for one; a manual
Pages dispatch of the current workflow; and a deploy triggered by the new
`fixtures/cards/**` path.

### 2. Trusted checks: isolation verified, storage intermittent, KMS failing

Both cloud workflows start only on a push to `main`. The maintainer added a
`main`-only branch policy to each environment. Live settings from
`gh api repos/bohmian-ai/wyrd/environments/<name>` and its
`deployment-branch-policies`:

| Setting | `storage-integration` | `kms-integration` |
|---|---|---|
| `custom_branch_policies` / `protected_branches` | `true` / `false` | `true` / `false` |
| Policies (`total_count` 1) | ID `72451153`, `main`, `branch` | ID `72451154`, `main`, `branch` |
| Protection rule | ID `78043961`, `branch_policy` | ID `78043962`, `branch_policy` |
| `can_admins_bypass` | `true` | `true` |
| Secrets present | all 10 named in the workflow | none |

A PR runs on a `refs/pull/*` ref, so neither environment admits it, even if
the PR edits a workflow. The repository and organization expose no Actions
secrets to fall back on. The cloud providers' OIDC trust conditions are not
visible from here and remain unverified. Local pre-merge tasks
(`test:storage:*:cloud`, `test:kms:*:cloud`) are unchanged.

| Run | Job | Result |
|---|---|---|
| `storage-integration-cloud` `51529230746`, **cancelled** | GCS | **success**, 8 cloud cases |
| | Azure | **success**, 3 cloud cases |
| | S3 | **cancelled** at the 20-minute job limit. `s3_handle_crud` passed. `s3_multipart_e2e` never started because `wyrd-testing` was still compiling with no Rust cache. |
| `kms-integration-cloud` `51529230710`, **failure** | AWS | **failure** at credential setup: `aws-region` not supplied |
| | Google Cloud | **failure**: `active_key` "is set but empty" |

### 3. Scheduled checks: targets verified, no current pass

The weekly (`0 8 * * 1`) and manual events run three jobs:

| Job | Target and selection |
|---|---|
| Forge | `wyrd-testing` `forge`, `compaction_geometry_exact_rows_and_non_destructive_second_pass`, `WYRD_FORGE_PRODUCTION_GEOMETRY=1` |
| Scribe | `wyrd-testing` `scribe`, `scribe_512_mib_physical_object_qualifies` |
| Benchmark features | `wyrd-testing` with `bench`: `scribe_bench`, `gateway_bench`, and `the_benchmark_control_exists_only_in_a_bench_build` in `server_platform` |

These targets, the `bench` feature and the three named cases exist in this
checkout. GitHub lists two runs, both scheduled:

| Run | Result |
|---|---|
| `40343372561` (`ca2ac4a37`, 2026-10-26) | **failure**. Scribe passed, Forge failed with exit code 100. |
| `36451046872` (`2855eac00`, 2026-09-28) | **failure**. Forge, its only job, failed with exit code 100. |

Both logs have expired (HTTP 410), so the Forge cause is unknown. Unverified:
the benchmark-feature job, added in `2c090fced` after both runs; manual
dispatch; and any run on current code. The workflow is active, yet no
scheduled run is listed after 2026-10-26. The cause is not established.

### Routed to owners

| Gap | Owner |
|---|---|
| `wyrd-types` cannot be packaged: it needs `bohmian-parquet-variant-compute` `^60.2.0` and crates.io has only 60.0.0. The workspace hides this with a git patch. This blocks every crate publish. | `release.yml`, `package-crates`, and the `bohmian-ai/arrow-rs` crate release |
| Cold compiles intermittently exceed the 20-minute job limit on all three providers. S3 timed out in run `51529230746`, where Azure and GCS finished in 18m55s and 19m41s. In run `51552487025` (`fdeb11ce4`) GCS and Azure timed out, while S3 (job `159327678822`), also with no Rust cache, passed both cases in 18m38s. | `storage-integration-cloud.yml` |
| `kms-integration` has none of its five secrets. | Maintainer, `kms-integration-cloud.yml` |
| Forge geometry failed twice with no surviving log, and weekly runs stopped appearing. | `performance.yml` and Forge |
| `release.yml` produces digests and provenance but no software bill of materials or vulnerability-policy result, which release evidence requires. | `release.yml` and the [release evidence](../../../../architecture/operations/deployment-and-release.md#release-evidence) owner |

### Verification

| Command | Result |
|---|---|
| `mise run check:ci-selection` | Pass: 91 selection, 7 required-job and 14 report checks, plus the family runner cases |
| Contract checker with the `HEAD` `publish-docs.yml` | Fails, naming exactly the 14 uncovered fixture files |
| `ruff check`, `ruff format --check` (0.15.14), `ty check` (0.0.91) on the checker | Pass |
| `mise exec -- git diff --check` | Pass |

The digest check must be the first command of an unconditional step, with
nothing after it on the line, under a shell that stops at the first error. The
shell is the step's own, else the job's default, else the workflow's. On every
run the checker also breaks the parsed workflows and fails if a break goes
unreported:

- Cloud triggers: no branch filter, an extra branch, `workflow_dispatch` and
  `pull_request`.
- Each of the five publishers: the digest check commented out in the shell,
  ending in `|| true` or `|| :`, tolerated inside its loop, after `set +e`, or
  with `continue-on-error` or `if`; `shell: bash {0}` on the step or in job or
  workflow `defaults`; malformed `defaults`; and the attestation removed.
- Docs: a required path removed.

Edited copies of the workflow files gave the same results. Block-style and
flow-style `branches` lists pass.

Limitation: a docs-only PR does not select `check:ci-selection`. A page that
embeds a file from a new, unlisted directory is caught by the next full gate.
