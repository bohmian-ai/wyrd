---
id: TASK-008
kind: implementation
status: proposed
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-002]
depends_on: [TASK-006]
---

# Retire the temporary build recorder

Use TASK-006's normal CI build evidence. The [temporary workflow](../../../../.github/workflows/ci-debug.yml)
exists solely to diagnose the workspace test build and Rust families.
Follow the [retirement decision](../design/notes.md#reconcile-the-eight-workflows).
Estimate under 100 handwritten lines plus removal of obsolete files.

## Acceptance

1. **Establish replacement proof (REQ-002).** Match the affected test
   builds and family execution to successful normal CI on identified
   revisions. Compare the packages, targets and features covered by the
   normal jobs with the recorder’s build. Check for remaining callers of the
   [recorder](../../../../scripts/ci/diagnose-build.sh) and
   [mise entry](../../../../mise.toml#L1570). If normal CI has yet to
   prove those builds or another caller still needs diagnosis, keep the
   recorder and report the gap.
2. **Retire together (REQ-002).** Remove the branch-only workflow,
   `ci:diagnose-build` and recorder in one change so no live caller breaks.
   Inspect the task inventory and workflow references. Check
   `mise run check:ci-selection` and the selected PR run for unchanged
   normal verification. Preserve historical evidence.
