# Targeted remediation and acceptance validation

## Result

The focused final Rust run passed 26 checks, with both migration idempotency
checks passing separately. The selection covers ordinary execution, requirement
resolution and history, the 1,000-check limit, protected execution and disclosure,
tenant feedback, OpenAPI, revocation during execution, and legacy declaration
permissions. The protected journey used the CLI and prepared Python and Node
SDKs. Earlier runs exposed a missing Python SDK path and a legacy permission
regression. Both were resolved before the final run.

The independent acceptance authors added disclosure, tenant and projection
coverage. The independent source reviewer checked the final binding and
authorization changes. Legacy Card bindings retain their existing permission
behavior. Requirement references are checked against current grants. Private
graphs must remain on the isolated deployment described in
[`architecture/protected-execution.md`](../../../../../architecture/protected-execution.md).
Ordinary local Cards have no protected ownership marker.

The execution-engine selection passed three tests. They cover attempt counts,
dependency failures and skips, deadline cancellation, rollups and replay
settlement. The integration tests include scoped history paging and protected
definitions. The history test checks exact versions, set grants,
stable cursors and filtering before pagination. Its initial fixture granted
Card read on both subjects, which also grants execution read. The corrected
fixture grants access to one subject. The protected journey also checks native
retry and skipped steps, including the timeout reason.

Independent tests cover set-only and rule-version-only rebinding, retained
history, exact incoming edges and 11 invalid declarations with specific error
controls. The disclosure check exercises the UI query executor and CSV and JSON
serializers against operator and customer data. A wrapper confirmed the opt-in
Node fixture ran. Browser downloads and host process logs remain outside this
check.

The test harness uses the profile's server executable as its Python worker.
Nextest's build replaced that executable with a different feature build during
the timeout investigation. Building the tests first, rebuilding the matching
worker and reusing Nextest metadata resolved the tenant check in three repeated
runs. The original test and production timeouts remain unchanged. See
[local development](local-development.md) for the reproducible sequence.

The independent mixed-version rollout test passed with the clean baseline and
a freshly built default-feature server before the final lint-only edits. The
final test-support server was rebuilt and the focused checks were rerun after
those edits. The rollout verified legacy hashes, ownership,
grants, retained checks and evidence, queued replay, refusal by the older
reader and worker, and compatible forward recovery. A forced crash after
acknowledgement recovered one result and occurrence. Resolver Card reads stayed
at two for both 1 and 100 sets. History used one Card read and one page read for
both page sizes, with the expected indexes over 20,000 unrelated entries.
The test confirms refusal by the older worker, but does not establish the exact
reason for its error.

## Resource samples

These are single-process macOS `time -l` measurements with one test thread,
80 PostgreSQL connections, and eight connections per application and Vala pool.
They include fixture setup and exclude PostgreSQL and SDK child processes.

| Fixture | Elapsed | Peak test-process RSS |
| --- | --- | --- |
| Ordinary retained evidence, three runs | 5.03–5.09 s | 385–397 MiB |
| Composite requirements | 7.87 s | 410 MiB |
| 1,000 registered checks and inline control | 17.29 s | 365 MiB |
| Protected execution and SDK journey | 15.88 s | 587 MiB |

The 1,000-check fixture measured 357 ms for registered direct execution and
61 ms for its inline control. One earlier timing attempt exceeded the Python
execution deadline. The table contains successful samples only.

The earlier alternating comparison of the same ordinary fixture against the
clean pre-implementation build measured 4.07–4.51 s and 294–312 MiB for the
baseline, and 4.53–4.60 s and 310–313 MiB for the then-current candidate. The
final samples above were collected later with the smaller local PostgreSQL
configuration and a changed test binary. These observations warrant tracking
ordinary fixture overhead. They do not isolate production memory or latency.
The baseline has no registered or protected features for a like-for-like run.

## Development settings

The original 126 GiB target contained separate host and explicit-target builds,
debug artifacts and approximately 42.6 GiB of incremental caches. Inactive
incremental caches were removed. Useful dependency artifacts, source and user
data were retained. The separate target tree contains distinct artifacts and
was preserved. See [local development](local-development.md) for the one-job,
one-worker configuration and the local Compose override. The six-worker CI
profile assumes a larger connection budget and can start multiple servers.
The final run used the 80-connection local test configuration.

## Other checks

- The focused `wyrd-spec` checks passed 8 tests and the focused Oracle checks
  passed 4 tests. The protected-results permission regression check also passed.
- TypeScript SDK build and type checks, UI type checking and 5 UI access tests
  passed. Contract regeneration produced unchanged hashes for all four outputs.
- Rust formatting, JavaScript and Python syntax checks, and `git diff --check`
  passed. Strict Clippy passed for the server library, server integration tests,
  and Vala verification library and tests. The final lint fixes preserved the
  existing permission ordering, serialization and lookup behavior.
- The default-feature server build passed before the final lint-only edits. The
  final test-support server build passed. The macOS linker warned that the
  compact unwind table exceeded its encoding limit in the debug test binary.
- The wider Card and verification selection passed 73 of 81 tests before the
  lint-only edits. All eight failures were rerun on the final source. The
  remaining eight failures reproduce the clean-base diagnostics. Two concern
  Card read budgets or inventory visibility, one concerns standalone deletion,
  two reject the `policy` field, and three report an unknown
  `verification.execute` MCP tool. The deletion failure also includes a Vortex
  packing panic on the baseline. The legacy authorization and Python worker
  failures passed after the targeted corrections above. The eight underlying
  workflow failures remain open.
- An additional citation selection passed 2 of 4 tests. Both failures also
  occurred on the clean baseline because `citation_precision` is an unknown
  field in the existing verifier schema.

## Remaining limits

The focused checks do not establish full release acceptance. Browser download
and host process log coverage, all revocation and cancellation races, all
mixed-version combinations and aggregate production memory remain unproven.
Native retained results have no supported per-result purge. Protected deployment
isolation and trusted providers remain required. Grant `protected_results:read`
explicitly to scoped users who need protected results.

## Candidate identity

Base `3cd77b26e4386263fc3727d50254f4dce8ec2a96`. The working-tree fingerprint
contains 130 changed or untracked files, excluding the review directory and
the ignored workstation configuration.
SHA-256 `092dfc0a0a420d415babb81422a554428d6add0a3c715685b217bfc89e8a4802`.
For each sorted path, the fingerprint hashes the path, a NUL separator and the
binary SHA-256 of its contents. Deleted paths use the contents `<deleted>`.
No commit or deployment was performed.
