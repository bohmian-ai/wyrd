---
id: TASK-004-R2
kind: remediation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
parent_task: TASK-004
remediates: [FIND-TASK-004-7]
---

# Complete the remaining meter test documentation

Original task: changes/active/wyrd-ui-refresh/tasks/TASK-004-usage.md.
Reviewed base: 133a30034328be11a255e18d28c4d5dec1db5a24.
Reviewed candidate: 4184fb76f0f58fe3fe2fb90e34187a866e241a36.
Previous candidate: 34e9401cf19acca6fc9cc3745f428a412f081f86.

## Outcome and diagnosed gap

Close the remaining portion of FIND-TASK-004-7 so the already-proven meter behavior satisfies the repository's mandatory documentation gate. Root AGENTS.md and agent_docs/rust.md require applicable Panics sections on task-added private helpers and tests. The focused independent confirmation is in task-review-rustdoc-validation.md; the retained finding is in findings-validation.md.

In crates/vala/vala-bifrost-redux/src/usage/tests.rs, batch:38, bytes_of:52 and shredded_variants_count_as_their_reconstructed_json:332 document intent but omit their panic conditions. The first expects valid Arrow fixture construction; the second expects metering to produce one summary entry; the new test expects successful Variant construction/shredding and the exact logical-byte assertion. Their existing expect/assert paths can panic.

## Smallest correction boundary

Add accurate Panics sections to these three existing items at their owning module. State their current fixture or assertion failure conditions. Keep implementation, tests and assertions unchanged. No production code, new helper, dependency, test framework, durable state or public contract change is required. Do not reopen the closed runtime, UI, SDK, query-count or retention findings, and preserve the maintainer's rulings on FIND-1a, FIND-3 and FIND-8.

## Observable closure and verification

One documentation closure scenario maps to FIND-TASK-004-7 and the existing root/item-documentation authority: inspecting each of the three items shows a Panics section that accurately describes its existing failure conditions, and the diff contains only those rustdoc additions plus necessary evidence records.

Source review is the credible proof tier for this correction. Run the owning format check through mise and retain the exact-candidate passing lint evidence while executable inputs remain unchanged; follow the revised workflow's evidence-reuse rule. No runtime test execution, historical failing run, new production scaffolding, broad journey suite or benchmark is needed for documentation-only edits. If executable inputs change, run the relevant focused checks for that actual change rather than expanding this task in advance.

Return a new immutable candidate with the bounded correction and evidence for focused closure review. Do not merge, commit or push as part of review.
