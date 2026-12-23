# Spec 01 acceptance R2 independent review

**FIX_REQUIRED for the combined scope.** The focused corrections provide useful narrow proof. Source inspection identifies two remaining authorization paths and a resource limit on that proof. This review grants no release approval.

## Subject and method

Reviewed Spec 01, W1–W7 R1, the working-tree remediation review, the R1 acceptance verdict and validation, and the R2 author record. I independently traced the new tests and affected production owners, including the invocation inspection, publication inspection, result writer and protected publication paths. No builds, tests or production edits were performed for this review. Central execution evidence is recorded separately. The author record identifies the baseline and spec hash. The coordinator must bind the final verdict to the complete candidate fingerprint after concurrent changes finish.

## Narrow observations

| Area | Source assessment |
| --- | --- |
| R1 F11, REQ-04 | `Requirement::deserialize` now decodes the nested check directly, rejects explicit null and enforces one claim form. The tests exercise both valid forms, conflicting or absent forms and the nested diagnostic. Schema generation uses the separate exclusive wire forms. Runtime and served schema checks still need their central results. |
| REQ-05, D4 | The reversed mapping test checks every selected identity and the last stale UID. The distinct-set integration test has exact-boundary and over-boundary controls, checks the validation code and SQL counts, and distinguishes the member lookup from the first read. `member_counts_fit` stops at overflow or first excess. This establishes the guard before member cloning and the second lookup. It does not establish a small bound on memory used to fetch and decode the first batch of complete set bodies. |
| REQ-09–11, D1/D2 | Publication checks every configured private check ID before recording the binding. A valid publication and an unmapped missing ID are distinct controls. Protected projections accept fixed reasons and approved IDs, and the test covers set-only versions, scoped roles, credential rotation, and revocation during execution. The separate private deployment provides isolation in the tested fixture. The new tests do not establish revocation during publication itself. |
| REQ-06/11–12, D3 | The queued test actually echoes the native reason into a downstream action, requires a passing assertion, compares nonempty invocation reads at two limits, and queries the real sensitive-output row before and after revocation. Redaction of results and invocation reasons is visible in the source. The test does not cover retained publications or their downloads. Uncertain older identity handling is fail-closed in the inspected invocation branch, without an executed older-checkpoint control. |
| D4 response admission | The shared semaphore is acquired before the upstream request and held through projection. The streaming fixture keeps eight requests open, verifies prompt refusal of a ninth without an upstream call and tests recovery after dropping the requests. This establishes logical admission and release for that fixture. It does not measure heap usage or prove every cancellation race. |

## Findings requiring correction

### R2-01 · Retained publications bypass current source grants

`components/verification/service/inspection.rs` at `publication` and `select` returns the accepted publication after checking the execution's parent grant. `file` uses that same selection for file and directory downloads. The new restriction on invocation reasons and the result writer's redaction do not alter `state.publications`. A downstream Agent can receive a registered rule's native reason through the same step reference used by the R2 test, then call the native `publish` tool with that reason as JSON or a file. `verification/hosted/tools.rs` accepts that value, and `verification/hosted/publications.rs` retains it. A reader whose rule grant is later revoked can retain execution-read permission and request the publication or download. The path returns its contents without checking current rule access. The static path is concrete, but this specific end-to-end scenario has not been executed.

Protect publication content and downloads for runs with registered rule references, using current source authority or a safe projection. Add a genuine published value containing the native reason, verify it is readable under the intended authorized control, revoke only the rule grant, and test JSON, file/download and any alternate content routes. Inspect other retained state surfaces for the same transitive echo.

### R2-02 · Publication can commit after authority is revoked

`components/protected.rs::set_publication` authorizes the publisher and resolves the customer manifest before awaiting `binding.inspect()`. That upstream request can wait up to the configured execution timeout. The subsequent SQL transaction records the publication without refreshing the principal or rechecking the manifest. Revoking the publisher's write permission or rule access during the inspection leaves the captured caller authorized for the write. In contrast, `execute` explicitly reauthorizes after its upstream call. The R2 publication test revokes before making the request and cannot detect this interval. This is a source finding without an executed race reproduction.

Refresh the authenticated authority and recheck the current selection after inspection and before the publication write, subject to the repository's normal authorization transaction semantics. Gate inspection in the test, revoke each permission separately while it waits, and assert refusal and no publication row. Keep an authorized publication control.

### R2-03 · Initial set-body loading remains outside the expansion guard

`components/cards/requirements.rs::load_with_history` calls `load_batch` before counting member bodies. `lookup_cards` fetches complete Card rows and `load_batch` parses and retains every set spec. The new 10,000-member guard limits subsequent cloning, while the selection guard limits later expansion. Neither prevents the initial batch from materializing many large distinct sets. A request can select up to 1,000 sets with up to 1,000 members each before the guard rejects it. The synthetic iterator test cannot observe database response allocation. The R2 334-set test proves rejection before the second query, and its small members do not prove a memory bound for the first read. Consider bounding or preflighting set sizes in the owning query while retaining the fixed statement budget. No measured heap limit or production regression is claimed.

## Remaining limits

The reviewed fixes do not close the broader R1 E01–E05 scopes. Full mixed-binary rollout and recovery, complete client and disclosure-surface coverage, retained lifecycle and cancellation under all races, source and evidence query plans, and full integrated verification require their own evidence. Native retention currently has no supported per-result purge. The tests do not establish perfect secrecy against provider behavior or indirect verdict leakage. Recheck the final fingerprint and all affected central test results after corrections.
