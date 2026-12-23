# Spec 01 independent acceptance verdict

**PASS for Spec 01 implementation acceptance** · December 22, 2026

Both [reopened findings](../acceptance-r2/closeout-recheck.md) are resolved on the candidate below. A further issue with the response to a revoked reader was fixed during this review. I found no remaining material blocker in the reviewed changes. Deployment still depends on the [isolation and rollout controls](../../../../../architecture/protected-execution.md).

## Candidate and independence

I reviewed the supplied specification, the prior acceptance records, the changes since the failed recheck, the underlying tenant and Card lookup code, the regression assertions and the coordinator's execution logs. I did not implement the fixes, author the tests or run the builds. I independently checked the working tree, binary digest and evidence.

- Base commit `3cd77b26e4386263fc3727d50254f4dce8ec2a96`.
- Source SHA-256 `02cb150befa9460ff2f0cd19d918a72a017b448cb8081baf1a31484dab61bbc8`. The fingerprint covers 131 sorted changed and untracked paths, excluding review records. For each path it includes the path, a NUL byte and the binary SHA-256 of the contents. Substituting the saved originals of the three changed files reproduced the previous fingerprint `aae6e06f32cd6cd24967c749d45d6ec8759939f750712340e6c871381929c37d`.
- Default server SHA-256 `1ac26d68abb65cfdeac6929282be5f381226e47376f820da4f41102889e85f4b`. This matches the final reproducer and rollout logs.

## Findings and controls

1. **Connection exhaustion resolved.** The [protected result handler](../../../../../crates/wyrd/wyrd-server/src/components/protected.rs) shares one tenant transaction across projection lookup, source resolution, publication validation and subject lookup. The [resolver](../../../../../crates/wyrd/wyrd-server/src/components/cards/requirements.rs) receives the borrowed connection for both set and member queries. Execution releases its connection before the upstream call and reacquires one after refreshing authority. The standalone reproducer used eight application connections. All four synchronized HTTP reads returned 200 and identical projections in 3–8 ms, followed by a successful sequential control. Previously all four returned 503 after about five seconds. These are functional observations on one fixture.
2. **Retained access restored.** Only the historical result path permits retired pins. The scoped SQL matches exact UIDs and checks visibility on both loading passes. The standalone probe verified the rule became deleted, the historical result stayed identical and a new execution received HTTP 400. The [integration journey](../../../../../crates/wyrd/wyrd-server/tests/integration/pg_protected_requirements.rs) separately exercised deprecation and deletion of a direct rule, deletion of a set, refusal of new work, refusal to republish against the deleted set, and the existing retired-subject control. The historical loader test covers reuse of a name and version with different UIDs.
3. **Revoked access concealed.** The first revision could distinguish a hidden source from a missing result through a validation error. The corrected result path maps the scoped lookup refusal to the same unavailable response while preserving backend failures. After losing the rule or set grant, the scoped reader received the same 404 code, detail and details as for a missing ID. Authorized controls remained readable. New execution and publication continue to reject unavailable sources.

## Validation and limits

Both migration checks passed. The final serial selection passed 31/31, including all five unchanged pull request examples, protected disclosure and tenant checks, checkpoint compatibility, source revocation, and the 1,000-check control. The protected journey also passed separately. The coordinator corrected fixture ordering after earlier runs caught a listing change and a stopped storage writer. The original listing assertion remains. An earlier Python timeout in the pull request example did not recur on the final run. The server Clippy check and `git diff --check` passed. The macOS debug linker retained its unwind-table size warning.

The mixed-version test preserved legacy hashes, ownership, grants, checks, evidence and queue replay. It recovered a single result and occurrence after a crash and demonstrated forward recovery after incompatible binaries refused the new definitions. The older CLI and Python SDK could list ordinary Cards and rejected mixed listings. Upgrade readers, workers, exporters and listing clients before enabling new kinds. Keep private deployments isolated and data from intermediate writers without the protection marker inaccessible until handled.

This review does not approve deployment or certify the full repository suite. The [previous broader failures and coverage limits](../acceptance-r2/targeted-validation.md) remain recorded. The checks do not establish production capacity, every cancellation or revocation race, browser download behavior or host log confidentiality.

Local evidence includes `/private/tmp/wyrd-r4-verified.log`, `/private/tmp/wyrd-r4-check-focused.log`, `/private/tmp/wyrd-r4-check-clippy.log`, `/private/tmp/wyrd-r4-default-final.log`, `/private/tmp/wyrd-r4-control.py`, `/private/tmp/wyrd-r4-reproduction.log` and `/private/tmp/wyrd-r4-rollout.log`. These temporary files may expire.
