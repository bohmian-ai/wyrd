# Spec 01 protected result validation

December 22, 2026

The [closeout recheck](../acceptance-r2/closeout-recheck.md) identified two failures. Both passed on the final candidate. The independent verdict is recorded separately.

| Check | Earlier candidate | Final candidate |
| --- | --- | --- |
| Four simultaneous reads of one authorized result with eight application connections | Four HTTP 503 responses after about five seconds | Four HTTP 200 responses with identical projections in 5, 8, 7 and 3 ms |
| Same caller reading the result after rule deletion | HTTP 400 | HTTP 200 with the full original projection |
| New execution using the deleted rule | HTTP 400 | HTTP 400 |

The numbers describe a functional reproduction against a local server. They do not establish a production latency or capacity bound.

## Changes and regression coverage

The [protected result handler](../../../../../crates/wyrd/wyrd-server/src/components/protected.rs#L777) uses the same tenant transaction for the projection, authorized selection, publication check and subject. Publication and execution use active sources. The server releases the transaction before contacting the private service and rechecks authority after the response. The [shared resolver](../../../../../crates/wyrd/wyrd-server/src/components/cards/requirements.rs#L273) uses historical lookup only for retained protected results, under the current caller's grants. Public previews retain their authorization and size checks before connection acquisition.

Independent review also identified a disclosure through different error responses for a revoked source and an unknown result. Protected reads now conceal both as HTTP 404 and preserve backend errors.

The existing [protected journey](../../../../../crates/wyrd/wyrd-server/tests/integration/pg_protected_requirements.rs) checks four concurrent reads against sequential controls, a deleted set, a deprecated and then deleted direct rule, and full projection equality. Independent source revocations must return the status, code, detail and details of a missing result. New execution and publication refusals are checked separately. Deprecation uses fixture SQL. Native deletion runs on active Cards.

## Runs

- A single Cargo job and one Nextest worker ran with incremental compilation disabled, a 16 MiB Rust thread stack, eight connections per application and Vala pool, and the local PostgreSQL configuration of 80 connections and 128 MiB shared buffers. See [local development](../acceptance-r2/local-development.md). Four concurrent GETs run inside one check.
- The protected journey passed in isolation. The final run passed 31/31 in 160.656 seconds, plus both migration checks. It included all five unchanged pull request examples, the CLI, Python and Node fixtures, and the opt-in export check. Strict Clippy for the server library and integration tests, touched-file rustfmt and Git whitespace checks passed.
- Earlier attempts exposed two fixture ordering errors. Set deletion now follows the unchanged public listing assertion. The extra rule is registered before replica shutdown. The existing Python consensus timeout occurred on two earlier runs and passed in the final run without a deadline change. The macOS debug linker reported its compact unwind table warning.
- The default server was rebuilt after the final edits. A temporary copy of the rollout harness used a loopback private response fixture and disposable PostgreSQL 17 to repeat the two failures with assertions. Sequential reads before and after the concurrent group succeeded. A separate run of the unmodified rollout harness passed with the actual baseline CLI and Python SDK, queue recovery, indexed history, incompatible reader and worker refusal and compatible forward recovery. Upgrade legacy listing clients before enabling mixed Card kinds.

## Candidate and evidence

Base `3cd77b26e4386263fc3727d50254f4dce8ec2a96`. The 131-path source fingerprint is `02cb150befa9460ff2f0cd19d918a72a017b448cb8081baf1a31484dab61bbc8` using the [previous method](../acceptance-r2/targeted-validation.md#candidate-identity). Default server SHA-256 is `1ac26d68abb65cfdeac6929282be5f381226e47376f820da4f41102889e85f4b`.

Local logs may expire. The final run used `/private/tmp/wyrd-r4-verified.log`. Other checks used `/private/tmp/wyrd-r4-check-focused.log`, `/private/tmp/wyrd-r4-check-clippy.log`, `/private/tmp/wyrd-r4-default-final.log`, `/private/tmp/wyrd-r4-reproduction.log` and `/private/tmp/wyrd-r4-rollout.log`.

This round did not repeat the full repository or SDK suites. Earlier baseline failures, deployment isolation and the other [documented limits](../acceptance-r2/independent-closeout.md#limits) remain relevant. No commit or deployment was made.
