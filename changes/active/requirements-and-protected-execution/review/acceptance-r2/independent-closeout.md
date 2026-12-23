# Spec 01 independent closeout review

**PASS for Spec 01 implementation acceptance, subject to the documented deployment boundary.** The focused closeout evidence addresses the checkpoint compatibility and legacy client concerns. This verdict does not certify the entire repository release gate or authorize deployment.

## Reviewed candidate

Base `3cd77b26e4386263fc3727d50254f4dce8ec2a96` and source fingerprint `aae6e06f32cd6cd24967c749d45d6ec8759939f750712340e6c871381929c37d`. I independently recomputed the fingerprint over 131 sorted changed and untracked paths, excluding the review directory. The hash includes each path, a NUL separator and the binary SHA-256 of its contents.

I inspected the source and central execution logs. The coordinator ran the builds and tests. The review covered the original Spec 01 requirements, prior findings, the checkpoint change, legacy client probes and the final test evidence.

## Findings

- Ordinary checkpoint serialization omits the new marker. Existing inline execution queries retain their scoped access. The queued execution owner marks registered references before the first revision and preserves the marker on recovery.
- Oracle masks registered checkpoint values before user expressions. The guard applies inside subqueries and predicates, and separates SYSTEM and non-SYSTEM cached plans. Tests exercise a real ordinary checkpoint, registered values, error probes and peer plan serialization.
- Real baseline CLI and Python SDK clients list ordinary Cards successfully and reject mixed listings containing the new kind. The write gate defaults to disabled. Upgrade listing clients and all readers before enabling new kinds, as documented in [protected execution](../../../../../architecture/protected-execution.md).
- The mixed-version rollout verified legacy hashes, grants, retained checks and evidence, queued recovery, refusal by incompatible binaries and compatible forward recovery. The older worker's refusal was observed without establishing its precise error cause.

No additional material defect was identified in the reviewed closeout changes.

## Execution evidence

The final serial focused run passed 26 scoped checks and four of five unchanged pull-request example journeys. The remaining journey hit a Python time limit in consensus and passed on immediate isolated retry in 5.68 seconds. Preserve the initial failure as evidence of timing sensitivity.

The Oracle selection passed 6/6, both migrations passed, the Rust example lane passed 10/10, and strict Clippy passed for the server, Oracle and specification crates. The default server built and the mixed-version rollout passed with actual baseline CLI and Python clients. The focused protected disclosure run included the prepared SDKs and the opt-in Node export check.

Local logs include `/private/tmp/wyrd-closeout-final-focused.log`, `/private/tmp/wyrd-closeout-pr-retry.log`, `/private/tmp/wyrd-closeout-oracle.log`, `/private/tmp/wyrd-closeout-examples.log` and `/private/tmp/wyrd-closeout-rollout.log`. Earlier test results and their candidate limitations are recorded in [targeted validation](targeted-validation.md).

## Limits

The broader compatibility selection previously passed 73/81 and an additional citation selection passed 2/4. The failing cases reproduced the clean-baseline diagnostics. The full repository and SDK suites are not green and were not rerun in full on this candidate. A matching baseline failure does not establish an identical root cause.

Browser download interactions, host process logs, every revocation and cancellation race, and aggregate production memory remain unproven. Native retained results have no supported per-result purge. Protected execution requires the isolated deployment and trusted providers described in the threat model. Data from intermediate writers that lack the marker must remain isolated until addressed.
