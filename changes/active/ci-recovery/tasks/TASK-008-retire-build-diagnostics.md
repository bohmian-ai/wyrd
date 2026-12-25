---
id: TASK-008
kind: implementation
status: review
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-002]
depends_on: [TASK-006]
---

# Retire the temporary build recorder

Use TASK-006's normal CI build evidence. The temporary workflow `.github/workflows/ci-debug.yml`
exists solely to diagnose the workspace test build and Rust families.
Follow the [retirement decision](../design/notes.md#reconcile-the-eight-workflows).
Estimate under 100 handwritten lines plus removal of obsolete files.

## Acceptance

1. **Establish replacement proof (REQ-002).** Match the affected test
   builds and family execution to successful normal CI on identified
   revisions. Compare the packages, targets and features covered by the
   normal jobs with the recorder’s build. Check for remaining callers of the
   recorder `scripts/ci/diagnose-build.sh` and
   mise entry `ci:diagnose-build`. If normal CI has yet to
   prove those builds or another caller still needs diagnosis, keep the
   recorder and report the gap.
2. **Retire together (REQ-002).** Remove the branch-only workflow,
   `ci:diagnose-build` and recorder in one change so no live caller breaks.
   Inspect the task inventory and workflow references. Check
   `mise run check:ci-selection` and the selected PR run for unchanged
   normal verification. Preserve historical evidence.

## Execution record

Working tree on `f671ec7e7`. Normal CI now builds and runs everything the
recorder built, so the workflow, mise task and recorder are removed together.
No product code, selector, gate task or other workflow changed.

### 1. Replacement proof: verified

PR run `51716181998` tested merge `28703aa97` (head `e53184e12`). That merge has
the same tree, `d07d3f16b`, as `f671ec7e7` on `main`. `ci complete`
(`159966936770`) passed on attempt 2, which reran only the failed
`gate:rust:bifrost`. The jobs below passed on attempt 1.

The recorder ran `cargo build --locked --workspace --tests` without the three SDK
binding packages. `cargo metadata` lists 71 workspace members, so it built 68.
Each belongs to exactly one normal lane, and the job logs name every family
package:

| Lane | Job | Packages | Test binaries | Result |
|---|---|---|---|---|
| `test:wyrd` | `159872036544` | 30 | 53 | 3685 passed, plus `console_configured_origin` |
| `test:skald` | `159872036544` | 7 | 9 | 435 passed |
| `test:vala` | `159872036544` | 9 | 12 | 2979 passed |
| `test:shared`, including `workspace-hack` and `wyrd-ai` | `159872036544` | 21 | 24 | 930 passed |
| `test:examples` | `159872036571` | 1 | 8 | 10 passed |
| Total | | 68 | 106 | |

- **Targets.** The 68 packages declare 108 library, binary and integration test
  targets. `scribe_bench` and `gateway_bench` need the `bench` feature, which
  the recorder did not enable. The other 106 match the 106 binaries above.
  Targets with no cases, such as `workspace-hack`, are built but absent from
  the case artifacts. `check:examples` in `gate:checks` (`159872036512`) also
  builds the example programs.
- **Features.** `cargo tree -e normal,build,dev` was compared between the
  recorder's package selection and each lane's. Third-party features are
  identical. Three packages have one feature fewer in their own lane:
  `bifrost-oracle` and `bifrost-storage` without `cloud`, and
  `wyrd-dev-fixtures` without `bench`. Another lane builds each library with
  the recorder's exact features. Those features gate no test case in the three
  packages, and Clippy checks all targets with all features in `gate:checks`.
- **Excluded packages.** The recorder never built `wyrd-sdk-python`,
  `wyrd-sdk-ts` or `wyrd-sdk-ts-testing`. The Python and TypeScript lanes do.
- **Family run.** `ci-debug` also ran `gate:rust:families` on an 8 CPU, 32 GiB
  runner. Job `159872036544` passed the same task on a standard `ubuntu-24.04`
  runner.

Normal CI does not repeat two diagnostic steps: building the whole workspace in
one Cargo invocation, and reading the linker name from each binary. No gate lane
needs either.

`git grep` found no caller outside the three removed pieces. The other
references are change records.

### 2. Retirement: verified locally, PR run pending

Removed `.github/workflows/ci-debug.yml`, `scripts/ci/diagnose-build.sh` (the only
file in `scripts/ci/`) and `[tasks."ci:diagnose-build"]`. No live check or
guide counted `ci-debug.yml` among the workflows.

| Command | Result |
|---|---|
| `mise run check:ci-selection` | Pass |
| `mise tasks ls --hidden` | Parses; no `diagnose` task |
| `mise run lint:workspace:governance` | Pass |
| `mise exec -- git diff --check` | Pass |
| `detect-changes.sh` on this change's four files | `full_gate=true` with the seven complete-gate jobs, the same as for `mise.toml` alone |

Remaining:

- The selected PR run has not happened yet.
- The remote `ci-debug` branch still holds its own copy of the workflow and
  recorder, so a push there would still start it. Deleting the branch needs
  maintainer approval.
- Earlier records still link to the removed files: `design/notes.md` in this
  packet, and `design.md` and `compiled-builds.md` in the test-gate-runtime
  initiative. They are kept as historical evidence.
