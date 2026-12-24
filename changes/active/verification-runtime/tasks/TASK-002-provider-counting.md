---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-008, REQ-009, REQ-010]
depends_on: []
---

# Move token estimation to Skald providers

[Design](../design/notes.md#compilation-and-cost) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 100–220 handwritten lines

Move the [estimator and tables](../../../../crates/skald/skald-spec/src/context.rs#L191)
and [request calculations](../../../../crates/skald/skald-spec/src/request.rs#L270)
to `wyrd-skald-providers`. Update Rust consumers together because the
old methods cannot call providers from contracts. Keep usage values,
request fields and `reserved_output_tokens` in spec. Leave compaction
policy in Agent. No verification crate is needed for this PR.

## Acceptance

1. **REQ-008, REQ-010** Move the accounting vectors with the code. Run the focused
   provider and [mock](../../../../crates/skald/skald-runtime/src/mock.rs#L305) tests for exact
   counts, usage, unsupported inputs and overrides. Check that
   [defaults](../../../../crates/skald/skald-providers/src/trait_.rs#L43) and the
   [runtime](../../../../crates/skald/skald-runtime/src/provider.rs#L61) reach the same estimator.
   Request serialization stays unchanged. Run the existing compaction
   caller only if its behavior or invocation changes.
2. **REQ-008, REQ-009** Inspect the normal contract tree and changed callers for a
   reverse edge or leftover estimator. The four-package rebuild observation
   belongs to [integrated review](README.md#integrated-review).
