---
id: TASK-007
kind: implementation
status: proposed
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
