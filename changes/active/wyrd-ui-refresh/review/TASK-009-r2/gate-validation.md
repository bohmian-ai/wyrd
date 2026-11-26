# Focused verification-evidence validation

Subject: candidate `5f8170c4dba8e63f3587c77d89b9ef8c6ca9c03d`, remediation commit `43f043c8cc3c4392947d2856689ecea7377d7f98`, prior candidate `e3fb240b8c18d4b3b57ec0656d9abf701f8060d0`, cumulative base `64c0668ab3d5f215ec086f8eb940bf74267aafa6`. This independent check concerns only the newly proposed mandatory-check evidence gap; it does not reassess the three original implementation findings.

## Determination

CONFIRMED, narrowed to missing current mandatory format/lint evidence and applicable changed-input boundary evidence. This is an EVIDENCE_GAP, not an assertion of incorrect source, a failed lint, or failed behavioral proof.

Root AGENTS.md requires format, lints and targeted lanes for completion. The maintainer-designated revised implementation-execution.md, Focused verification, retains repository-required format/lint and applicable boundary checks. TASK-009-R1, Focused verification and delivery, explicitly requires applicable format/lint and tenant/dependency/storage checks after the fixes. The revised task-review skill preserves explicit mandatory gates and requires relevant inputs to remain unchanged before carrying proof forward. Its removal of per-scenario TDD-order requirements does not remove these gates.

The original task's final verification paragraph at lines 516–523 explicitly binds all format/lint/boundary results to `766ac1f47`. The added remediation closure entries record eight redux tests, two SQL tests, five spec tests and the affected Forge journey, but no post-fix format/lint result. Comparing `766ac1f47` with the candidate identifies eight changed Rust files: Forge expiration, expiry gates, worker, partition-expiry integration tests, operator SQL, tenant policy SQL, policy SQL tests and the spec declaration implementation/tests. Those are inputs to formatting and Clippy, so the old results do not establish that the remediation passes the mandatory checks. The SQL changes also warrant the applicable tenant-boundary check. No hypothetical compiler or source defect is needed to establish this explicit proof gap.

## Smallest correction and limits

Obtain and record passing results for the current source inputs through `mise run fmt:check` and `mise run lints`, plus applicable boundary checks whose inputs changed. A valid already-executed result bound to identical source inputs can close the gap without rerunning it. Preserve older records honestly. No production edit, historical RED, new test, full journey suite, benchmark or aggregate gate is required by this finding.

Do not indiscriminately rerun checks with unchanged relevant inputs: dependency manifests and lockfile did not change, UI behavior did not change, and no generated wire projection changed. Carry-forward of those results is appropriate when the inspected check's full relevant inputs remain identical. A successful review-time read-only check may close its own portion of the gap.

The reported read-only Cargo target lock and denied Docker socket explain unavailable independent execution in this review. They are not product findings and do not negate supplied behavioral execution evidence. They also do not make the explicitly older format/lint record current. The missing deliverable is evidence of required checks for changed source, which can be supplied without redesign or changing approved behavior.

No Cargo commands, production edits or test edits were performed for this focused validation. The retained finding, stable ID and any final remaining scope belong once in findings-validation.md after reconciliation with review-time results.
