# Spec 01 acceptance review · W1–W7 R1

**ACCEPTANCE_FIX_REQUIRED for the combined scope.** This acceptance-mode review judges the tests before remediation. It grants no release approval. The existing implementation predates this review. The observed failures establish a starting point for fixes and cannot establish original test-first history.

## Reviewed subject and independence

The [author record](acceptance-author.md) pins the supplied spec SHA-256 `7112736799f7f764553f03ab18f5fc92047220b62b0816ebcbe8d6d064ddf602`, [R1](../working-tree/W1-W7-R1-requirements-and-protected-execution.md), Wyrd HEAD `3cd77b26e4386263fc3727d50254f4dce8ec2a96`, dirty start `fcc111aba58dc4b997561f73674a06602b966053320e2168c21922384bbfa033` and reviewed tests `c352deb56fb4c507bd01440876ad60f83661bd943f52d4b2b2c29002e15f1f52`. The archived starting overlay matched all 107 source paths after excluding review outputs. Five files changed only in tests. The final source checksum was unchanged after execution.

A fresh acceptance author prepared the tests. Separate reviewers performed [behavior discovery](task-review-behavior.md) and [security, tenancy and resource review](task-review-domain.md). A fourth agent independently [validated the findings and coverage matrix](findings-validation.md). The coordinator ran the checks and assembled this verdict. The author and prior implementor had no review vote. The delta introduces no production owner, shared lifecycle, recovery mechanism or cross-tier implementation change requiring additional specialists. The broader prior evidence remains limited to its original revision.

## Decision by observation

**ACCEPTANCE_READY** applies only to the following observations in the linked matrix. A failing test that exposes the intended defect is usable for remediation.

- **PASS** for nested claim diagnostics in REQ-04. Both the decoder and HTTP request lost the offending field. Require a green rerun through both claim forms and all persistence controls after the fix.
- **PASS** for the served inventory in REQ-03 and compiler mapping order, exact pins and provenance in REQ-05. The revised OpenAPI assertion and 500 reversed mappings passed. No performance claim follows.
- **PASS** for detecting publication of a missing private ID in W4. A valid binding succeeded and the invalid one also returned 204 instead of 404. The revoke, secrecy and later fanout controls must run after correction.
- **PASS** for observing excess member SQL in the repeated-selection case. The valid controls each used two reads. The over-limit request still used two instead of one. This observation alone cannot authorize changes to error handling or establish a memory bound.

**FAIL** for the remaining proof in D1–D4. Follow the [validated corrections](findings-validation.md) for raw denial bodies, positive disclosure controls, distinct grants and credentials, protected version changes, restricted invocation reads, distinct-set accumulation and concurrent response accounting. A generic error after one read can pass the SQL assertion. Require the intended refusal and the final stale-pin control. Do not claim aggregate memory protection from a single request.

**UNRESOLVED** for ordinary invocation reason preservation. Direct execution timed out in Python twice before reaching the new assertion. Diagnose that execution and rerun without weakening its outcome. No deferred test is accepted for an existing entry point. Prior E01–E05, lifecycle, SDK staging and full integrated verification remain subject to the limits in the matrix and [previous review](../working-tree/remediation-review.md). Resubmit changed proof under a new identity.

## Central execution

The focused engine controls passed 2 of 2. The final spec selection passed 7 of 8. Both migration checks passed. The server selection passed 6 of 10. The isolated ordinary retry failed 1 of 1. Exact causes and unreached assertions are in the validation report. Formatting of the five files and git diff --check passed. The server run used the repository wrapper with cached PostgreSQL and Mailpit images, one Cargo job and one test thread. It supplied the existing CLI, Node and a temporary Python package copy linked to the built extension. The publication failure preceded client execution. This run does not certify the full SDK lane.

The commands below assume the prepared local runtimes and cached Compose file. The logs are local temporary evidence.

```sh
CARGO_BUILD_JOBS=1 mise exec -- cargo nextest run --locked -p vala-verify --lib --test-threads=1 --no-tests=fail -E 'test(referenced_verdict_matches_inline) | test(referenced_requirement_preserves_native_reason)'
CARGO_BUILD_JOBS=1 mise exec -- cargo nextest run --locked -p wyrd-spec --lib --test-threads=1 --no-fail-fast --no-tests=fail -E 'test(/card::(requirement|verifier::requirements)::/)' > /private/tmp/wyrd-accept-lkwqqsdn/spec.log 2>&1
export MISE_JOBS=1 CARGO_BUILD_JOBS=1 NEXTEST_TEST_THREADS=1 WYRD_POSTGRES_COMPOSE_FILE=/private/tmp/wyrd-baseline-local-compose.yml
export WYRD_TEST_CLI_BINARY="$PWD/target/debug/wyrd" WYRD_PROTECTED_PYTHON="$PWD/sdks/wyrd-sdk-python/.venv/bin/python" WYRD_PROTECTED_PYTHONPATH=/private/tmp/wyrd-accept-lkwqqsdn WYRD_PROTECTED_NODE=/Users/alanarmen/.local/share/mise/installs/node/26.2.0/bin/node
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -ec '
mise run db:migrate:all:inner
cargo nextest run --locked -p wyrd-server --features test-support --test integration --test-threads=1 --no-fail-fast --no-tests=fail -E "test(/^pg_(protected_requirements|requirements)::/) | test(=pg_openapi_contract::card_contract_publishes_typed_lifecycle_and_problem_shapes) | test(=pg_verification_routes::verdict_declarations_validate_before_persistence) | test(=pg_verification_routes::details_preserve_retained_execution_evidence)"
' > /private/tmp/wyrd-accept-lkwqqsdn/server.log 2>&1
```

The isolated retry used the same server command selecting only `pg_verification_routes::details_preserve_retained_execution_evidence` and wrote `ordinary.log`.
